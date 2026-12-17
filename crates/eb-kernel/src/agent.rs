//! Agent factory contract + capability declaration (FEAT#55 §9).
//!
//! Every unsupported capability is *visible*: `AgentCapabilities` fields are
//! claims the factory must stand behind, and `notes` carries human-readable
//! limits straight to the UI. The kernel refuses dispatches that need a
//! capability the factory did not declare — never a silent downgrade.

use crate::approvals::ApprovalScope;
use crate::id::*;
use crate::states::DispatchOutcome;
use serde::{Deserialize, Serialize};
use std::path::PathBuf;
use std::sync::mpsc;
use std::time::Duration;

/// What a factory can actually enforce. `false`/`None` means "not proven" —
/// surface it, do not paper over it.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgentCapabilities {
    /// Can resume a previously persisted backend session (needs #42 first).
    pub resume_session: bool,
    /// Events carry typed structure (tool calls, thoughts), not just text.
    pub structured_events: bool,
    /// The backend honors the requested working directory as a boundary.
    /// Declaring this does NOT mean a security sandbox — see `notes`.
    pub workspace_constraint: bool,
    /// The backend can pause for permission decisions mid-turn.
    pub permission_approval: bool,
    /// `cancel()` produces an acknowledgement, not just a best-effort signal.
    pub cancel_confirm: bool,
    /// The backend can answer "is the process actually alive" (maps to the
    /// host `ProcessSupervisor::poll_managed` once wired in).
    pub exit_probe: bool,
    /// Backend-declared concurrency ceiling; `None` = unknown, treated as 1.
    pub max_concurrent: Option<usize>,
    /// Human-readable limitations shown to users verbatim.
    #[serde(default)]
    pub notes: Vec<String>,
}

/// Everything needed to launch one worker attempt.
#[derive(Clone, Debug)]
pub struct WorkerSpec {
    pub worker_id: WorkerId,
    pub dispatch_id: DispatchId,
    pub prompt: String,
    pub workdir: PathBuf,
    pub read_only: bool,
    /// Authorization material by reference only — never persisted, never a
    /// plaintext secret in the snapshot or event log.
    pub auth: AuthContext,
    pub meta: serde_json::Value,
}

/// Opaque auth handle resolved by the host at spawn time.
#[derive(Clone, Debug, Default)]
pub struct AuthContext {
    /// e.g. provider profile name; interpretation is factory-specific.
    pub profile: Option<String>,
}

/// Events a worker reports upward. The kernel persists the interesting ones
/// and fans them out to subscribers.
#[derive(Debug)]
pub enum WorkerEvent {
    Status(String),
    Delta(String),
    /// Mid-turn permission ask. The reply Sender is stored by the kernel as
    /// the pending approval's resolver; see [`WorkerEventSink::ask_approval`].
    /// `ttl` bounds how long the kernel keeps the request pending.
    ApprovalRequested {
        scope: ApprovalScope,
        reply: mpsc::Sender<ApprovalReply>,
        ttl: Duration,
    },
    Result { outcome: DispatchOutcome },
    /// Process/resource exited. `code` is best-effort.
    Exited { code: Option<i32> },
    /// Backend acknowledged the cancel request.
    CancelAcknowledged,
    /// `ask_approval` hit its TTL unanswered; the kernel marks the record
    /// Expired. Internal — factories should use `WorkerEventSink::ask_approval`.
    ApprovalTimeout,
}

/// What an approval answer resolves to for the waiting worker.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ApprovalReply {
    Granted,
    Denied,
    /// Request invalidated (session/dispatch gone) or expired unanswered.
    Cancelled,
}

/// Sending half given to the factory at spawn. Cheap to clone; sending fails
/// once the kernel drops the receiver (kernel shutdown).
#[derive(Clone)]
pub struct WorkerEventSink {
    tx: mpsc::SyncSender<WorkerEvent>,
}

impl WorkerEventSink {
    pub fn channel(capacity: usize) -> (WorkerEventSink, mpsc::Receiver<WorkerEvent>) {
        let (tx, rx) = mpsc::sync_channel(capacity.max(1));
        (WorkerEventSink { tx }, rx)
    }

    pub fn emit(&self, event: WorkerEvent) -> Result<(), WorkerEventClosed> {
        self.tx.send(event).map_err(|_| WorkerEventClosed)
    }

    /// Ask for approval and block the worker thread until answered, denied,
    /// invalidated or `ttl` elapses. The kernel persists the Pending record
    /// before any client sees it; timeout resolves to `ApprovalReply::Cancelled`
    /// and the kernel marks the record Expired.
    pub fn ask_approval(
        &self,
        scope: ApprovalScope,
        ttl: Duration,
    ) -> Result<ApprovalReply, WorkerEventClosed> {
        let (reply_tx, reply_rx) = mpsc::channel();
        self.emit(WorkerEvent::ApprovalRequested { scope, reply: reply_tx, ttl })?;
        match reply_rx.recv_timeout(ttl) {
            Ok(reply) => Ok(reply),
            // Distinguish "nobody answered in time" from "kernel gone": the
            // kernel resolves the record as Expired when it sees the timeout
            // event below.
            Err(mpsc::RecvTimeoutError::Timeout) => {
                let _ = self.emit(WorkerEvent::ApprovalTimeout);
                Ok(ApprovalReply::Cancelled)
            }
            Err(mpsc::RecvTimeoutError::Disconnected) => Err(WorkerEventClosed),
        }
    }
}

impl std::fmt::Debug for WorkerEventSink {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("WorkerEventSink")
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct WorkerEventClosed;
impl std::fmt::Display for WorkerEventClosed {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("kernel closed the worker event channel")
    }
}
impl std::error::Error for WorkerEventClosed {}

/// Liveness answer for `WorkerHandle::poll_exit`. `Unknown` is NOT death —
/// it keeps resources accounted (P0.2).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WorkerLiveness {
    Running,
    Exited { code: Option<i32> },
    Unknown,
}

/// Handle the kernel keeps for a live worker. `cancel` must be idempotent.
pub trait WorkerHandle: Send {
    fn cancel(&self);
    /// Cheap liveness probe; `None`/`Unknown` means "cannot say".
    fn poll_exit(&self) -> WorkerLiveness {
        WorkerLiveness::Unknown
    }
}

/// Factory registration key → implementation.
pub trait AgentFactory: Send + Sync + 'static {
    fn id(&self) -> &str;
    fn capabilities(&self) -> AgentCapabilities;
    /// Spawn one worker. Must return promptly; the worker reports through
    /// `sink` on its own thread.
    fn spawn(&self, spec: WorkerSpec, sink: WorkerEventSink) -> Result<Box<dyn WorkerHandle>, String>;
    /// Best-effort orphan cleanup after an owner crash. Default: nothing.
    fn reap_orphans(&self, _data_dir: &std::path::Path) {}
}

// ---------- ACP stub ----------

/// Skeleton stand-in for the real ACP factory. It does NOT spawn processes;
/// it declares the capability shape the acp plugin can prove today so the
/// kernel's gating logic is exercised end-to-end. The real adapter lands when
/// `eb-plugin-acp-agent` is wrapped (post-#54); until then `spawn` fails
/// visibly rather than pretending to run an agent.
pub struct AcpStubFactory;

impl AgentFactory for AcpStubFactory {
    fn id(&self) -> &str {
        "acp"
    }

    fn capabilities(&self) -> AgentCapabilities {
        AgentCapabilities {
            // #42 not landed: session/load|list|resume unproven → false.
            resume_session: false,
            structured_events: true,   // ACP session/update carries typed updates
            workspace_constraint: true, // cwd is passed to session/new …
            permission_approval: true,  // session/request_permission exists …
            cancel_confirm: false,      // session/cancel has no ACK
            exit_probe: false,          // needs host ProcessSupervisor wiring (#44)
            max_concurrent: Some(1),    // ACP path is effectively serial today
            notes: vec![
                "cwd is a request, not a sandbox: the agent may write outside it".into(),
                "session/cancel is unacknowledged; timeouts surface as unconfirmed".into(),
                "resume requires #42 (session/load|list|resume)".into(),
            ],
        }
    }

    fn spawn(&self, _spec: WorkerSpec, _sink: WorkerEventSink) -> Result<Box<dyn WorkerHandle>, String> {
        Err("acp stub: real ACP adapter not wired yet (post-#54)".into())
    }
}

// ---------- fake factory for tests ----------

/// Scripted worker behavior for deterministic tests and downstream harnesses.
#[derive(Debug)]
pub enum FakeStep {
    /// Emit events then report a result.
    Emit(Vec<WorkerEvent>),
    /// Block until cancelled or `ms` elapses, then emit `on_done`.
    WaitThen { ms: u64, on_done: Vec<WorkerEvent> },
    /// Emit an approval request resolved by `respond_approval`.
    Ask(ApprovalScope),
}

/// A factory whose workers run a script. Tests inject behavior purely through
/// `push_script`; the kernel observes outcomes via the event channel.
pub struct FakeFactory {
    scripts: std::sync::Mutex<std::collections::VecDeque<Vec<FakeStep>>>,
    capabilities: AgentCapabilities,
}

impl FakeFactory {
    pub fn new(capabilities: AgentCapabilities) -> Self {
        Self {
            scripts: std::sync::Mutex::new(std::collections::VecDeque::new()),
            capabilities,
        }
    }

    /// Queue the script the NEXT spawned worker will run.
    pub fn push_script(&self, steps: Vec<FakeStep>) {
        self.scripts.lock().unwrap().push_back(steps);
    }
}

struct FakeHandle {
    cancelled: std::sync::atomic::AtomicBool,
    liveness: std::sync::Mutex<WorkerLiveness>,
}

impl WorkerHandle for FakeHandle {
    fn cancel(&self) {
        self.cancelled.store(true, std::sync::atomic::Ordering::SeqCst);
    }
    fn poll_exit(&self) -> WorkerLiveness {
        *self.liveness.lock().unwrap()
    }
}

impl FakeFactory {
    fn finish_worker(handle: std::sync::Arc<FakeHandle>, steps: Vec<FakeStep>, sink: WorkerEventSink) {
        std::thread::Builder::new()
            .name("eb-kernel-fake".into())
            .spawn(move || {
                for step in steps {
                    match step {
                        FakeStep::Emit(events) => {
                            for ev in events {
                                if sink.emit(ev).is_err() {
                                    return;
                                }
                            }
                        }
                        FakeStep::WaitThen { ms, on_done } => {
                            // Poll the cancel flag in small slices so tests
                            // stay fast.
                            let deadline = std::time::Instant::now() + Duration::from_millis(ms);
                            while std::time::Instant::now() < deadline {
                                if handle.cancelled.load(std::sync::atomic::Ordering::SeqCst) {
                                    break;
                                }
                                std::thread::sleep(Duration::from_millis(2));
                            }
                            for ev in on_done {
                                if sink.emit(ev).is_err() {
                                    return;
                                }
                            }
                        }
                        FakeStep::Ask(scope) => {
                            let _ = sink.ask_approval(scope, Duration::from_secs(30));
                        }
                    }
                }
            })
            .expect("spawn fake worker");
    }
}

impl AgentFactory for FakeFactory {
    fn id(&self) -> &str {
        "fake"
    }
    fn capabilities(&self) -> AgentCapabilities {
        self.capabilities.clone()
    }
    fn spawn(&self, _spec: WorkerSpec, sink: WorkerEventSink) -> Result<Box<dyn WorkerHandle>, String> {
        let steps = self
            .scripts
            .lock()
            .unwrap()
            .pop_front()
            .unwrap_or_default();
        let inner = std::sync::Arc::new(FakeHandle {
            cancelled: std::sync::atomic::AtomicBool::new(false),
            liveness: std::sync::Mutex::new(WorkerLiveness::Running),
        });
        Self::finish_worker(inner.clone(), steps, sink);
        Ok(Box::new(SharedFakeHandle { inner }))
    }
}

/// WorkerHandle whose liveness the test can drive through `set_exit`.
pub struct SharedFakeHandle {
    inner: std::sync::Arc<FakeHandle>,
}

impl SharedFakeHandle {
    pub fn set_liveness(&self, l: WorkerLiveness) {
        *self.inner.liveness.lock().unwrap() = l;
    }
}

impl WorkerHandle for SharedFakeHandle {
    fn cancel(&self) {
        self.inner.cancelled.store(true, std::sync::atomic::Ordering::SeqCst);
    }
    fn poll_exit(&self) -> WorkerLiveness {
        self.inner.poll_exit()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn acp_stub_declares_honest_capabilities() {
        let caps = AcpStubFactory.capabilities();
        assert!(!caps.resume_session);
        assert!(!caps.cancel_confirm);
        assert!(!caps.exit_probe);
        assert!(caps.structured_events);
        assert!(!caps.notes.is_empty());
    }
}
