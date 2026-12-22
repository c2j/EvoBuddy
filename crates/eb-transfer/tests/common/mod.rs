#![allow(dead_code)]

use eb_handoff::{ArtifactEntry, ProviderStateMeta, ResourceLimits, SecretRef, TaskPolicy, TaskState};
use eb_transfer::{
    sha256_bytes, BlockSnapshot, E2HandoffPackage, ExternalWriterProbeEvidence, FlushEvidence,
    ProcessStopEvidence, QuiescenceEvidence, QuiesceSource, ReadyCredential,
    TranscriptTurn, TransferSettings, TransferStageEvent, TurnRole,
};
use serde_json::{json, Value};
use std::collections::{BTreeMap, HashMap};
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::{self, JoinHandle};
use std::time::Duration;

pub struct TempDir {
    pub path: PathBuf,
}

impl TempDir {
    pub fn new(label: &str) -> Self {
        let path = std::env::temp_dir().join(format!(
            "eb-transfer-{label}-{}-{}",
            std::process::id(),
            eb_transfer::random_hex(6).expect("random")
        ));
        std::fs::create_dir_all(&path).expect("create temp dir");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o700)).expect("chmod");
        }
        Self { path }
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.path);
    }
}

#[derive(Clone)]
pub struct Fixture {
    pub task_id: String,
    pub execution_id: String,
    pub migration_id: String,
    pub workspace_root: PathBuf,
    pub state_path: PathBuf,
    pub state_bytes: Vec<u8>,
}

impl Fixture {
    pub fn new(root: &Path) -> Self {
        let workspace = root.join("workspace");
        std::fs::create_dir_all(workspace.join("src")).expect("workspace");
        std::fs::write(workspace.join("README.md"), b"quiescent handoff fixture\n").unwrap();
        std::fs::write(workspace.join("src/lib.rs"), b"pub fn handoff() {}\n").unwrap();
        let state_path = root.join("host-state.json");
        let state_bytes = br#"{"tasks":[],"workspaces":[]}"#.to_vec();
        std::fs::write(&state_path, &state_bytes).unwrap();
        Self {
            task_id: "task-1".into(),
            execution_id: "execution-1".into(),
            migration_id: "migration-1".into(),
            workspace_root: workspace,
            state_path,
            state_bytes,
        }
    }

    pub fn evidence(&self) -> QuiescenceEvidence {
        QuiescenceEvidence {
            schema_version: eb_transfer::EVIDENCE_SCHEMA_VERSION,
            task_id: self.task_id.clone(),
            migration_id: self.migration_id.clone(),
            execution_id: self.execution_id.clone(),
            workspace_root: self.workspace_root.to_string_lossy().into_owned(),
            captured_at_unix_ms: 1_700_000_000_000,
            in_flight_turns: 0,
            flush: FlushEvidence {
                state_saved: true,
                state_path: self.state_path.to_string_lossy().into_owned(),
                state_sha256: sha256_bytes(&self.state_bytes),
                kernel_cursor: 4,
                kernel_events_flushed: true,
                pending_host_requests: 0,
                detail: "state flushed, kernel cursor durable".into(),
            },
            acp_processes: vec![ProcessStopEvidence {
                root_pid: 4242,
                group_id: Some(4242),
                observed_pids: vec![4242, 4243],
                root_stopped: true,
                in_group_pids: vec![4243],
                escaped_pids: Vec::new(),
                alive_pids: Vec::new(),
                verified_stopped: true,
                detail: "SIGKILL delivered, root and descendants reaped".into(),
            }],
            managed_processes: vec![ProcessStopEvidence {
                root_pid: 5151,
                group_id: Some(5151),
                observed_pids: vec![5151],
                root_stopped: true,
                in_group_pids: Vec::new(),
                escaped_pids: Vec::new(),
                alive_pids: Vec::new(),
                verified_stopped: true,
                detail: "managed host child exited and pid gone".into(),
            }],
            all_processes_stopped: true,
            freeze_window: eb_transfer::FreezeWindowEvidence {
                held: true,
                new_turns_blocked: true,
                child_spawns_blocked: true,
                state_writes_blocked: true,
                workspace_tree_digest: eb_transfer::workspace_tree_digest(&self.workspace_root)
                    .expect("workspace tree digest"),
                detail: "mock held freeze active from quiescence through commit".into(),
            },
            external_writers: ExternalWriterProbeEvidence {
                platform: std::env::consts::OS.into(),
                supported: true,
                checked: true,
                active_writers: Vec::new(),
                detail: "no writable external handles under workspace".into(),
            },
        }
    }

    pub fn turns(&self) -> Vec<TranscriptTurn> {
        vec![
            TranscriptTurn {
                role: TurnRole::User,
                text: "Ship the handoff to the remote runner".into(),
                blocks: Vec::new(),
            },
            TranscriptTurn {
                role: TurnRole::Agent,
                text: String::new(),
                blocks: vec![
                    BlockSnapshot::Text {
                        text: "Running the focused test suite".into(),
                    },
                    BlockSnapshot::Exec {
                        command: "cargo test -p eb-handoff".into(),
                        output: "9 passed".into(),
                        exit_code: Some(0),
                    },
                ],
            },
        ]
    }

    pub fn task_state(&self) -> TaskState {
        TaskState {
            goal: "Ship the handoff to the remote runner".into(),
            constraints: vec!["no kernel wire change".into()],
            plan: vec!["quiesce".into(), "pack".into(), "fence".into(), "transfer".into()],
            current_stage: "transfer".into(),
            completed_work: vec!["tests green".into()],
            remaining_work: vec!["remote start".into()],
            recent_user_instruction: "transfer this task".into(),
        }
    }

    pub fn policy(&self) -> TaskPolicy {
        TaskPolicy {
            tool_class_allowlist: vec!["read".into(), "terminal".into()],
            path_prefixes: vec!["src".into(), ".".into()],
            resource_limits: ResourceLimits {
                max_file_bytes: 1024 * 1024,
                max_total_bytes: 4 * 1024 * 1024,
                max_duration_secs: 600,
            },
            network_egress_allowlist: vec!["api.example.com:443".into()],
            reapproval_scopes: vec!["write".into()],
        }
    }
}

pub const IMAGE_DIGEST: &str =
    "sha256:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";

pub fn settings(fixture: &Fixture, work_dir: &Path, controller_url: &str) -> TransferSettings {
    TransferSettings {
        task_id: fixture.task_id.clone(),
        execution_id: fixture.execution_id.clone(),
        migration_id: fixture.migration_id.clone(),
        source_platform: "macos-aarch64".into(),
        image_digest: IMAGE_DIGEST.into(),
        agent_id: "eb-plugin-acp-agent".into(),
        agent_version: "0.7.42".into(),
        source_runner_id: "runner-source-1".into(),
        source_attempt_id: "attempt-source-1".into(),
        source_epoch: 3,
        target_runner_id: "runner-target-1".into(),
        target_attempt_id: "attempt-target-1".into(),
        platform_instance_id: "platform-instance-1".into(),
        policy_version: 1,
        workspace_root: fixture.workspace_root.to_string_lossy().into_owned(),
        work_dir: work_dir.to_string_lossy().into_owned(),
        controller_url: controller_url.into(),
        auth_token: Some("test-token".into()),
        target_pairing_token: Some("pairing-token".into()),
        controller_timeout_ms: 5000,
    }
}

#[derive(Default)]
pub struct SourceCalls {
    pub quiesce: usize,
    pub transcript: usize,
    pub provider_state: usize,
    pub task_state: usize,
    pub policy: usize,
}

pub struct Gate {
    pub started: (Mutex<bool>, Condvar),
    pub release: (Mutex<bool>, Condvar),
}

impl Gate {
    pub fn new() -> Arc<Self> {
        Arc::new(Self {
            started: (Mutex::new(false), Condvar::new()),
            release: (Mutex::new(false), Condvar::new()),
        })
    }

    pub fn wait_started(&self) {
        let (lock, condvar) = &self.started;
        let mut started = lock.lock().unwrap();
        for _ in 0..500 {
            if *started {
                return;
            }
            let (guard, _) = condvar.wait_timeout(started, Duration::from_millis(20)).unwrap();
            started = guard;
        }
        panic!("blocking source was never entered");
    }

    pub fn release(&self) {
        let (lock, condvar) = &self.release;
        *lock.lock().unwrap() = true;
        condvar.notify_all();
    }
}

pub struct MockSource {
    pub fixture: Fixture,
    pub calls: Arc<Mutex<SourceCalls>>,
    pub gate: Option<Arc<Gate>>,
    pub fail_quiesce: Option<String>,
    pub turns_override: Option<Vec<TranscriptTurn>>,
    pub secret_refs: Option<Vec<SecretRef>>,
    pub artifacts: Option<Vec<ArtifactEntry>>,
    freeze_active: bool,
    pre_commit_hook: Option<Arc<dyn Fn() + Send + Sync>>,
    pre_commit_hook_ran: bool,
    freeze_events: Arc<Mutex<Vec<&'static str>>>,
    verify_calls: Arc<Mutex<usize>>,
}

impl MockSource {
    pub fn new(fixture: Fixture) -> Self {
        Self {
            fixture,
            calls: Arc::new(Mutex::new(SourceCalls::default())),
            gate: None,
            fail_quiesce: None,
            turns_override: None,
            secret_refs: None,
            artifacts: None,
            freeze_active: false,
            pre_commit_hook: None,
            pre_commit_hook_ran: false,
            freeze_events: Arc::new(Mutex::new(Vec::new())),
            verify_calls: Arc::new(Mutex::new(0)),
        }
    }

    pub fn with_pre_commit_hook(
        mut self,
        hook: Arc<dyn Fn() + Send + Sync>,
    ) -> Self {
        self.pre_commit_hook = Some(hook);
        self
    }

    pub fn freeze_events(&self) -> Vec<&'static str> {
        self.freeze_events.lock().unwrap().clone()
    }

    pub fn verify_calls(&self) -> usize {
        *self.verify_calls.lock().unwrap()
    }

    pub fn with_gate(mut self, gate: Arc<Gate>) -> Self {
        self.gate = Some(gate);
        self
    }

    pub fn with_turns(mut self, turns: Vec<TranscriptTurn>) -> Self {
        self.turns_override = Some(turns);
        self
    }

    pub fn with_fail_quiesce(mut self, message: &str) -> Self {
        self.fail_quiesce = Some(message.into());
        self
    }

    pub fn call_counts(&self) -> (usize, usize, usize, usize, usize) {
        let calls = self.calls.lock().unwrap();
        (
            calls.quiesce,
            calls.transcript,
            calls.provider_state,
            calls.task_state,
            calls.policy,
        )
    }
}

impl QuiesceSource for MockSource {
    fn begin_held_freeze(
        &mut self,
        workspace_root: &Path,
    ) -> eb_transfer::Result<eb_transfer::FreezeWindowEvidence> {
        if workspace_root != self.fixture.workspace_root {
            return Err(eb_transfer::TransferError::Evidence(
                "mock source freeze received an unexpected workspace root".into(),
            ));
        }
        self.freeze_active = true;
        self.freeze_events.lock().unwrap().push("begin");
        Ok(eb_transfer::FreezeWindowEvidence {
            held: true,
            new_turns_blocked: true,
            child_spawns_blocked: true,
            state_writes_blocked: true,
            workspace_tree_digest: eb_transfer::workspace_tree_digest(workspace_root)?,
            detail: "mock held freeze active from quiescence through commit".into(),
        })
    }

    fn quiesce(&mut self, workspace_root: &Path) -> eb_transfer::Result<QuiescenceEvidence> {
        if !self.freeze_active {
            return Err(eb_transfer::TransferError::Evidence(
                "mock source quiesce called without an active held freeze".into(),
            ));
        }
        self.calls.lock().unwrap().quiesce += 1;
        if let Some(gate) = &self.gate {
            {
                let (lock, condvar) = &gate.started;
                *lock.lock().unwrap() = true;
                condvar.notify_all();
            }
            let (lock, condvar) = &gate.release;
            let mut released = lock.lock().unwrap();
            while !*released {
                let (guard, timeout) = condvar.wait_timeout(released, Duration::from_secs(10)).unwrap();
                released = guard;
                if timeout.timed_out() {
                    return Err(eb_transfer::TransferError::Stopped(
                        "blocking quiesce gate timed out".into(),
                    ));
                }
            }
        }
        if let Some(message) = &self.fail_quiesce {
            return Err(eb_transfer::TransferError::Evidence(message.clone()));
        }
        if workspace_root != self.fixture.workspace_root {
            return Err(eb_transfer::TransferError::Evidence(
                "mock source received an unexpected workspace root".into(),
            ));
        }
        let mut evidence = self.fixture.evidence();
        evidence.freeze_window.workspace_tree_digest =
            eb_transfer::workspace_tree_digest(workspace_root)?;
        Ok(evidence)
    }

    fn verify_held_freeze(
        &mut self,
        workspace_root: &Path,
        evidence: &QuiescenceEvidence,
    ) -> eb_transfer::Result<()> {
        if !self.freeze_active {
            return Err(eb_transfer::TransferError::Evidence(
                "source held freeze is not active at pre-commit".into(),
            ));
        }
        if !self.pre_commit_hook_ran {
            if let Some(hook) = &self.pre_commit_hook {
                self.pre_commit_hook_ran = true;
                hook();
            }
        }
        *self.verify_calls.lock().unwrap() += 1;
        self.freeze_events.lock().unwrap().push("verify");
        evidence.freeze_window.validate()?;
        let probe = eb_transfer::probe_external_writers(workspace_root);
        probe.validate()?;
        let tree = eb_transfer::workspace_tree_digest(workspace_root)?;
        if tree != evidence.freeze_window.workspace_tree_digest {
            return Err(eb_transfer::TransferError::Evidence(
                "workspace changed while held freeze was active".into(),
            ));
        }
        evidence.validate_against_disk()?;
        Ok(())
    }

    fn end_held_freeze(&mut self, _workspace_root: &Path) {
        self.freeze_active = false;
        self.freeze_events.lock().unwrap().push("end");
    }

    fn transcript(&self) -> eb_transfer::Result<Vec<TranscriptTurn>> {
        self.calls.lock().unwrap().transcript += 1;
        Ok(self
            .turns_override
            .clone()
            .unwrap_or_else(|| self.fixture.turns()))
    }

    fn provider_state(
        &self,
        event_cursor: u64,
    ) -> eb_transfer::Result<(ProviderStateMeta, Vec<u8>)> {
        self.calls.lock().unwrap().provider_state += 1;
        Ok((
            ProviderStateMeta {
                schema_version: 1,
                provider_event_cursor: event_cursor,
                provider_revision: 7,
            },
            b"provider-state-checkpoint".to_vec(),
        ))
    }

    fn task_state(&self) -> eb_transfer::Result<TaskState> {
        self.calls.lock().unwrap().task_state += 1;
        Ok(self.fixture.task_state())
    }

    fn policy(&self) -> eb_transfer::Result<TaskPolicy> {
        self.calls.lock().unwrap().policy += 1;
        Ok(self.fixture.policy())
    }

    fn secret_refs(&self) -> Option<Vec<SecretRef>> {
        self.secret_refs.clone()
    }

    fn artifacts(&self) -> Option<Vec<ArtifactEntry>> {
        self.artifacts.clone()
    }
}

pub fn noop_events() -> impl FnMut(TransferStageEvent) {
    |_| {}
}

// ----------------------------------------------------------------------
// In-memory E2 Controller mock implementing the wire contract.
// ----------------------------------------------------------------------

#[derive(Clone)]
struct Upload {
    manifest_digest: String,
    total_size: u64,
    chunks: BTreeMap<u64, Vec<u8>>,
    completed: bool,
}

#[derive(Clone)]
pub struct Migration {
    task_id: String,
    execution_id: String,
    migration_id: String,
    source_runner_id: String,
    source_attempt_id: String,
    source_epoch: u64,
    target_runner_id: String,
    target_attempt_id: String,
    platform_instance_id: String,
    image_digest: String,
    policy_version: u64,
    phase: String,
    state_version: u64,
    owner: Value,
    owner_epoch: u64,
    source_owner: Value,
    manifest_digest: Option<String>,
    package_bytes: Option<Vec<u8>>,
    upload_id: Option<String>,
    uploads: HashMap<String, Upload>,
    credential: Option<ReadyCredential>,
    pub credential_consumed: bool,
    source_release: Option<Value>,
    commit: Option<Value>,
    start_intent: Option<Value>,
    needs_review_reason: Option<String>,
    created_at_unix_ms: u64,
    updated_at_unix_ms: u64,
}

pub struct MockState {
    pub migrations: HashMap<String, Migration>,
    pub idempotency: HashMap<String, (String, Value)>,
    pub requests: Vec<(String, String)>,
    pub packages: Vec<E2HandoffPackage>,
    pub force_needs_review: bool,
    pub pairing_token: String,
    pub runner_credentials: HashMap<String, String>,
    pub audits: Vec<String>,
    pub events: Vec<String>,
}

pub struct MockController {
    pub base_url: String,
    pub auth_token: String,
    pub pairing_token: String,
    pub state: Arc<Mutex<MockState>>,
    stop: Arc<AtomicBool>,
    pub drop_commit_reply_once: Arc<AtomicBool>,
    pub drop_source_release_reply_once: Arc<AtomicBool>,
    pub drop_get_replies: Arc<AtomicUsize>,
    pub fail_source_release_once: Arc<AtomicBool>,
    pub fail_commit_once: Arc<AtomicBool>,
    handle: Option<JoinHandle<()>>,
    connections: Arc<Mutex<Vec<JoinHandle<()>>>>,
}

impl MockController {
    pub fn start() -> Self {
        let token = "test-token".to_string();
        let start = Self::start_with_token(&token);
        start
    }

    pub fn start_with_token(token: &str) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind mock controller");
        let address = listener.local_addr().unwrap();
        listener.set_nonblocking(true).unwrap();
        let state = Arc::new(Mutex::new(MockState {
            migrations: HashMap::new(),
            idempotency: HashMap::new(),
            requests: Vec::new(),
            packages: Vec::new(),
            force_needs_review: false,
            pairing_token: "pairing-token".into(),
            runner_credentials: HashMap::new(),
            audits: Vec::new(),
            events: Vec::new(),
        }));
        let stop = Arc::new(AtomicBool::new(false));
        let drop_commit_reply_once = Arc::new(AtomicBool::new(false));
        let drop_source_release_reply_once = Arc::new(AtomicBool::new(false));
        let drop_get_replies = Arc::new(AtomicUsize::new(0));
        let fail_source_release_once = Arc::new(AtomicBool::new(false));
        let fail_commit_once = Arc::new(AtomicBool::new(false));
        let thread_state = state.clone();
        let thread_stop = stop.clone();
        let thread_token = token.to_string();
        let thread_drop_commit = drop_commit_reply_once.clone();
        let thread_drop_release = drop_source_release_reply_once.clone();
        let thread_drop_get = drop_get_replies.clone();
        let thread_fail_release = fail_source_release_once.clone();
        let thread_fail_commit = fail_commit_once.clone();
        let connections: Arc<Mutex<Vec<JoinHandle<()>>>> = Arc::new(Mutex::new(Vec::new()));
        let thread_connections = connections.clone();
        let handle = thread::spawn(move || {
            while !thread_stop.load(Ordering::SeqCst) {
                match listener.accept() {
                    Ok((stream, _)) => {
                        // On macOS an accepted socket can inherit O_NONBLOCK
                        // from a nonblocking listener. Block explicitly per
                        // connection and serve it on its own thread so a slow
                        // or partial request never stalls other requests.
                        let _ = stream.set_nonblocking(false);
                        let _ = stream.set_nodelay(true);
                        let connection_token = thread_token.clone();
                        let connection_state = thread_state.clone();
                        let connection_drop_commit = thread_drop_commit.clone();
                        let connection_drop_release = thread_drop_release.clone();
                        let connection_drop_get = thread_drop_get.clone();
                        let connection_fail_release = thread_fail_release.clone();
                        let connection_fail_commit = thread_fail_commit.clone();
                        let connection = thread::spawn(move || {
                            handle_connection(
                                stream,
                                &connection_token,
                                &connection_state,
                                &connection_drop_commit,
                                &connection_drop_release,
                                &connection_drop_get,
                                &connection_fail_release,
                                &connection_fail_commit,
                            );
                        });
                        let mut guard = thread_connections.lock().unwrap();
                        guard.retain(|handle| !handle.is_finished());
                        guard.push(connection);
                    }
                    Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(2));
                    }
                    Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
                    Err(_) => {
                        // Transient accept errors (for example EMFILE) must
                        // not kill the accept loop for subsequent requests.
                        thread::sleep(Duration::from_millis(5));
                    }
                }
            }
        });
        Self {
            base_url: format!("http://{address}"),
            auth_token: token.to_string(),
            pairing_token: "pairing-token".to_string(),
            state,
            stop,
            drop_commit_reply_once,
            drop_source_release_reply_once,
            drop_get_replies,
            fail_source_release_once,
            fail_commit_once,
            handle: Some(handle),
            connections,
        }
    }

    pub fn phase(&self, migration_id: &str) -> Option<String> {
        self.state
            .lock()
            .unwrap()
            .migrations
            .get(migration_id)
            .map(|migration| migration.phase.clone())
    }

    pub fn request_count(&self) -> usize {
        self.state.lock().unwrap().requests.len()
    }

    pub fn package_count(&self) -> usize {
        self.state.lock().unwrap().packages.len()
    }

    pub fn view(&self, migration_id: &str) -> Value {
        let state = self.state.lock().unwrap();
        let migration = state
            .migrations
            .get(migration_id)
            .unwrap_or_else(|| panic!("no migration {migration_id}"));
        view(migration)
    }
}

impl Drop for MockController {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
        let connections = self.connections.lock().unwrap().drain(..).collect::<Vec<_>>();
        for connection in connections {
            let _ = connection.join();
        }
    }
}

pub fn view(m: &Migration) -> Value {
    let ready_credential_id = m.credential.as_ref().map(|c| json!(c.credential_id));
    json!({
        "tenant_id": "tenant-test",
        "task_id": m.task_id,
        "execution_id": m.execution_id,
        "migration_id": m.migration_id,
        "direction": "source_to_target",
        "phase": m.phase,
        "review_origin": Value::Null,
        "state_version": m.state_version,
        "owner": m.owner,
        "owner_epoch": m.owner_epoch,
        "source_owner": m.source_owner,
        "target_kind": "runner",
        "target_runner_id": m.target_runner_id,
        "target_attempt_id": m.target_attempt_id,
        "platform_instance_id": m.platform_instance_id,
        "image_digest": m.image_digest,
        "policy_version": m.policy_version,
        "manifest_digest": m.manifest_digest,
        "package_verified": matches!(m.phase.as_str(), "ready" | "source_released" | "committed" | "resumed"),
        "ready_credential_id": ready_credential_id,
        "source_release": m.source_release,
        "commit": m.commit,
        "start_intent": m.start_intent,
        "recovery_credential_id": Value::Null,
        "needs_review_reason": m.needs_review_reason,
        "created_at_unix_ms": m.created_at_unix_ms,
        "updated_at_unix_ms": m.updated_at_unix_ms
    })
}

fn read_request(stream: &mut TcpStream) -> Option<(String, String, HashMap<String, String>, Vec<u8>)> {
    let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
    let mut read_more = |scratch: &mut [u8]| -> Option<usize> {
        loop {
            match stream.read(scratch) {
                Ok(read) => return Some(read),
                Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(_) => return None,
            }
        }
    };
    let mut buffer = Vec::new();
    let mut scratch = [0u8; 4096];
    let header_end = loop {
        if let Some(position) = buffer.windows(4).position(|window| window == b"\r\n\r\n") {
            break position;
        }
        let read = read_more(&mut scratch)?;
        if read == 0 {
            return None;
        }
        buffer.extend_from_slice(&scratch[..read]);
        if buffer.len() > 1024 * 1024 {
            return None;
        }
    };
    let header_text = String::from_utf8_lossy(&buffer[..header_end]).to_string();
    let mut lines = header_text.split("\r\n");
    let request_line = lines.next()?;
    let mut parts = request_line.split_whitespace();
    let method = parts.next()?.to_string();
    let path = parts.next()?.to_string();
    let mut headers = HashMap::new();
    for line in lines {
        if let Some((name, value)) = line.split_once(':') {
            headers.insert(name.trim().to_ascii_lowercase(), value.trim().to_string());
        }
    }
    let content_length = headers
        .get("content-length")
        .and_then(|value| value.parse::<usize>().ok())
        .unwrap_or(0);
    if content_length > 16 * 1024 * 1024 {
        return None;
    }
    let mut body = buffer[(header_end + 4)..].to_vec();
    while body.len() < content_length {
        let read = read_more(&mut scratch)?;
        if read == 0 {
            return None;
        }
        body.extend_from_slice(&scratch[..read]);
        if body.len() > content_length + 16 * 1024 * 1024 {
            return None;
        }
    }
    body.truncate(content_length);
    Some((method, path, headers, body))
}

fn send_json(stream: &mut TcpStream, status: u16, value: &Value) {
    let body = serde_json::to_vec(value).unwrap();
    let reason = match status {
        200 => "OK",
        201 => "Created",
        400 => "Bad Request",
        401 => "Unauthorized",
        404 => "Not Found",
        409 => "Conflict",
        412 => "Precondition Failed",
        500 => "Internal Server Error",
        _ => "Error",
    };
    let head = format!(
        "HTTP/1.1 {status} {reason}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        body.len()
    );
    let _ = stream.write_all(head.as_bytes());
    let _ = stream.write_all(&body);
    let _ = stream.flush();
}

fn api_error(stream: &mut TcpStream, status: u16, code: &str, message: &str) {
    let body = json!({
        "code": code,
        "message": message,
        "operation_id": "op-mock",
        "authoritative_state_required": false,
        "details": {},
        "status": status
    });
    send_json(stream, status, &body);
}

fn envelope_body(body: &[u8]) -> Result<(Value, Value), String> {
    let value: Value = serde_json::from_slice(body).map_err(|error| format!("bad json: {error}"))?;
    if value.get("protocol_version").and_then(Value::as_u64) != Some(1) {
        return Err("protocol_version must be 1".into());
    }
    let request_id = value
        .get("request_id")
        .and_then(Value::as_str)
        .ok_or_else(|| "missing request_id".to_string())?;
    if !eb_transfer::is_valid_wire_id(request_id) {
        return Err("invalid request_id".into());
    }
    let body = value.get("body").cloned().ok_or_else(|| "missing body".to_string())?;
    Ok((value, body))
}

fn handle_connection(
    mut stream: TcpStream,
    token: &str,
    state: &Arc<Mutex<MockState>>,
    drop_commit_reply_once: &Arc<AtomicBool>,
    drop_source_release_reply_once: &Arc<AtomicBool>,
    drop_get_replies: &Arc<AtomicUsize>,
    fail_source_release_once: &Arc<AtomicBool>,
    fail_commit_once: &Arc<AtomicBool>,
) {
    let Some((method, path, headers, body)) = read_request(&mut stream) else {
        return;
    };
    {
        let mut guard = state.lock().unwrap();
        guard.requests.push((method.clone(), path.clone()));
    }
    let authorization = headers.get("authorization").cloned().unwrap_or_default();
    let segments: Vec<&str> = path.trim_start_matches('/').split('/').collect();
    if segments.first() == Some(&"internal") {
        if segments.as_slice() == ["internal", "runners", "register"] && method == "POST" {
            let pairing = state.lock().unwrap().pairing_token.clone();
            if authorization != format!("Bearer {pairing}") {
                api_error(
                    &mut stream,
                    401,
                    "unauthorized",
                    "missing or invalid pairing token",
                );
                return;
            }
            handle_register_runner(&mut stream, state, &body);
            return;
        }
        if segments.len() == 5
            && segments[0] == "internal"
            && segments[1] == "runners"
            && segments[3] == "start"
            && method == "POST"
        {
            let runner_id = segments[2].to_string();
            let credential = state
                .lock()
                .unwrap()
                .runner_credentials
                .get(&runner_id)
                .cloned();
            let Some(credential) = credential else {
                api_error(&mut stream, 403, "runner_scope_denied", "unknown runner");
                return;
            };
            if authorization != format!("Bearer {credential}") {
                api_error(
                    &mut stream,
                    403,
                    "runner_scope_denied",
                    "runner credential does not match path runner id",
                );
                return;
            }
            match segments[4] {
                "claim" => handle_claim_start(&mut stream, state, &runner_id, &body),
                "ack" => handle_ack_start(&mut stream, state, &runner_id, &body),
                _ => api_error(&mut stream, 404, "not_found", "unknown route"),
            }
            return;
        }
        api_error(&mut stream, 404, "not_found", "unknown route");
        return;
    }
    if authorization != format!("Bearer {token}") {
        api_error(&mut stream, 401, "unauthorized", "missing or invalid bearer token");
        return;
    }
    if segments.as_slice() == ["v1", "capabilities"] && method == "GET" {
        send_json(
            &mut stream,
            200,
            &json!({"protocol_version": 1, "features": ["handoff_v1"]}),
        );
        return;
    }
    if segments.as_slice() == ["v1", "migrations"] && method == "POST" {
        match envelope_body(&body) {
            Ok((envelope, body)) => handle_create_migration(&mut stream, state, &envelope, &body),
            Err(message) => api_error(&mut stream, 400, "invalid_request", &message),
        }
        return;
    }
    if segments.len() >= 3 && segments[0] == "v1" && segments[1] == "migrations" {
        let migration_id = segments[2].to_string();
        if !eb_transfer::is_valid_wire_id(&migration_id) {
            api_error(&mut stream, 400, "invalid_request", "invalid migration id");
            return;
        }
        match (method.as_str(), segments.len()) {
            ("GET", 3) => handle_get_migration(
                &mut stream,
                state,
                &migration_id,
                drop_get_replies,
            ),
            ("POST", 4) if segments[3] == "uploads" => match envelope_body(&body) {
                Ok((_, body)) => handle_create_upload(&mut stream, state, &migration_id, &body),
                Err(message) => api_error(&mut stream, 400, "invalid_request", &message),
            },
            ("PUT", 7) if segments[3] == "uploads" && segments[5] == "chunks" => {
                handle_put_chunk(
                    &mut stream,
                    state,
                    &migration_id,
                    segments[4],
                    segments[6],
                    &headers,
                    &body,
                );
            }
            ("POST", 6) if segments[3] == "uploads" && segments[5] == "complete" => {
                match envelope_body(&body) {
                    Ok((_, body)) => {
                        handle_complete_upload(&mut stream, state, &migration_id, segments[4], &body)
                    }
                    Err(message) => api_error(&mut stream, 400, "invalid_request", &message),
                }
            }
            ("POST", 4) if segments[3] == "validate" => match envelope_body(&body) {
                Ok((_, body)) => handle_validate(&mut stream, state, &migration_id, &body),
                Err(message) => api_error(&mut stream, 400, "invalid_request", &message),
            },
            ("POST", 4) if segments[3] == "source-release" => match envelope_body(&body) {
                Ok((envelope, body)) => handle_source_release(
                    &mut stream,
                    state,
                    &migration_id,
                    &envelope,
                    &body,
                    drop_source_release_reply_once,
                    fail_source_release_once,
                ),
                Err(message) => api_error(&mut stream, 400, "invalid_request", &message),
            },
            ("POST", 4) if segments[3] == "commit" => match envelope_body(&body) {
                Ok((envelope, body)) => handle_commit(
                    &mut stream,
                    state,
                    &migration_id,
                    &envelope,
                    &body,
                    drop_commit_reply_once,
                    fail_commit_once,
                ),
                Err(message) => api_error(&mut stream, 400, "invalid_request", &message),
            },
            _ => api_error(&mut stream, 404, "not_found", "unknown route"),
        }
        return;
    }
    api_error(&mut stream, 404, "not_found", "unknown route");
}

fn handle_create_migration(
    stream: &mut TcpStream,
    state: &Arc<Mutex<MockState>>,
    envelope: &Value,
    body: &Value,
) {
    let idempotency_key = envelope
        .get("idempotency_key")
        .and_then(Value::as_str)
        .unwrap_or("");
    if idempotency_key.is_empty() {
        api_error(stream, 400, "idempotency_key_required", "missing idempotency key");
        return;
    }
    let field = |name: &str| -> Option<String> {
        body.get(name)
            .and_then(Value::as_str)
            .map(str::to_string)
    };
    let required = [
        "task_id",
        "execution_id",
        "migration_id",
        "source_runner_id",
        "source_attempt_id",
        "target_runner_id",
        "target_attempt_id",
        "platform_instance_id",
        "image_digest",
    ];
    let mut values = HashMap::new();
    for name in required {
        let Some(value) = field(name) else {
            api_error(stream, 400, "invalid_request", &format!("missing {name}"));
            return;
        };
        if !eb_transfer::is_valid_wire_id(&value) && name != "image_digest" {
            api_error(stream, 400, "invalid_request", &format!("invalid {name}"));
            return;
        }
        values.insert(name, value);
    }
    if !eb_transfer::is_valid_sha256(values.get("image_digest").unwrap()) {
        api_error(stream, 400, "invalid_request", "invalid image_digest");
        return;
    }
    let source_epoch = body.get("source_epoch").and_then(Value::as_u64).unwrap_or(0);
    let policy_version = body.get("policy_version").and_then(Value::as_u64).unwrap_or(0);
    if source_epoch == 0 || policy_version == 0 {
        api_error(stream, 400, "invalid_request", "epoch/policy_version must be >= 1");
        return;
    }
    let fingerprint = serde_json::to_string(body).unwrap();
    let migration_id = values["migration_id"].clone();
    let mut guard = state.lock().unwrap();
    if let Some((stored_fingerprint, view)) = guard.idempotency.get(idempotency_key) {
        if stored_fingerprint != &fingerprint {
            api_error(stream, 409, "idempotency_conflict", "key reused with different body");
            return;
        }
        send_json(stream, 200, &json!({"migration": view}));
        return;
    }
    if let Some(existing) = guard.migrations.get(&migration_id) {
        if existing.task_id != values["task_id"]
            || existing.execution_id != values["execution_id"]
            || existing.image_digest != values["image_digest"]
            || existing.policy_version != policy_version
        {
            api_error(stream, 409, "migration_exists", "migration id already used");
            return;
        }
        let view = view(existing);
        send_json(stream, 200, &json!({"migration": view}));
        return;
    }
    let now = eb_transfer::now_unix_ms();
    let owner = json!({
        "kind": "source",
        "runner_id": values["source_runner_id"],
        "attempt_id": values["source_attempt_id"],
        "execution_epoch": source_epoch
    });
    let migration = Migration {
        task_id: values["task_id"].clone(),
        execution_id: values["execution_id"].clone(),
        migration_id: migration_id.clone(),
        source_runner_id: values["source_runner_id"].clone(),
        source_attempt_id: values["source_attempt_id"].clone(),
        source_epoch,
        target_runner_id: values["target_runner_id"].clone(),
        target_attempt_id: values["target_attempt_id"].clone(),
        platform_instance_id: values["platform_instance_id"].clone(),
        image_digest: values["image_digest"].clone(),
        policy_version,
        phase: "preparing".into(),
        state_version: 1,
        owner: owner.clone(),
        owner_epoch: source_epoch,
        source_owner: owner,
        manifest_digest: None,
        package_bytes: None,
        upload_id: None,
        uploads: HashMap::new(),
        credential: None,
        credential_consumed: false,
        source_release: None,
        commit: None,
        start_intent: None,
        needs_review_reason: None,
        created_at_unix_ms: now,
        updated_at_unix_ms: now,
    };
    let view = view(&migration);
    guard.migrations.insert(migration_id, migration);
    guard
        .idempotency
        .insert(idempotency_key.to_string(), (fingerprint, view.clone()));
    send_json(stream, 200, &json!({"migration": view}));
}

fn handle_get_migration(
    stream: &mut TcpStream,
    state: &Arc<Mutex<MockState>>,
    migration_id: &str,
    drop_get_replies: &Arc<AtomicUsize>,
) {
    if drop_get_replies
        .try_update(Ordering::SeqCst, Ordering::SeqCst, |remaining| {
            remaining.checked_sub(1)
        })
        .is_ok()
    {
        return;
    }
    let guard = state.lock().unwrap();
    match guard.migrations.get(migration_id) {
        Some(migration) => send_json(stream, 200, &json!({"migration": view(migration)})),
        None => api_error(stream, 404, "migration_not_found", "no such migration"),
    }
}

fn handle_register_runner(stream: &mut TcpStream, state: &Arc<Mutex<MockState>>, body: &[u8]) {
    let Ok(value) = serde_json::from_slice::<Value>(body) else {
        api_error(stream, 400, "invalid_request", "bad json");
        return;
    };
    let Some(runner_id) = value.get("runner_id").and_then(Value::as_str) else {
        api_error(stream, 400, "invalid_request", "missing runner_id");
        return;
    };
    if !eb_transfer::is_valid_wire_id(runner_id) {
        api_error(stream, 400, "invalid_request", "invalid runner_id");
        return;
    }
    let credential = format!("rt-{}", eb_transfer::random_hex(8).unwrap());
    let mut guard = state.lock().unwrap();
    guard
        .runner_credentials
        .insert(runner_id.to_string(), credential.clone());
    guard.audits.push("runner_registered".into());
    send_json(
        stream,
        200,
        &json!({
            "tenant_id": "tenant-test",
            "runner_id": runner_id,
            "incarnation": "inc-mock-1",
            "runner_credential": credential
        }),
    );
}

fn handle_claim_start(
    stream: &mut TcpStream,
    state: &Arc<Mutex<MockState>>,
    runner_id: &str,
    body: &[u8],
) {
    let Ok(body) = serde_json::from_slice::<Value>(body) else {
        api_error(stream, 400, "invalid_request", "bad json");
        return;
    };
    let field = |name: &str| body.get(name).and_then(Value::as_str).unwrap_or("");
    let migration_id = field("migration_id");
    let attempt_id = field("attempt_id");
    let platform_instance_id = field("platform_instance_id");
    let execution_epoch = body
        .get("execution_epoch")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let mut guard = state.lock().unwrap();
    let Some(migration) = guard.migrations.get_mut(migration_id) else {
        api_error(stream, 404, "migration_not_found", "no such migration");
        return;
    };
    if !matches!(migration.phase.as_str(), "committed" | "resumed") {
        api_error(stream, 409, "not_committed", "no start intent exists before commit");
        return;
    }
    if execution_epoch != migration.owner_epoch {
        api_error(stream, 409, "epoch_fenced", "old epoch start message replayed");
        return;
    }
    let Some(intent) = migration.start_intent.clone() else {
        api_error(stream, 409, "start_intent_missing", "no start intent recorded");
        return;
    };
    if runner_id != intent["runner_id"]
        || attempt_id != intent["attempt_id"].as_str().unwrap_or("")
        || platform_instance_id != intent["platform_instance_id"].as_str().unwrap_or("")
        || execution_epoch
            != intent["execution_epoch"].as_u64().unwrap_or_default()
    {
        api_error(
            stream,
            409,
            "second_writer_denied",
            "start claim does not match the bound attempt/platform instance",
        );
        return;
    }
    let state_name = intent["start_state"].as_str().unwrap_or("");
    if state_name == "canceled" {
        api_error(stream, 409, "second_writer_denied", "start intent was canceled");
        return;
    }
    let mut replayed = true;
    let new_state = if state_name == "issued" {
        replayed = false;
        let now = eb_transfer::now_unix_ms();
        if let Some(stored) = migration.start_intent.as_mut() {
            stored["start_state"] = json!("claimed_unknown");
            stored["claimed_at_unix_ms"] = json!(now);
        }
        migration.state_version += 1;
        migration.updated_at_unix_ms = now;
        guard.audits.push("claim_start".into());
        "claimed_unknown"
    } else {
        state_name
    };
    let intent_id = intent["intent_id"].as_str().unwrap_or("").to_string();
    send_json(
        stream,
        200,
        &json!({
            "intent_id": intent_id,
            "migration_id": migration_id,
            "attempt_id": attempt_id,
            "platform_instance_id": platform_instance_id,
            "execution_epoch": execution_epoch,
            "start_state": new_state,
            "replayed": replayed
        }),
    );
}

fn handle_ack_start(
    stream: &mut TcpStream,
    state: &Arc<Mutex<MockState>>,
    runner_id: &str,
    body: &[u8],
) {
    let Ok(body) = serde_json::from_slice::<Value>(body) else {
        api_error(stream, 400, "invalid_request", "bad json");
        return;
    };
    let field = |name: &str| body.get(name).and_then(Value::as_str).unwrap_or("");
    let migration_id = field("migration_id");
    let intent_id = field("intent_id");
    let attempt_id = field("attempt_id");
    let platform_instance_id = field("platform_instance_id");
    let execution_epoch = body
        .get("execution_epoch")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let confirmed_resumed = body
        .get("confirmed_resumed")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let mut guard = state.lock().unwrap();
    let Some(migration) = guard.migrations.get_mut(migration_id) else {
        api_error(stream, 404, "migration_not_found", "no such migration");
        return;
    };
    if !matches!(migration.phase.as_str(), "committed" | "resumed") {
        api_error(stream, 409, "not_committable", "migration is not in a startable state");
        return;
    }
    if execution_epoch != migration.owner_epoch {
        api_error(stream, 409, "epoch_fenced", "old epoch start confirmation replayed");
        return;
    }
    let Some(intent) = migration.start_intent.clone() else {
        api_error(stream, 409, "start_intent_missing", "no start intent recorded");
        return;
    };
    if runner_id != intent["runner_id"]
        || intent_id != intent["intent_id"].as_str().unwrap_or("")
        || attempt_id != intent["attempt_id"].as_str().unwrap_or("")
        || platform_instance_id != intent["platform_instance_id"].as_str().unwrap_or("")
    {
        api_error(
            stream,
            409,
            "second_writer_denied",
            "start confirmation does not match the bound attempt/platform instance",
        );
        return;
    }
    if !confirmed_resumed {
        api_error(stream, 409, "start_not_resumed", "agent resume was not confirmed");
        return;
    }
    let state_name = intent["start_state"].as_str().unwrap_or("");
    if state_name == "issued" {
        api_error(stream, 409, "start_not_claimed", "start must be claimed before confirmation");
        return;
    }
    if state_name == "canceled" {
        api_error(stream, 409, "second_writer_denied", "start intent was canceled");
        return;
    }
    if state_name == "confirmed" {
        let phase = migration.phase.clone();
        send_json(
            stream,
            200,
            &json!({
                "intent_id": intent_id,
                "start_state": "confirmed",
                "phase": phase,
                "replayed": true
            }),
        );
        return;
    }
    let now = eb_transfer::now_unix_ms();
    if let Some(stored) = migration.start_intent.as_mut() {
        stored["start_state"] = json!("confirmed");
        stored["confirmed_at_unix_ms"] = json!(now);
    }
    if migration.phase == "committed" {
        migration.phase = "resumed".into();
    }
    migration.state_version += 1;
    migration.updated_at_unix_ms = now;
    let phase = migration.phase.clone();
    guard.audits.push("ack_start".into());
    guard.events.push("execution_resumed".into());
    send_json(
        stream,
        200,
        &json!({
            "intent_id": intent_id,
            "start_state": "confirmed",
            "phase": phase,
            "replayed": false
        }),
    );
}

fn handle_create_upload(
    stream: &mut TcpStream,
    state: &Arc<Mutex<MockState>>,
    migration_id: &str,
    body: &Value,
) {
    let manifest_digest = body
        .get("manifest_digest")
        .and_then(Value::as_str)
        .unwrap_or("");
    let total_size = body.get("total_size").and_then(Value::as_u64).unwrap_or(0);
    if !eb_transfer::is_valid_sha256(manifest_digest)
        || total_size == 0
        || total_size > 16 * 1024 * 1024
    {
        api_error(stream, 400, "invalid_request", "bad upload manifest digest/size");
        return;
    }
    let mut guard = state.lock().unwrap();
    let Some(migration) = guard.migrations.get_mut(migration_id) else {
        api_error(stream, 404, "migration_not_found", "no such migration");
        return;
    };
    if !matches!(
        migration.phase.as_str(),
        "preparing" | "quiescing" | "exporting" | "validating"
    ) {
        api_error(stream, 409, "invalid_phase", "migration phase does not accept uploads");
        return;
    }
    if let Some(bound) = &migration.manifest_digest {
        if bound != manifest_digest {
            api_error(stream, 409, "manifest_digest_mismatch", "digest bound to migration");
            return;
        }
    }
    let upload_id = format!("upload-{}", eb_transfer::random_hex(8).unwrap());
    migration.uploads.insert(
        upload_id.clone(),
        Upload {
            manifest_digest: manifest_digest.to_string(),
            total_size,
            chunks: BTreeMap::new(),
            completed: false,
        },
    );
    send_json(
        stream,
        200,
        &json!({
            "upload_id": upload_id,
            "manifest_digest": manifest_digest,
            "total_size": total_size,
            "chunk_size": 65536,
            "completed": false
        }),
    );
}

fn handle_put_chunk(
    stream: &mut TcpStream,
    state: &Arc<Mutex<MockState>>,
    migration_id: &str,
    upload_id: &str,
    index_text: &str,
    headers: &HashMap<String, String>,
    body: &[u8],
) {
    let Ok(index) = index_text.parse::<u64>() else {
        api_error(stream, 400, "invalid_request", "bad chunk index");
        return;
    };
    if body.is_empty() || body.len() > 65536 {
        api_error(stream, 400, "invalid_request", "bad chunk size");
        return;
    }
    let digest = sha256_bytes(body);
    if let Some(claimed) = headers.get("x-chunk-sha256") {
        if claimed != &digest {
            api_error(stream, 400, "chunk_digest_mismatch", "chunk digest mismatch");
            return;
        }
    }
    let mut guard = state.lock().unwrap();
    let Some(migration) = guard.migrations.get_mut(migration_id) else {
        api_error(stream, 404, "migration_not_found", "no such migration");
        return;
    };
    if !matches!(
        migration.phase.as_str(),
        "preparing" | "quiescing" | "exporting"
    ) {
        api_error(stream, 409, "invalid_phase", "chunks not accepted in phase");
        return;
    }
    let Some(upload) = migration.uploads.get_mut(upload_id) else {
        api_error(stream, 404, "upload_not_found", "no such upload");
        return;
    };
    let mut replayed = false;
    if let Some(existing) = upload.chunks.get(&index) {
        if existing != body {
            api_error(stream, 409, "chunk_conflict", "different bytes at same index");
            return;
        }
        replayed = true;
    } else {
        upload.chunks.insert(index, body.to_vec());
    }
    send_json(
        stream,
        200,
        &json!({
            "upload_id": upload_id,
            "index": index,
            "offset": index * 65536,
            "digest": digest,
            "replayed": replayed
        }),
    );
}

fn handle_complete_upload(
    stream: &mut TcpStream,
    state: &Arc<Mutex<MockState>>,
    migration_id: &str,
    upload_id: &str,
    _body: &Value,
) {
    let mut guard = state.lock().unwrap();
    let Some(migration) = guard.migrations.get_mut(migration_id) else {
        api_error(stream, 404, "migration_not_found", "no such migration");
        return;
    };
    if !matches!(
        migration.phase.as_str(),
        "preparing" | "quiescing" | "exporting"
    ) {
        api_error(stream, 409, "invalid_phase", "complete not allowed in phase");
        return;
    }
    let (manifest_digest, total_size, completed, chunks) = {
        let Some(upload) = migration.uploads.get(upload_id) else {
            api_error(stream, 404, "upload_not_found", "no such upload");
            return;
        };
        (
            upload.manifest_digest.clone(),
            upload.total_size,
            upload.completed,
            upload.chunks.clone(),
        )
    };
    if completed {
        send_json(
            stream,
            200,
            &json!({
                "upload_id": upload_id,
                "completed": true,
                "manifest_digest": manifest_digest,
                "total_size": total_size,
                "replayed": true
            }),
        );
        return;
    }
    let mut joined = Vec::new();
    let mut offset = 0u64;
    let count = chunks.len() as u64;
    if count == 0 || count > 1024 {
        api_error(stream, 409, "upload_incomplete", "no chunks");
        return;
    }
    for index in 0..count {
        let Some(chunk) = chunks.get(&index) else {
            api_error(stream, 409, "upload_incomplete", "chunk gap");
            return;
        };
        if chunk.len() < 65536 && index + 1 != count {
            api_error(stream, 409, "upload_incomplete", "non-final chunk too short");
            return;
        }
        joined.extend_from_slice(chunk);
        offset += chunk.len() as u64;
    }
    if offset != total_size || joined.len() as u64 != total_size {
        api_error(stream, 409, "size_mismatch", "chunks do not cover total_size");
        return;
    }
    if sha256_bytes(&joined) != manifest_digest {
        api_error(stream, 409, "digest_mismatch", "assembled digest mismatch");
        return;
    }
    let package: E2HandoffPackage = match serde_json::from_slice(&joined) {
        Ok(package) => package,
        Err(error) => {
            api_error(stream, 400, "invalid_package", &format!("bad E2 package: {error}"));
            return;
        }
    };
    if let Err(error) = package.validate() {
        api_error(stream, 400, "invalid_package", &error.to_string());
        return;
    }
    let now = eb_transfer::now_unix_ms();
    migration.manifest_digest = Some(manifest_digest.clone());
    migration.package_bytes = Some(joined);
    migration.upload_id = Some(upload_id.to_string());
    migration.phase = "exporting".into();
    migration.state_version += 1;
    migration.updated_at_unix_ms = now;
    if let Some(upload) = migration.uploads.get_mut(upload_id) {
        upload.completed = true;
    }
    let view = view(migration);
    guard.packages.push(package);
    send_json(
        stream,
        200,
        &json!({
            "upload_id": upload_id,
            "completed": true,
            "manifest_digest": manifest_digest,
            "total_size": total_size,
            "replayed": false,
            "migration": view
        }),
    );
}

fn handle_validate(
    stream: &mut TcpStream,
    state: &Arc<Mutex<MockState>>,
    migration_id: &str,
    _body: &Value,
) {
    let mut guard = state.lock().unwrap();
    let force_needs_review = guard.force_needs_review;
    let Some(migration) = guard.migrations.get_mut(migration_id) else {
        api_error(stream, 404, "migration_not_found", "no such migration");
        return;
    };
    if migration.phase == "ready" {
        let credential = migration
            .credential
            .clone()
            .expect("ready migration has credential");
        let view = view(migration);
        send_json(
            stream,
            200,
            &json!({
                "migration": view,
                "ready_credential": credential,
                "needs_review": false,
                "replayed": true,
                "tool_call_count": 0,
                "non_retryable_tool_calls": 0
            }),
        );
        return;
    }
    if migration.phase == "needs_review" {
        let reason = migration
            .needs_review_reason
            .clone()
            .unwrap_or_else(|| "review required".into());
        let view = view(migration);
        send_json(
            stream,
            200,
            &json!({
                "migration": view,
                "ready_credential": Value::Null,
                "needs_review": true,
                "replayed": false,
                "reason": reason,
                "tool_call_count": 0,
                "non_retryable_tool_calls": 0
            }),
        );
        return;
    }
    if !matches!(migration.phase.as_str(), "exporting" | "validating") {
        api_error(stream, 409, "invalid_phase", "validate requires exported package");
        return;
    }
    let Some(bytes) = migration.package_bytes.clone() else {
        api_error(stream, 409, "upload_not_ready", "no completed package");
        return;
    };
    let Ok(package) = serde_json::from_slice::<E2HandoffPackage>(&bytes) else {
        api_error(stream, 400, "invalid_package", "package parse failed");
        return;
    };
    if package.policy.policy_version != migration.policy_version {
        api_error(stream, 409, "policy_version_mismatch", "policy version mismatch");
        return;
    }
    let now = eb_transfer::now_unix_ms();
    if force_needs_review || package.needs_review() {
        migration.phase = "needs_review".into();
        migration.needs_review_reason = Some("tool call effect_confirmed=false".into());
        migration.state_version += 1;
        migration.updated_at_unix_ms = now;
        let view = view(migration);
        send_json(
            stream,
            200,
            &json!({
                "migration": view,
                "ready_credential": Value::Null,
                "needs_review": true,
                "replayed": false,
                "reason": "tool call effect_confirmed=false",
                "tool_call_count": package.events.tool_calls.len(),
                "non_retryable_tool_calls": package.events.tool_calls.iter().filter(|call| !call.retry_allowed).count()
            }),
        );
        return;
    }
    let manifest_digest = migration.manifest_digest.clone().unwrap();
    let credential = ReadyCredential {
        credential_version: 1,
        credential_id: format!("cred-{}", eb_transfer::random_hex(8).unwrap()),
        migration_id: migration.migration_id.clone(),
        task_id: migration.task_id.clone(),
        target_runner_id: migration.target_runner_id.clone(),
        target_attempt_id: migration.target_attempt_id.clone(),
        platform_instance_id: migration.platform_instance_id.clone(),
        manifest_digest,
        image_digest: migration.image_digest.clone(),
        policy_version: migration.policy_version,
        issued_epoch: migration.source_epoch,
        issued_at_unix_ms: now,
        expires_at_unix_ms: now + 300_000,
    };
    migration.credential = Some(credential.clone());
    migration.credential_consumed = false;
    migration.phase = "ready".into();
    migration.state_version += 1;
    migration.updated_at_unix_ms = now;
    let view = view(migration);
    send_json(
        stream,
        200,
        &json!({
            "migration": view,
            "ready_credential": credential,
            "needs_review": false,
            "replayed": false,
            "tool_call_count": package.events.tool_calls.len(),
            "non_retryable_tool_calls": package.events.tool_calls.iter().filter(|call| !call.retry_allowed).count()
        }),
    );
}

fn handle_source_release(
    stream: &mut TcpStream,
    state: &Arc<Mutex<MockState>>,
    migration_id: &str,
    envelope: &Value,
    body: &Value,
    drop_reply_once: &Arc<AtomicBool>,
    fail_once: &Arc<AtomicBool>,
) {
    let idempotency_key = envelope
        .get("idempotency_key")
        .and_then(Value::as_str)
        .unwrap_or("");
    if idempotency_key.is_empty() {
        api_error(stream, 400, "idempotency_key_required", "missing idempotency key");
        return;
    }
    if fail_once.swap(false, Ordering::SeqCst) {
        api_error(stream, 500, "injected_source_release_failure", "injected failure");
        return;
    }
    let field = |name: &str| {
        body.get(name)
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string()
    };
    let source_runner_id = field("source_runner_id");
    let source_epoch = body.get("source_epoch").and_then(Value::as_u64).unwrap_or(0);
    let manifest_digest = field("manifest_digest");
    let stop_proof_digest = field("stop_proof_digest");
    if !eb_transfer::is_valid_sha256(&manifest_digest)
        || !eb_transfer::is_valid_sha256(&stop_proof_digest)
        || source_epoch == 0
    {
        api_error(stream, 400, "invalid_request", "bad source-release body");
        return;
    }
    let fingerprint = serde_json::to_string(body).unwrap();
    let mut guard = state.lock().unwrap();
    if let Some((stored_fingerprint, view)) = guard.idempotency.get(idempotency_key) {
        if stored_fingerprint != &fingerprint {
            api_error(stream, 409, "idempotency_conflict", "key reused with different body");
            return;
        }
        send_json(stream, 200, &json!({"migration": view}));
        return;
    }
    let Some(migration) = guard.migrations.get_mut(migration_id) else {
        api_error(stream, 404, "migration_not_found", "no such migration");
        return;
    };
    if migration.phase != "ready" {
        api_error(stream, 409, "invalid_phase", "source-release requires ready phase");
        return;
    }
    if migration.source_runner_id != source_runner_id
        || migration.source_epoch != source_epoch
        || migration.manifest_digest.as_deref() != Some(manifest_digest.as_str())
    {
        api_error(stream, 409, "source_release_mismatch", "source release bindings mismatch");
        return;
    }
    if migration
        .source_release
        .as_ref()
        .and_then(|release| release.get("stop_proof_digest"))
        .and_then(Value::as_str)
        == Some(stop_proof_digest.as_str())
    {
        api_error(stream, 409, "source_release_replayed", "stop proof already used");
        return;
    }
    let now = eb_transfer::now_unix_ms();
    migration.source_release = Some(json!({
        "source_runner_id": source_runner_id,
        "source_epoch": source_epoch,
        "manifest_digest": manifest_digest,
        "stop_proof_digest": stop_proof_digest,
        "released_at_unix_ms": now
    }));
    migration.phase = "source_released".into();
    migration.state_version += 1;
    migration.updated_at_unix_ms = now;
    let view = view(migration);
    let drop_reply = drop_reply_once.swap(false, Ordering::SeqCst);
    if !drop_reply {
        guard
            .idempotency
            .insert(idempotency_key.to_string(), (fingerprint, view.clone()));
    }
    if drop_reply {
        drop(guard);
        return;
    }
    send_json(stream, 200, &json!({"migration": view}));
}

fn handle_commit(
    stream: &mut TcpStream,
    state: &Arc<Mutex<MockState>>,
    migration_id: &str,
    envelope: &Value,
    body: &Value,
    drop_reply_once: &Arc<AtomicBool>,
    fail_once: &Arc<AtomicBool>,
) {
    let idempotency_key = envelope
        .get("idempotency_key")
        .and_then(Value::as_str)
        .unwrap_or("");
    if idempotency_key.is_empty() {
        api_error(stream, 400, "idempotency_key_required", "missing idempotency key");
        return;
    }
    if fail_once.swap(false, Ordering::SeqCst) {
        api_error(stream, 500, "injected_commit_failure", "injected failure");
        return;
    }
    let fingerprint = serde_json::to_string(body).unwrap();
    let mut guard = state.lock().unwrap();
    if let Some((stored_fingerprint, view)) = guard.idempotency.get(idempotency_key) {
        if stored_fingerprint != &fingerprint {
            api_error(stream, 409, "idempotency_conflict", "key reused with different body");
            return;
        }
        send_json(stream, 200, &json!({"migration": view}));
        return;
    }
    let Some(migration) = guard.migrations.get_mut(migration_id) else {
        api_error(stream, 404, "migration_not_found", "no such migration");
        return;
    };
    if migration.phase == "aborted" {
        api_error(stream, 409, "invalid_phase", "migration aborted");
        return;
    }
    if matches!(migration.phase.as_str(), "committed" | "resumed") {
        api_error(stream, 409, "credential_replayed", "credential already committed");
        return;
    }
    if migration.phase != "source_released" {
        api_error(stream, 409, "invalid_phase", "commit requires source_released");
        return;
    }
    let credential_value = body.get("ready_credential").cloned().unwrap_or(Value::Null);
    let Ok(credential) = serde_json::from_value::<ReadyCredential>(credential_value) else {
        api_error(stream, 400, "invalid_credential", "bad ready credential");
        return;
    };
    let Some(stored) = migration.credential.clone() else {
        api_error(stream, 409, "invalid_credential", "no stored credential");
        return;
    };
    if migration.credential_consumed || credential != stored {
        api_error(stream, 409, "credential_replayed", "credential mismatch or consumed");
        return;
    }
    if credential.credential_version != 1
        || credential.migration_id != migration.migration_id
        || credential.task_id != migration.task_id
        || credential.target_runner_id != migration.target_runner_id
        || credential.target_attempt_id != migration.target_attempt_id
        || credential.platform_instance_id != migration.platform_instance_id
        || credential.image_digest != migration.image_digest
        || credential.policy_version != migration.policy_version
        || credential.issued_epoch != migration.source_epoch
        || credential.manifest_digest != migration.manifest_digest.clone().unwrap_or_default()
    {
        api_error(stream, 409, "credential_binding_mismatch", "credential bindings mismatch");
        return;
    }
    let request_epoch = envelope.get("execution_epoch").and_then(Value::as_u64);
    if request_epoch.is_some_and(|epoch| epoch != migration.owner_epoch) {
        api_error(stream, 409, "stale_epoch", "request epoch does not match owner epoch");
        return;
    }
    let now = eb_transfer::now_unix_ms();
    let old_epoch = migration.owner_epoch;
    let new_epoch = old_epoch + 1;
    let old_owner = migration.owner.clone();
    let new_owner = json!({
        "kind": "target",
        "runner_id": migration.target_runner_id,
        "attempt_id": migration.target_attempt_id,
        "execution_epoch": new_epoch
    });
    let intent_id = format!("intent-{}", eb_transfer::random_hex(8).unwrap());
    migration.credential_consumed = true;
    migration.owner = new_owner.clone();
    migration.owner_epoch = new_epoch;
    migration.commit = Some(json!({
        "old_epoch": old_epoch,
        "new_epoch": new_epoch,
        "old_owner": old_owner,
        "new_owner": new_owner,
        "committed_at_unix_ms": now,
        "credential_id": credential.credential_id,
        "start_intent_id": intent_id,
        "manifest_digest": migration.manifest_digest
    }));
    migration.start_intent = Some(json!({
        "intent_id": intent_id,
        "runner_id": migration.target_runner_id,
        "attempt_id": migration.target_attempt_id,
        "platform_instance_id": migration.platform_instance_id,
        "execution_epoch": new_epoch,
        "start_state": "issued",
        "claimed_at_unix_ms": Value::Null,
        "confirmed_at_unix_ms": Value::Null
    }));
    migration.phase = "committed".into();
    migration.state_version += 1;
    migration.updated_at_unix_ms = now;
    let view = view(migration);
    let drop_reply = drop_reply_once.swap(false, Ordering::SeqCst);
    if !drop_reply {
        guard
            .idempotency
            .insert(idempotency_key.to_string(), (fingerprint, view.clone()));
    }
    if drop_reply {
        drop(guard);
        return;
    }
    send_json(stream, 200, &json!({"migration": view}));
}

/// A small helper for reading process argv/env in tests.
pub fn run_command(program: &str, args: &[&str]) -> (bool, String) {
    match Command::new(program).args(args).output() {
        Ok(output) => (
            output.status.success(),
            format!(
                "{}{}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            ),
        ),
        Err(error) => (false, error.to_string()),
    }
}
