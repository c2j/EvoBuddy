//! The host's adapter to the execution kernel (issue #55, P1).
//!
//! Every chat turn becomes a kernel run → task → dispatch: the kernel owns the
//! state, persists the intent before anything executes, and streams events back
//! through its durable log. This module is the seam between the two worlds and
//! contains no GTK.
//!
//! Three threads sit behind one [`KernelBridge`]:
//!
//! | thread     | job                                                            |
//! |------------|----------------------------------------------------------------|
//! | submit     | create_run → add_task → dispatch (with a bounded retry)        |
//! | forwarder  | one per dispatch: host `AgentEvent`s → kernel `WorkerEvent`s   |
//! | pump       | kernel event log → host `AgentEvent`s, terminal detection      |
//!
//! Two rules the rest of this file exists to keep:
//!
//! * **No silent inheritance.** A plan item approved under the old always-allow
//!   model is migrated into a *question* ([`Kernel::migrate_legacy_plan_grant`])
//!   and the turn is refused until the user answers it.
//! * **No silent downgrade.** A permission ask becomes a kernel approval; a
//!   scope the kernel refuses stays refused; a lock conflict or an unavailable
//!   kernel fails the bridge loudly instead of running the old direct path.
//!
//! The durable log keeps audit metadata only: rich payloads (blocks, artifacts,
//! file reports, permission cards) travel as a one-line summary plus an
//! in-memory reference, and degrade to that summary if the reference is gone.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::mpsc::{self, Receiver, Sender, SyncSender};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use eb_api::{
    AgentEvent, AgentSink, AgentStreamError, AnswerHandle, AnswerSource, PermissionDecision,
    PermissionOption, PermissionPrompter, PermissionRequest, PermissionResponder, PermissionScope,
    TurnContext,
};
use eb_kernel::{
    normalize_dir, AgentCapabilities, AgentFactory, ApprovalId, ApprovalRecord, ApprovalReply,
    ApprovalScope, DirPolicy, DispatchId, DispatchOutcome, DispatchStatus, EventCursor, IdempotencyKey,
    Kernel, KernelConfig, KernelError, KernelEvent, LegacyGrantId, LegacyGrantStatus, LegacyPlanGrant,
    PersistedEvent, ReviewVerdict, RunId, SessionHandle, TaskId, TaskSpec, WorkerEvent,
    WorkerEventSink, WorkerHandle, WorkerLiveness, WorkerSpec,
};
use serde_json::json;

use crate::agent::AgentRuntime;

/// The factory id every chat turn dispatches on.
const FACTORY_ID: &str = "host";
/// How often the pump re-reads the durable log. The kernel publishes live, but
/// a cursor read is the only lossless path, so the pump owns the cursor.
const POLL_INTERVAL: Duration = Duration::from_millis(8);
/// Ceiling on how long a worker may leave a permission ask open.
const APPROVAL_TTL: Duration = Duration::from_secs(600);
/// How long a migrated plan approval may wait for the user's re-confirmation.
const LEGACY_CONFIRM_TTL: Duration = Duration::from_secs(600);
/// How long a turn waits for a directory another turn still holds.
const DISPATCH_RETRY_BUDGET: Duration = Duration::from_secs(30);
/// Bound on one audit summary line in the durable log.
const SUMMARY_CAP: usize = 120;
/// Bound on the rich payloads kept in memory for one dispatch.
const MAX_PAYLOADS_PER_DISPATCH: usize = 512;

/// One chat turn handed to the kernel.
#[derive(Clone, Debug, Default)]
pub struct TurnRequest {
    pub prompt: String,
    /// The task's workspace root; the process working directory when absent.
    pub workspace: Option<PathBuf>,
    pub route: Option<String>,
    pub context: TurnContext,
    /// A plan item approved under the old always-allow model. It authorizes
    /// nothing by itself: it is migrated into a re-confirmation question.
    pub legacy_plan: Option<LegacyPlanRef>,
    /// Host plan item this turn was dispatched for, persisted in the task
    /// spec meta so a crash review can be written back to the host task.
    pub plan_item_id: Option<String>,
}

/// The legacy `AllowPlan` record a dispatched plan item carries.
#[derive(Clone, Debug)]
pub struct LegacyPlanRef {
    pub plan_id: String,
    pub workspace: PathBuf,
    /// When the old approval happened; audit only.
    pub approved_at_ms: u64,
}

/// How the user answered a dispatch that ended in an unknown state.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ReviewChoice {
    /// The attempt is provably over; the task may be retried.
    ConfirmedExited,
    /// The attempt is verifiably still running; adopt it.
    StillRunning,
    /// Give up on this attempt.
    Abandon,
}

/// A kernel review verdict that landed, linked back to the host plan item
/// carried in the task spec meta. Queued only after `resolve_review` succeeds.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ReviewResolution {
    pub dispatch: DispatchId,
    pub plan_item_id: Option<String>,
    pub choice: ReviewChoice,
}

/// Something only the window can answer. Each variant carries its own reply
/// channel, so the answering side never has to know which thread is waiting.
pub enum HostRequest {
    Permission {
        request: PermissionRequest,
        scope: PermissionScope,
        reply: SyncSender<PermissionDecision>,
    },
    /// A migrated plan approval waiting for the user's re-confirmation.
    LegacyConfirm {
        grant: LegacyGrantId,
        plan_id: String,
        baseline: ApprovalScope,
        reply: SyncSender<bool>,
    },
    /// A dispatch whose execution state is unknown.
    Review {
        dispatch: DispatchId,
        reason: String,
        reply: SyncSender<ReviewChoice>,
    },
}

impl HostRequest {
    /// A stable label for logs and for the headless harness.
    pub fn label(&self) -> &'static str {
        match self {
            HostRequest::Permission { .. } => "permission",
            HostRequest::LegacyConfirm { .. } => "legacy-confirm",
            HostRequest::Review { .. } => "review",
        }
    }
}

/// One host-facing event, tagged with the turn it belongs to.
pub struct TurnEvent {
    pub token: u64,
    pub event: AgentEvent,
}

struct Turn {
    run: Option<RunId>,
    task: Option<TaskId>,
    dispatch: Option<DispatchId>,
    cancel_requested: bool,
}

struct Shared {
    kernel: OnceLock<Kernel>,
    session: Mutex<Option<SessionHandle>>,
    /// This process's control session id: the component that keeps every
    /// idempotency key unique across restarts.
    seed: OnceLock<String>,
    source: Arc<dyn AnswerSource>,
    runtime: Arc<AgentRuntime>,
    dir: PathBuf,
    turns: Mutex<HashMap<u64, Turn>>,
    dispatch_tokens: Mutex<HashMap<String, u64>>,
    payloads: Mutex<HashMap<(String, u64), AgentEvent>>,
    events: Mutex<Vec<TurnEvent>>,
    host_tx: Sender<HostRequest>,
    host_rx: Mutex<Receiver<HostRequest>>,
    reviewed: Mutex<HashSet<String>>,
    /// Dispatches the user already adopted as still running. Persisted beside
    /// the kernel state so a restart re-asserts adoption without asking again.
    adopted: Mutex<HashSet<String>>,
    review_resolutions: Mutex<Vec<ReviewResolution>>,
    next_token: AtomicU64,
    pending_host_requests: AtomicUsize,
    stop: AtomicBool,
}

impl Shared {
    fn kernel(&self) -> &Kernel {
        self.kernel
            .get()
            .expect("the kernel is installed before any turn runs")
    }

    /// The per-process half of every idempotency key. The kernel binds a key
    /// to the entity's owning session for the life of the data directory, so a
    /// key reused by a later process is refused as "owned by another session".
    fn key_seed(&self) -> &str {
        self.seed.get().map(String::as_str).unwrap_or("unseeded")
    }

    fn with_session<R>(&self, f: impl FnOnce(&SessionHandle) -> R) -> Option<R> {
        let guard = self.session.lock().unwrap();
        guard.as_ref().map(f)
    }

    fn push_event(&self, token: u64, event: AgentEvent) {
        self.events.lock().unwrap().push(TurnEvent { token, event });
    }

    fn token_of(&self, dispatch: &DispatchId) -> Option<u64> {
        self.dispatch_tokens
            .lock()
            .unwrap()
            .get(dispatch.as_str())
            .copied()
    }

    fn update_turn(&self, token: u64, f: impl FnOnce(&mut Turn)) {
        if let Some(turn) = self.turns.lock().unwrap().get_mut(&token) {
            f(turn);
        }
    }

    fn cancel_requested(&self, token: u64) -> bool {
        self.turns
            .lock()
            .unwrap()
            .get(&token)
            .map(|turn| turn.cancel_requested)
            .unwrap_or(false)
    }

    /// The open approval of `dispatch`, if the kernel is holding one. The
    /// worker side asks the kernel; this is how the host finds the record the
    /// ask produced without racing the event pump.
    fn pending_approval(&self, dispatch: &DispatchId) -> Option<ApprovalRecord> {
        self.with_session(|session| {
            self.kernel()
                .list_pending_approvals(session)
                .into_iter()
                .find(|record| &record.dispatch == dispatch)
        })
        .flatten()
    }

    fn store_payload(&self, dispatch: &DispatchId, event: AgentEvent) -> u64 {
        let mut payloads = self.payloads.lock().unwrap();
        let key = dispatch.to_string();
        let next = payloads
            .keys()
            .filter(|(id, _)| id == &key)
            .map(|(_, seq)| *seq)
            .max()
            .map(|seq| seq + 1)
            .unwrap_or(0);
        payloads.insert((key.clone(), next), event);
        // Oldest-first eviction: a turn that outlives the cap degrades to the
        // audit summary rather than growing without bound.
        let mut seqs: Vec<u64> = payloads
            .keys()
            .filter(|(id, _)| id == &key)
            .map(|(_, seq)| *seq)
            .collect();
        seqs.sort_unstable();
        while seqs.len() > MAX_PAYLOADS_PER_DISPATCH {
            let oldest = seqs.remove(0);
            payloads.remove(&(key.clone(), oldest));
        }
        next
    }

    fn take_payload(&self, dispatch: &str, seq: u64) -> Option<AgentEvent> {
        self.payloads
            .lock()
            .unwrap()
            .remove(&(dispatch.to_string(), seq))
    }

    fn drop_payloads(&self, dispatch: &str) {
        self.payloads
            .lock()
            .unwrap()
            .retain(|(id, _), _| id != dispatch);
    }

    fn ask_host(&self, request: HostRequest) {
        self.pending_host_requests.fetch_add(1, Ordering::SeqCst);
        if self.host_tx.send(request).is_err() {
            self.pending_host_requests.fetch_sub(1, Ordering::SeqCst);
            eprintln!("kernel-bridge: the window is gone; the request stays unanswered");
        }
    }

    fn plan_item_of(&self, dispatch: &DispatchId) -> Option<String> {
        let kernel = self.kernel();
        let record = kernel.get_dispatch(dispatch)?;
        let task = kernel.task(&record.task)?;
        task.spec
            .meta
            .pointer("/eb/plan_item_id")
            .and_then(|value| value.as_str())
            .map(str::to_string)
    }

    fn remember_adopted(&self, dispatch: &DispatchId) {
        let mut adopted = self.adopted.lock().unwrap();
        if !adopted.insert(dispatch.to_string()) {
            return;
        }
        let mut ids: Vec<String> = adopted.iter().cloned().collect();
        ids.sort();
        let Ok(bytes) = serde_json::to_vec_pretty(&ids) else {
            return;
        };
        if let Err(error) = crate::state::write_atomic(&adopted_reviews_path(&self.dir), &bytes) {
            eprintln!(
                "kernel-bridge: could not persist adopted review {dispatch}: {error}"
            );
        }
    }
}

/// The host's handle on the kernel. Cheap to clone; every clone talks to the
/// same kernel, control session and event queue.
#[derive(Clone)]
pub struct KernelBridge {
    shared: Arc<Shared>,
}

impl KernelBridge {
    /// Become the owner of the kernel data directory and start the pump.
    ///
    /// A second owner, a corrupt store or an unreadable directory is an error
    /// the caller must show: the host never falls back to running turns
    /// outside the kernel.
    pub fn open(
        source: Arc<dyn AnswerSource>,
        runtime: Arc<AgentRuntime>,
    ) -> Result<KernelBridge, String> {
        Self::open_in(&data_dir(), source, runtime)
    }

    /// The same, on an explicit directory (harnesses and tests).
    pub fn open_in(
        dir: &Path,
        source: Arc<dyn AnswerSource>,
        runtime: Arc<AgentRuntime>,
    ) -> Result<KernelBridge, String> {
        let (host_tx, host_rx) = mpsc::channel();
        let adopted = load_adopted_reviews(dir);
        let shared = Arc::new(Shared {
            kernel: OnceLock::new(),
            session: Mutex::new(None),
            seed: OnceLock::new(),
            source,
            runtime,
            dir: dir.to_path_buf(),
            turns: Mutex::new(HashMap::new()),
            dispatch_tokens: Mutex::new(HashMap::new()),
            payloads: Mutex::new(HashMap::new()),
            events: Mutex::new(Vec::new()),
            host_tx,
            host_rx: Mutex::new(host_rx),
            reviewed: Mutex::new(HashSet::new()),
            adopted: Mutex::new(adopted),
            review_resolutions: Mutex::new(Vec::new()),
            next_token: AtomicU64::new(0),
            pending_host_requests: AtomicUsize::new(0),
            stop: AtomicBool::new(false),
        });

        let config = KernelConfig {
            cancel_grace: Duration::from_secs(5),
            // Queue would park the task `Blocked` with no public way to
            // un-block it, so a refused turn waits in the submit thread and
            // says so in the transcript instead.
            dir_policy: DirPolicy::Reject,
            subscriber_capacity: 256,
            approval_ttl: APPROVAL_TTL,
        };
        let factory: Arc<dyn AgentFactory> = Arc::new(HostFactory {
            shared: Arc::downgrade(&shared),
        });
        let kernel = Kernel::open(dir, vec![factory], config)
            .map_err(|error| format!("kernel unavailable at {}: {error}", dir.display()))?;
        let session = kernel.control_session();
        // Every idempotency key carries this session id, so a later process on
        // the same data directory never replays a key the kernel still binds
        // to this one's entities.
        let _ = shared.seed.set(session.id.to_string());
        let _ = shared.kernel.set(kernel);
        *shared.session.lock().unwrap() = Some(session);

        let capabilities = host_capabilities();
        eprintln!(
            "kernel: owning {} as factory '{FACTORY_ID}' (resume_session={}, workspace_constraint={}, permission_approval={}, cancel_confirm={}, exit_probe={})",
            dir.display(),
            capabilities.resume_session,
            capabilities.workspace_constraint,
            capabilities.permission_approval,
            capabilities.cancel_confirm,
            capabilities.exit_probe,
        );
        for note in &capabilities.notes {
            eprintln!("kernel: capability limit — {note}");
        }
        let pending: Vec<DispatchId> = shared
            .kernel()
            .pending_reviews()
            .into_iter()
            .map(|record| record.id)
            .collect();
        if !pending.is_empty() {
            eprintln!(
                "kernel: {} dispatch(es) from an earlier run need review; nothing was re-dispatched",
                pending.len()
            );
        }

        let pump = shared.clone();
        std::thread::Builder::new()
            .name("eb-kernel-pump".into())
            .spawn(move || run_pump(&pump))
            .map_err(|error| format!("could not start the kernel event pump: {error}"))?;

        // The reconcile that raised these reviews wrote its events before the
        // pump took its first cursor, so the pump can never see them: ask the
        // window here, or the dispatch stays under review with nobody to
        // answer it and its run stays frozen.
        for dispatch in &pending {
            ask_review(
                &shared,
                dispatch,
                "an earlier owner left this dispatch unproven",
            );
        }

        Ok(KernelBridge { shared })
    }

    pub fn data_dir(&self) -> &Path {
        &self.shared.dir
    }

    /// The kernel this process owns, for an in-process client that needs its
    /// own session (the MCP entry opens observer sessions on it). Callers get
    /// a handle, never the host's control session: only this module closes
    /// that one.
    pub fn kernel(&self) -> &Kernel {
        self.shared.kernel()
    }

    /// Start one turn. Returns immediately with the token that tags every
    /// event of that turn; failures surface as a `Failed` event on it.
    pub fn submit(&self, request: TurnRequest) -> u64 {
        let token = self.shared.next_token.fetch_add(1, Ordering::SeqCst) + 1;
        let workdir = request
            .workspace
            .clone()
            .unwrap_or_else(|| std::env::current_dir().unwrap_or_default());
        self.shared.turns.lock().unwrap().insert(
            token,
            Turn {
                run: None,
                task: None,
                dispatch: None,
                cancel_requested: false,
            },
        );
        let shared = self.shared.clone();
        let spawned = std::thread::Builder::new()
            .name(format!("eb-kernel-submit-{token}"))
            .spawn(move || {
                if let Err(message) = submit_turn(&shared, token, &request, &workdir) {
                    eprintln!("kernel-bridge: turn {token} refused: {message}");
                    shared.push_event(token, AgentEvent::Failed { message });
                    shared.turns.lock().unwrap().remove(&token);
                }
            });
        if let Err(error) = spawned {
            self.shared.push_event(
                token,
                AgentEvent::Failed {
                    message: format!("could not start the turn: {error}"),
                },
            );
        }
        token
    }

    /// Ask the kernel to stop a turn. A turn that has not been dispatched yet
    /// is cancelled the moment its dispatch exists.
    pub fn cancel(&self, token: u64) {
        let (run, dispatch) = {
            let mut turns = self.shared.turns.lock().unwrap();
            match turns.get_mut(&token) {
                Some(turn) => {
                    turn.cancel_requested = true;
                    (turn.run.clone(), turn.dispatch.clone())
                }
                None => return,
            }
        };
        let kernel = self.shared.kernel();
        self.shared.with_session(|session| {
            if let Some(dispatch) = &dispatch {
                if let Err(error) = kernel.cancel_dispatch(session, dispatch) {
                    eprintln!("kernel-bridge: cancel of {dispatch} refused: {error}");
                }
            } else if let Some(run) = &run {
                if let Err(error) = kernel.cancel_run(session, run) {
                    eprintln!("kernel-bridge: cancel of {run} refused: {error}");
                }
            }
        });
    }

    /// Every host event produced since the last call, in order.
    pub fn drain_events(&self) -> Vec<TurnEvent> {
        std::mem::take(&mut *self.shared.events.lock().unwrap())
    }

    /// Everything only the window can answer, in arrival order.
    pub fn take_host_requests(&self) -> Vec<HostRequest> {
        let rx = self.shared.host_rx.lock().unwrap();
        let mut out = Vec::new();
        while let Ok(request) = rx.try_recv() {
            self.shared.pending_host_requests.fetch_sub(1, Ordering::SeqCst);
            out.push(request);
        }
        out
    }

    /// Durable kernel log cursor, for quiescence evidence.
    pub fn latest_cursor(&self) -> u64 {
        self.shared.kernel().latest_cursor().0
    }

    /// Host events produced by the pump but not yet drained into the UI.
    pub fn buffered_event_count(&self) -> usize {
        self.shared.events.lock().unwrap().len()
    }

    /// Kernel host requests handed to the window but not yet taken.
    pub fn pending_host_requests(&self) -> usize {
        self.shared.pending_host_requests.load(Ordering::SeqCst)
    }

    /// Kernel review verdicts that landed since the last call, in order.
    pub fn take_review_resolutions(&self) -> Vec<ReviewResolution> {
        std::mem::take(&mut *self.shared.review_resolutions.lock().unwrap())
    }

    /// Close the control session (which cancels every run it owns) and stop
    /// the kernel. Idempotent.
    pub fn shutdown(&self) {
        if self.shared.stop.swap(true, Ordering::SeqCst) {
            return;
        }
        let session = self.shared.session.lock().unwrap().take();
        if let Some(session) = session {
            session.close();
        }
        self.shared.kernel().shutdown();
    }
}

/// Where the kernel keeps its state. Beside `EB_STATE` when a harness points
/// that somewhere else, so a self-test never touches the user's own kernel.
fn data_dir() -> PathBuf {
    if let Some(dir) = std::env::var_os("EVOBUDDY_KERNEL_DIR") {
        return PathBuf::from(dir);
    }
    if let Ok(state) = std::env::var("EB_STATE") {
        return PathBuf::from(state).with_file_name("kernel");
    }
    let home = std::env::var("HOME").unwrap_or_else(|_| ".".into());
    PathBuf::from(home).join(".evobuddy/kernel")
}

fn host_capabilities() -> AgentCapabilities {
    AgentCapabilities {
        // No backend resumes a session the kernel persisted; every turn opens
        // a fresh backend session.
        resume_session: false,
        // Blocks, artifacts and file reports cross as typed events (an
        // envelope plus an in-memory payload), not as flattened text.
        structured_events: true,
        // The workspace is the backend's working directory, not an enforced
        // boundary: no host backend sandboxes writes to it.
        workspace_constraint: false,
        // Every ask is mediated by a kernel approval record.
        permission_approval: true,
        cancel_confirm: true,
        exit_probe: true,
        max_concurrent: None,
        notes: vec![
            "the task directory is the backend's working directory, not a sandbox: a backend can still write outside it".to_string(),
            "no backend resumes a kernel-persisted session; every turn starts a fresh backend session".to_string(),
            "the durable kernel log keeps audit summaries only; full blocks, artifacts and file reports stay in memory for the running turn".to_string(),
        ],
    }
}

// ---------- submit ----------

/// One kernel call under the session lock, which is released as soon as the
/// call returns. Every wait that can be long — a user answer, a directory
/// retry, a cancel — happens with no lock held, so a cancel, a shutdown and
/// another turn's approval never queue behind it.
fn session_call<T>(
    shared: &Shared,
    refused: &str,
    call: impl FnOnce(&SessionHandle) -> Result<T, KernelError>,
) -> Result<T, String> {
    match shared.with_session(call) {
        Some(Ok(value)) => Ok(value),
        Some(Err(error)) => Err(format!("{refused}: {error}")),
        None => Err(format!("{refused}: the kernel control session is closed")),
    }
}

fn submit_turn(
    shared: &Shared,
    token: u64,
    request: &TurnRequest,
    workdir: &Path,
) -> Result<(), String> {
    let kernel = shared.kernel();
    let seed = shared.key_seed();

    // The old always-allow approval becomes a question before anything runs.
    let legacy_grant = match &request.legacy_plan {
        Some(plan) => Some(migrate_legacy_plan(shared, token, plan)?),
        None => None,
    };

    let goal: String = request.prompt.chars().take(200).collect();
    let run = session_call(shared, "the kernel refused to create the run", |session| {
        kernel.create_run(
            session,
            &goal,
            IdempotencyKey::new(format!("eb-run-{seed}-{token}")),
        )
    })?;
    shared.update_turn(token, |turn| turn.run = Some(run.clone()));

    let spec = TaskSpec {
        prompt: request.prompt.clone(),
        workdir: workdir.to_path_buf(),
        agent_factory: FACTORY_ID.to_string(),
        read_only: false,
        requires_approval: true,
        legacy_grant,
        meta: json!({
            "eb": {
                "token": token,
                "route": request.route,
                "allowed_tools": request.context.allowed_tools,
                "plan_item_id": request.plan_item_id,
                "session_id": request.context.session_id,
                "replay_transcript": request.context.replay_transcript,
            }
        }),
    };
    let task = session_call(shared, "the kernel refused the task", |session| {
        kernel.add_task(
            session,
            &run,
            spec,
            IdempotencyKey::new(format!("eb-task-{seed}-{token}")),
        )
    })?;
    shared.update_turn(token, |turn| turn.task = Some(task.clone()));

    let key = IdempotencyKey::new(format!("eb-dispatch-{seed}-{token}"));
    let deadline = Instant::now() + DISPATCH_RETRY_BUDGET;
    let mut announced = false;
    let dispatch = loop {
        let outcome = shared
            .with_session(|session| kernel.dispatch_batch(session, &[(task.clone(), key.clone())]))
            .ok_or_else(|| "the kernel control session is closed".to_string())?
            .into_iter()
            .next();
        match outcome {
            Some(Ok(dispatch)) => break dispatch,
            Some(Err(KernelError::DirConflict { holders })) => {
                if !announced {
                    announced = true;
                    shared.push_event(
                        token,
                        AgentEvent::Status {
                            text: format!(
                                "{} is in use by another turn ({}); waiting for it to finish",
                                workdir.display(),
                                holders.join(", ")
                            ),
                        },
                    );
                }
                if shared.cancel_requested(token) {
                    return Err("Cancelled".into());
                }
                if shared.stop.load(Ordering::SeqCst) {
                    return Err("the kernel is shutting down".into());
                }
                if Instant::now() >= deadline {
                    return Err(format!(
                        "{} is still held by another turn",
                        workdir.display()
                    ));
                }
                std::thread::sleep(Duration::from_millis(50));
            }
            Some(Err(error)) => return Err(format!("the kernel refused this turn: {error}")),
            None => return Err("the kernel returned no dispatch result".into()),
        }
    };
    shared.update_turn(token, |turn| turn.dispatch = Some(dispatch.clone()));
    if shared.cancel_requested(token) {
        let _ = shared.with_session(|session| kernel.cancel_dispatch(session, &dispatch));
    }
    Ok(())
}

/// Migrate one legacy `AllowPlan` approval and wait for the user's answer.
///
/// The migrated record authorizes nothing: the turn is only dispatchable after
/// `confirm_legacy_grant_scope` records what the user re-confirmed, and that
/// confirmation is spent by exactly one dispatch.
fn migrate_legacy_plan(
    shared: &Shared,
    token: u64,
    plan: &LegacyPlanRef,
) -> Result<LegacyGrantId, String> {
    let kernel = shared.kernel();
    // Deliberately stable across restarts: the key names the plan item, so a
    // later process replays the same migrated grant instead of migrating the
    // same approval a second time.
    let key = IdempotencyKey::new(format!("eb-legacy-{}", plan.plan_id));
    let legacy = LegacyPlanGrant {
        plan_id: plan.plan_id.clone(),
        workspace: plan.workspace.clone(),
        approved_at_ms: plan.approved_at_ms,
        // The old path recorded no scope at all: it allowed every tool.
        explicit_scope: None,
    };
    let grant = session_call(shared, "could not migrate the plan approval", |session| {
        kernel.migrate_legacy_plan_grant(session, legacy, key)
    })?;
    let record = kernel
        .legacy_grant(&grant)
        .ok_or_else(|| format!("the migrated plan approval {grant} disappeared"))?;
    eprintln!(
        "kernel-bridge: plan item {} migrated to {} as {:?} — it authorizes nothing until re-confirmed",
        plan.plan_id, grant, record.status
    );
    match record.status {
        LegacyGrantStatus::Confirmed => Ok(grant),
        LegacyGrantStatus::Consumed => Err(format!(
            "the authorization for plan item {} was already spent by an earlier attempt",
            plan.plan_id
        )),
        LegacyGrantStatus::Rejected => Err(format!(
            "the authorization for plan item {} was refused",
            plan.plan_id
        )),
        LegacyGrantStatus::ScopeUnconfirmed => {
            let (reply, answer) = mpsc::sync_channel(1);
            shared.ask_host(HostRequest::LegacyConfirm {
                grant: grant.clone(),
                plan_id: plan.plan_id.clone(),
                baseline: record.baseline_scope.clone(),
                reply,
            });
            // The dialog may stay open for minutes: wait without the session
            // lock, and give up the moment the turn is cancelled or the host
            // shuts down.
            let confirmed = wait_for_legacy_answer(shared, token, &plan.plan_id, &answer)?;
            if !confirmed {
                let _ = session_call(shared, "could not revoke the migrated approval", |session| {
                    kernel.revoke_legacy_grant(session, &grant, "re-confirmation declined")
                });
                return Err(format!(
                    "plan item {} needs its authorization re-confirmed before it can run",
                    plan.plan_id
                ));
            }
            session_call(shared, "could not record the re-confirmed scope", |session| {
                kernel.confirm_legacy_grant_scope(
                    session,
                    &grant,
                    record.grant_version,
                    record.baseline_scope.clone(),
                )
            })?;
            eprintln!(
                "kernel-bridge: plan item {} re-confirmed as {} {:?} — spent by this turn only",
                plan.plan_id, record.baseline_scope.tool_class, record.baseline_scope.path_prefix
            );
            Ok(grant)
        }
    }
}

/// Wait for the window's answer to a migrated plan approval, with no session
/// lock held. A cancelled turn or a shutting-down host stops the wait at once
/// instead of leaving it parked until the TTL.
fn wait_for_legacy_answer(
    shared: &Shared,
    token: u64,
    plan_id: &str,
    answer: &Receiver<bool>,
) -> Result<bool, String> {
    let deadline = Instant::now() + LEGACY_CONFIRM_TTL;
    loop {
        match answer.try_recv() {
            Ok(confirmed) => return Ok(confirmed),
            Err(mpsc::TryRecvError::Disconnected) => return Ok(false),
            Err(mpsc::TryRecvError::Empty) => {}
        }
        if shared.cancel_requested(token) {
            return Err("Cancelled".into());
        }
        if shared.stop.load(Ordering::SeqCst) {
            return Err("the kernel is shutting down".into());
        }
        if Instant::now() >= deadline {
            eprintln!(
                "kernel-bridge: plan item {plan_id} was never re-confirmed; refusing the turn"
            );
            return Ok(false);
        }
        std::thread::sleep(Duration::from_millis(20));
    }
}

// ---------- worker side ----------

struct HostFactory {
    /// Weak on purpose: the kernel keeps its factories for its whole life, so
    /// a strong handle here would make `Shared → Kernel → factory → Shared` a
    /// cycle and keep the data directory's owner lock after shutdown.
    shared: std::sync::Weak<Shared>,
}

impl AgentFactory for HostFactory {
    fn id(&self) -> &str {
        FACTORY_ID
    }

    fn capabilities(&self) -> AgentCapabilities {
        host_capabilities()
    }

    fn spawn(
        &self,
        spec: WorkerSpec,
        sink: WorkerEventSink,
    ) -> Result<Box<dyn WorkerHandle>, String> {
        let shared = self
            .shared
            .upgrade()
            .ok_or_else(|| "the host bridge is gone".to_string())?;
        let token = spec
            .meta
            .pointer("/eb/token")
            .and_then(|value| value.as_u64())
            .ok_or_else(|| "the worker spec carries no turn token".to_string())?;
        let route = spec
            .meta
            .pointer("/eb/route")
            .and_then(|value| value.as_str())
            .map(str::to_string);
        let allowed_tools = spec
            .meta
            .pointer("/eb/allowed_tools")
            .and_then(|value| value.as_array())
            .map(|names| {
                names
                    .iter()
                    .filter_map(|name| name.as_str().map(str::to_string))
                    .collect::<Vec<_>>()
            });
        let session_id = spec
            .meta
            .pointer("/eb/session_id")
            .and_then(|value| value.as_str())
            .map(str::to_string);
        let replay_transcript = spec
            .meta
            .pointer("/eb/replay_transcript")
            .and_then(|value| value.as_str())
            .map(str::to_string);

        // Registered before the first event so the pump can attribute every
        // event of this dispatch to its turn.
        shared
            .dispatch_tokens
            .lock()
            .unwrap()
            .insert(spec.dispatch_id.to_string(), token);

        let (host_sink, host_stream) = AgentSink::channel();
        let prompter: Arc<dyn PermissionPrompter> = Arc::new(KernelPrompter {
            shared: shared.clone(),
            sink: sink.clone(),
            dispatch: spec.dispatch_id.clone(),
        });
        let handle = shared.runtime.start(
            shared.source.clone(),
            spec.prompt.clone(),
            host_sink,
            prompter,
            Some(spec.workdir.clone()),
            route,
            TurnContext {
                allowed_tools,
                session_id,
                replay_transcript,
            },
        )?;

        let cancelled = Arc::new(AtomicBool::new(false));
        let finished = Arc::new(AtomicBool::new(false));
        let worker = HostWorkerHandle {
            cancelled: cancelled.clone(),
            finished: finished.clone(),
            source: Mutex::new(Some(handle)),
        };
        let dispatch = spec.dispatch_id.clone();
        std::thread::Builder::new()
            .name(format!("eb-kernel-forward-{dispatch}"))
            .spawn(move || {
                forward_events(&shared, &dispatch, sink, host_stream, &cancelled, &finished);
            })
            .map_err(|error| format!("could not start the event forwarder: {error}"))?;
        Ok(Box::new(worker))
    }
}

struct HostWorkerHandle {
    cancelled: Arc<AtomicBool>,
    finished: Arc<AtomicBool>,
    source: Mutex<Option<Box<dyn AnswerHandle>>>,
}

impl WorkerHandle for HostWorkerHandle {
    fn cancel(&self) {
        self.cancelled.store(true, Ordering::SeqCst);
        if let Some(handle) = self.source.lock().unwrap().as_ref() {
            handle.cancel();
        }
    }

    fn poll_exit(&self) -> WorkerLiveness {
        if self.finished.load(Ordering::SeqCst) {
            WorkerLiveness::Exited { code: None }
        } else {
            WorkerLiveness::Running
        }
    }
}

/// The worker-side half of the permission bridge: every ask becomes a kernel
/// approval, so nothing is authorized without a record a client answered.
///
/// Deliberately does not consult the composer permission mode or expert
/// allowlist. Those apply to the custom route and to ACP agents that opt in
/// through capability negotiation (`evobuddy.permissionMode`); reading them
/// here would silently change agents without the capability and bypass the
/// mediated-approval contract (see docs/acp-agent.md, #94).
struct KernelPrompter {
    shared: Arc<Shared>,
    sink: WorkerEventSink,
    dispatch: DispatchId,
}

impl PermissionPrompter for KernelPrompter {
    fn ask(&self, request: PermissionRequest) -> PermissionDecision {
        self.ask_scoped(request, PermissionScope::default())
    }

    fn ask_scoped(
        &self,
        request: PermissionRequest,
        scope: PermissionScope,
    ) -> PermissionDecision {
        mediate_permission(&self.shared, &self.sink, &self.dispatch, request, scope, None)
    }
}

fn forward_events(
    shared: &Shared,
    dispatch: &DispatchId,
    sink: WorkerEventSink,
    stream: eb_api::AgentStream,
    cancelled: &AtomicBool,
    finished: &AtomicBool,
) {
    let mut settled = false;
    loop {
        if cancelled.load(Ordering::SeqCst) {
            // A cancelled attempt converges through `Exited` only: a late
            // `Result` would escalate it to review instead of cancelling it.
            let _ = sink.emit(WorkerEvent::CancelAcknowledged);
            let _ = sink.emit(WorkerEvent::Exited { code: None });
            break;
        }
        match stream.recv_timeout(Duration::from_millis(50)) {
            Ok(AgentEvent::PermissionRequested {
                request,
                responder,
                scope,
            }) => {
                let decision = mediate_permission(
                    shared,
                    &sink,
                    dispatch,
                    request,
                    scope,
                    Some(responder),
                );
                // The card the window rendered answers through its own
                // responder; the source is waiting on the original one.
                // `mediate_permission` already delivered through it.
                let _ = decision;
            }
            Ok(event) => {
                // Replay is transcript-only and must never enter the kernel's
                // durable audit log. A live turn drops it rather than
                // forwarding it; explicit history loading bypasses the bridge.
                if matches!(event, AgentEvent::Replay { .. }) {
                    continue;
                }
                let terminal = matches!(
                    event,
                    AgentEvent::Finished | AgentEvent::Failed { .. }
                );
                let outcome = match &event {
                    AgentEvent::Finished => Some(DispatchOutcome::Succeeded {
                        output: String::new(),
                    }),
                    AgentEvent::Failed { message } => Some(DispatchOutcome::Failed {
                        reason: message.clone(),
                    }),
                    _ => None,
                };
                emit_agent_event(shared, dispatch, &sink, event);
                if let Some(outcome) = outcome {
                    if !cancelled.load(Ordering::SeqCst) {
                        let _ = sink.emit(WorkerEvent::Result { outcome });
                        let _ = sink.emit(WorkerEvent::Exited { code: Some(0) });
                        settled = true;
                    }
                    break;
                }
                let _ = terminal;
            }
            Err(AgentStreamError::Timeout | AgentStreamError::Empty) => continue,
            Err(AgentStreamError::Closed) => {
                // The source is gone without a terminal event. Report the
                // truth the host used to report: nothing is running any more.
                if !cancelled.load(Ordering::SeqCst) {
                    let _ = sink.emit(WorkerEvent::Result {
                        outcome: DispatchOutcome::Failed {
                            reason: "agent stream closed".into(),
                        },
                    });
                    let _ = sink.emit(WorkerEvent::Exited { code: Some(1) });
                    settled = true;
                }
                break;
            }
        }
    }
    finished.store(true, Ordering::SeqCst);
    let _ = settled;
    // Dropping the sink closes the kernel's worker channel, which is what
    // lets the driver finish.
    drop(sink);
}

fn emit_agent_event(
    shared: &Shared,
    dispatch: &DispatchId,
    sink: &WorkerEventSink,
    event: AgentEvent,
) {
    let detail = match &event {
        AgentEvent::Started { name } => envelope("started", json!({ "n": name })),
        AgentEvent::Status { text } => envelope("status", json!({ "t": text })),
        AgentEvent::Delta { text } => envelope("delta", json!({ "t": text })),
        AgentEvent::Thought { text } => envelope("thought", json!({ "t": text })),
        AgentEvent::Usage { used, total } => envelope("usage", json!({ "u": used, "n": total })),
        AgentEvent::Session { id } => envelope("session", json!({ "id": id })),
        AgentEvent::Block { .. }
        | AgentEvent::Artifact { .. }
        | AgentEvent::FileReport { .. }
        | AgentEvent::PermissionRequested { .. } => {
            let kind = match &event {
                AgentEvent::Block { .. } => "block",
                AgentEvent::Artifact { .. } => "artifact",
                AgentEvent::FileReport { .. } => "filereport",
                _ => "perm",
            };
            let summary = summarize(&event);
            let seq = shared.store_payload(dispatch, event);
            envelope(kind, json!({ "i": seq, "s": summary }))
        }
        // Terminal events never reach here: the forwarder turns them into a
        // `Result` instead. Replay is dropped by the forwarder and must never
        // be audited even if it reaches this function directly.
        AgentEvent::Finished | AgentEvent::Failed { .. } | AgentEvent::Replay { .. } => return,
    };
    let _ = sink.emit(WorkerEvent::Status(detail));
}

fn envelope(kind: &str, mut body: serde_json::Value) -> String {
    if let Some(map) = body.as_object_mut() {
        map.insert("eb".into(), json!(1));
        map.insert("k".into(), json!(kind));
    }
    body.to_string()
}

fn summarize(event: &AgentEvent) -> String {
    let text = match event {
        AgentEvent::Block { block } => format!("block: {}", block_kind(block)),
        AgentEvent::Artifact { artifact } => format!("artifact: {}", artifact.name),
        AgentEvent::FileReport { touches } => format!("file report: {} path(s)", touches.len()),
        AgentEvent::PermissionRequested { request, .. } => {
            format!("permission: {}", request.title)
        }
        other => format!("{other:?}"),
    };
    text.chars().take(SUMMARY_CAP).collect()
}

fn block_kind(block: &eb_api::model::Block) -> &'static str {
    use eb_api::model::Block;
    match block {
        Block::Text(_) => "text",
        Block::Thought { .. } => "thought",
        Block::Tool { .. } => "tool",
        Block::Exec { .. } => "exec",
        Block::Diff { .. } => "diff",
        Block::Group { .. } => "group",
        Block::Plan { .. } => "plan",
        Block::Table { .. } => "table",
    }
}

/// Ask the kernel for authorization and answer the source with what the user
/// decided — never with more than the kernel granted.
///
/// `inline` is `Some` when the source raised the ask as a transcript card; the
/// card the window renders is a proxy whose answer comes back here.
fn mediate_permission(
    shared: &Shared,
    sink: &WorkerEventSink,
    dispatch: &DispatchId,
    request: PermissionRequest,
    scope: PermissionScope,
    inline: Option<PermissionResponder>,
) -> PermissionDecision {
    let kernel_scope = ApprovalScope {
        // An ask that names no class stays unnamed: no grant can cover it,
        // so it is always answered by a person.
        tool_class: scope
            .tool_class
            .clone()
            .unwrap_or_else(|| "unknown".to_string()),
        path_prefix: scope.path.as_deref().map(normalize_dir),
        description: request.title.clone(),
    };
    let (reply_tx, reply_rx) = mpsc::channel();
    {
        let sink = sink.clone();
        let kernel_scope = kernel_scope.clone();
        let _ = std::thread::Builder::new()
            .name("eb-kernel-ask".into())
            .spawn(move || {
                let _ = reply_tx.send(sink.ask_approval(kernel_scope, APPROVAL_TTL));
            });
    }

    // Wait for the record the ask produced. A scope the kernel already granted
    // for this attempt answers immediately and no window is involved.
    let record = loop {
        if let Ok(reply) = reply_rx.try_recv() {
            return decision_without_prompt(&request, reply);
        }
        if let Some(record) = shared.pending_approval(dispatch) {
            break record;
        }
        std::thread::sleep(Duration::from_millis(2));
    };

    let (user_tx, user_rx) = mpsc::channel();
    match inline {
        Some(_) => {
            let proxied = AgentEvent::PermissionRequested {
                request: request.clone(),
                responder: PermissionResponder::new(user_tx),
                scope: scope.clone(),
            };
            let summary = summarize(&proxied);
            let seq = shared.store_payload(dispatch, proxied);
            let _ = sink.emit(WorkerEvent::Status(envelope(
                "perm",
                json!({ "i": seq, "s": summary }),
            )));
        }
        None => {
            let (reply, answer) = mpsc::sync_channel(1);
            shared.ask_host(HostRequest::Permission {
                request: request.clone(),
                scope: scope.clone(),
                reply,
            });
            // The popover path answers on its own channel; bridge it into the
            // same wait below.
            std::thread::spawn(move || {
                if let Ok(decision) = answer.recv() {
                    let _ = user_tx.send(decision);
                }
            });
        }
    }

    let user = loop {
        match user_rx.recv_timeout(Duration::from_millis(50)) {
            Ok(decision) => break decision,
            Err(mpsc::RecvTimeoutError::Timeout) => {
                // A cancel or an expiry resolves the record without the user.
                if let Ok(reply) = reply_rx.try_recv() {
                    let decision = decision_without_prompt(&request, reply);
                    if let Some(responder) = &inline {
                        responder.respond(decision.clone());
                    }
                    return decision;
                }
            }
            Err(mpsc::RecvTimeoutError::Disconnected) => break PermissionDecision::Cancelled,
        }
    };

    let allow = decision_allows(&request, &user);
    let version = shared
        .kernel()
        .approval(&record.id)
        .map(|current| current.grant_version)
        .unwrap_or(record.grant_version);
    let answered = shared.with_session(|session| {
        shared
            .kernel()
            .respond_approval(session, &record.id, version, allow)
    });
    if let Some(Err(error)) = answered {
        eprintln!(
            "kernel-bridge: approval {} could not be answered: {error}",
            record.id
        );
    }
    let reply = reply_rx.recv_timeout(Duration::from_secs(5)).ok();
    let decision = match reply {
        Some(Ok(ApprovalReply::Granted)) => user.clone(),
        Some(Ok(ApprovalReply::Denied)) => {
            if allow {
                PermissionDecision::Cancelled
            } else {
                user.clone()
            }
        }
        _ => PermissionDecision::Cancelled,
    };
    // "Allow once" must not leave a grant behind that silently authorizes the
    // next ask of the same scope.
    if allow && decision_is_once(&request, &user) {
        let id: ApprovalId = record.id.clone();
        shared.with_session(|session| {
            let _ = shared
                .kernel()
                .revoke_approval(session, &id, "allow_once consumed");
        });
    }
    if let Some(responder) = &inline {
        responder.respond(decision.clone());
    }
    decision
}

/// What the source is told when the kernel answered without a person.
fn decision_without_prompt(
    request: &PermissionRequest,
    reply: Result<ApprovalReply, eb_kernel::WorkerEventClosed>,
) -> PermissionDecision {
    match reply {
        // A scope this attempt already holds: allow, without widening the
        // source's own turn-scoped consent.
        Ok(ApprovalReply::Granted) => request
            .options
            .iter()
            .find(|option| option.kind == "allow_once")
            .or_else(|| {
                request
                    .options
                    .iter()
                    .find(|option| option_allows(option))
            })
            .map(|option| PermissionDecision::Selected(option.id.clone()))
            .unwrap_or(PermissionDecision::Cancelled),
        Ok(ApprovalReply::Denied) | Ok(ApprovalReply::Cancelled) | Err(_) => {
            PermissionDecision::Cancelled
        }
    }
}

fn option_allows(option: &PermissionOption) -> bool {
    !option.kind.starts_with("reject") && !option.id.starts_with("reject")
}

fn decision_allows(request: &PermissionRequest, decision: &PermissionDecision) -> bool {
    match decision {
        PermissionDecision::Selected(id) => request
            .options
            .iter()
            .find(|option| &option.id == id)
            .map(option_allows)
            .unwrap_or(false),
        PermissionDecision::Cancelled => false,
    }
}

fn decision_is_once(request: &PermissionRequest, decision: &PermissionDecision) -> bool {
    match decision {
        PermissionDecision::Selected(id) => request
            .options
            .iter()
            .find(|option| &option.id == id)
            .map(|option| option.kind.ends_with("_once"))
            .unwrap_or(false),
        PermissionDecision::Cancelled => false,
    }
}

// ---------- pump ----------

fn run_pump(shared: &Arc<Shared>) {
    let kernel = shared.kernel();
    let mut cursor: EventCursor = kernel.latest_cursor();
    while !shared.stop.load(Ordering::SeqCst) {
        for event in kernel.events_since(cursor) {
            cursor = event.next_cursor();
            handle_kernel_event(shared, &event);
        }
        std::thread::sleep(POLL_INTERVAL);
    }
}

fn handle_kernel_event(shared: &Arc<Shared>, persisted: &PersistedEvent) {
    let debug = std::env::var_os("EB_DEBUG").is_some();
    match &persisted.event {
        KernelEvent::WorkerEvent { dispatch, detail } => {
            let Some(token) = shared.token_of(dispatch) else {
                return;
            };
            if let Some(event) = decode_envelope(shared, dispatch, detail) {
                shared.push_event(token, event);
            }
        }
        KernelEvent::DispatchSettled { dispatch, outcome } => {
            let Some(token) = shared.token_of(dispatch) else {
                return;
            };
            let event = match outcome {
                DispatchOutcome::Succeeded { .. } => AgentEvent::Finished,
                DispatchOutcome::Failed { reason } => AgentEvent::Failed {
                    message: reason.clone(),
                },
            };
            close_turn(shared, dispatch, token, event);
        }
        KernelEvent::DispatchTransition { dispatch, to, .. } => match to {
            DispatchStatus::Cancelled => {
                if let Some(token) = shared.token_of(dispatch) {
                    close_turn(
                        shared,
                        dispatch,
                        token,
                        AgentEvent::Failed {
                            message: "Cancelled".into(),
                        },
                    );
                }
            }
            DispatchStatus::NeedsReview => {
                if let Some(token) = shared.token_of(dispatch) {
                    let reason = "the kernel could not prove what happened to this turn; it needs review"
                        .to_string();
                    shared.push_event(token, AgentEvent::Status { text: reason.clone() });
                    close_turn(
                        shared,
                        dispatch,
                        token,
                        AgentEvent::Failed {
                            message: format!("{reason} (dispatch {dispatch})"),
                        },
                    );
                }
                ask_review(shared, dispatch, "unknown execution state");
            }
            _ => {}
        },
        KernelEvent::WorkerExitUnconfirmed { dispatch, worker } => {
            eprintln!(
                "kernel-bridge: dispatch {dispatch} settled but worker {worker} could not be proven exited"
            );
        }
        KernelEvent::ApprovalRequested {
            approval,
            dispatch,
            scope_summary,
        } => eprintln!("kernel-bridge: approval {approval} pending for {dispatch} ({scope_summary})"),
        KernelEvent::ApprovalResolved { approval, decision } => {
            eprintln!("kernel-bridge: approval {approval} resolved ({decision})")
        }
        KernelEvent::ApprovalInvalidated { approval, reason } => {
            eprintln!("kernel-bridge: approval {approval} invalidated ({reason})")
        }
        KernelEvent::LegacyGrantMigrated {
            grant,
            plan_id,
            scope_summary,
        } => eprintln!(
            "kernel-bridge: legacy plan {plan_id} migrated to {grant} ({scope_summary}); it authorizes nothing yet"
        ),
        KernelEvent::LegacyGrantConfirmed {
            grant,
            scope_summary,
        } => eprintln!("kernel-bridge: legacy grant {grant} re-confirmed ({scope_summary})"),
        KernelEvent::LegacyGrantRejected { grant, reason } => {
            eprintln!("kernel-bridge: legacy grant {grant} rejected ({reason})")
        }
        KernelEvent::LegacyGrantConsumed { grant, dispatch } => {
            eprintln!("kernel-bridge: legacy grant {grant} spent by dispatch {dispatch}")
        }
        KernelEvent::CancelRequested { target } => {
            eprintln!("kernel-bridge: cancel requested for {target}")
        }
        KernelEvent::ReviewRequired { dispatch } => ask_review(shared, dispatch, "review required"),
        KernelEvent::AdmissionConflict { task, holders } => {
            eprintln!("kernel-bridge: task {task} conflicts with {holders:?}")
        }
        KernelEvent::SessionClosed { session, kind } => {
            eprintln!("kernel-bridge: {kind} session {session} closed")
        }
        KernelEvent::OwnerReconciled {
            reviews,
            frozen_runs,
        } => eprintln!(
            "kernel-bridge: reconciled an earlier owner — {reviews} dispatch(es) to review, {frozen_runs} frozen run(s)"
        ),
        KernelEvent::StoreError { message } => eprintln!("kernel-bridge: store error — {message}"),
        other => {
            if debug {
                eprintln!("kernel-bridge: {other:?}");
            }
        }
    }
}

fn close_turn(shared: &Shared, dispatch: &DispatchId, token: u64, event: AgentEvent) {
    if shared.turns.lock().unwrap().remove(&token).is_none() {
        // Already closed (a cancel that also settled, or a superseded turn).
        return;
    }
    shared.drop_payloads(dispatch.as_str());
    shared.dispatch_tokens.lock().unwrap().remove(dispatch.as_str());
    shared.push_event(token, event);
}

fn adopted_reviews_path(dir: &Path) -> PathBuf {
    dir.join("review-adopted.json")
}

fn load_adopted_reviews(dir: &Path) -> HashSet<String> {
    match std::fs::read_to_string(adopted_reviews_path(dir)) {
        Ok(text) => match serde_json::from_str::<Vec<String>>(&text) {
            Ok(ids) => ids.into_iter().collect(),
            Err(error) => {
                eprintln!("kernel-bridge: adopted-review file is unreadable: {error}");
                HashSet::new()
            }
        },
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => HashSet::new(),
        Err(error) => {
            eprintln!("kernel-bridge: could not read adopted reviews: {error}");
            HashSet::new()
        }
    }
}

fn ask_review(shared: &Arc<Shared>, dispatch: &DispatchId, reason: &str) {
    if !shared
        .reviewed
        .lock()
        .unwrap()
        .insert(dispatch.to_string())
    {
        return;
    }
    let adopted = shared
        .adopted
        .lock()
        .unwrap()
        .contains(dispatch.as_str());
    if adopted {
        // The user already adopted this still-running attempt before a
        // restart. Re-assert the verdict without asking again, so the host
        // writeback can still heal a crash between verdict and host save.
        eprintln!(
            "kernel-bridge: review of {dispatch} was adopted earlier; keeping the adoption"
        );
        let shared = shared.clone();
        let dispatch = dispatch.clone();
        std::thread::spawn(move || {
            resolve_review_choice(&shared, &dispatch, ReviewChoice::StillRunning);
        });
        return;
    }
    let (reply, answer) = mpsc::sync_channel(1);
    shared.ask_host(HostRequest::Review {
        dispatch: dispatch.clone(),
        reason: reason.to_string(),
        reply,
    });
    // A window that never answers leaves the dispatch under review, which is
    // exactly where an unknown execution belongs.
    let shared = shared.clone();
    let dispatch = dispatch.clone();
    std::thread::spawn(move || {
        let Ok(choice) = answer.recv() else {
            return;
        };
        resolve_review_choice(&shared, &dispatch, choice);
    });
}

fn resolve_review_choice(shared: &Shared, dispatch: &DispatchId, choice: ReviewChoice) {
    let verdict = match choice {
        ReviewChoice::ConfirmedExited => ReviewVerdict::ConfirmedExited,
        ReviewChoice::StillRunning => ReviewVerdict::StillRunning,
        ReviewChoice::Abandon => ReviewVerdict::Abandon {
            reason: "the user abandoned the attempt".into(),
        },
    };
    let kernel = shared.kernel();
    // The verdict lands on an observer session, not on the host's control
    // one: a review raised by the reconcile belongs to a run whose owner
    // died with the previous process, and only an observer may address a
    // run it does not own (P0.1). Closing it cancels nothing.
    let session = kernel.observer_session();
    if let Err(error) = kernel.resolve_review(&session, dispatch, verdict) {
        eprintln!("kernel-bridge: review of {dispatch} refused: {error}");
    } else {
        if choice == ReviewChoice::StillRunning {
            shared.remember_adopted(dispatch);
        }
        let plan_item_id = shared.plan_item_of(dispatch);
        shared
            .review_resolutions
            .lock()
            .unwrap()
            .push(ReviewResolution {
                dispatch: dispatch.clone(),
                plan_item_id,
                choice,
            });
    }
    session.close();
}

fn decode_envelope(shared: &Shared, dispatch: &DispatchId, detail: &str) -> Option<AgentEvent> {
    let Ok(value) = serde_json::from_str::<serde_json::Value>(detail) else {
        // Not ours: a kernel-generated worker note ("cancel acknowledged").
        return Some(AgentEvent::Status {
            text: detail.to_string(),
        });
    };
    let kind = value.get("k").and_then(|kind| kind.as_str())?;
    let text = || {
        value
            .get("t")
            .and_then(|text| text.as_str())
            .unwrap_or_default()
            .to_string()
    };
    Some(match kind {
        "started" => AgentEvent::Started {
            name: value
                .get("n")
                .and_then(|name| name.as_str())
                .unwrap_or_default()
                .to_string(),
        },
        "status" => AgentEvent::Status { text: text() },
        "delta" => AgentEvent::Delta { text: text() },
        "thought" => AgentEvent::Thought { text: text() },
        "session" => AgentEvent::Session {
            id: value
                .get("id")
                .and_then(|id| id.as_str())
                .unwrap_or_default()
                .to_string(),
        },
        "usage" => AgentEvent::Usage {
            used: value.get("u").and_then(|used| used.as_u64()).unwrap_or(0) as u32,
            total: value.get("n").and_then(|total| total.as_u64()).unwrap_or(0) as u32,
        },
        "block" | "artifact" | "filereport" | "perm" => {
            let seq = value.get("i").and_then(|seq| seq.as_u64()).unwrap_or(0);
            match shared.take_payload(dispatch.as_str(), seq) {
                Some(event) => event,
                // The payload is gone (the turn outlived the cap): say what the
                // log recorded instead of dropping the event silently.
                None => AgentEvent::Status {
                    text: value
                        .get("s")
                        .and_then(|summary| summary.as_str())
                        .unwrap_or("event payload expired")
                        .to_string(),
                },
            }
        }
        _ => AgentEvent::Status {
            text: detail.to_string(),
        },
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicUsize;

    /// Wraps a backend and holds the turn whose prompt is `prompt` after
    /// forwarding its first streamed chunk until the turn is cancelled. The
    /// cancel then lands mid-stream by construction, instead of racing a
    /// machine slow enough to deliver the whole stream to the test at once.
    struct HoldFirstChunk {
        inner: Arc<dyn AnswerSource>,
        prompt: &'static str,
    }

    struct HoldHandle {
        inner: Box<dyn AnswerHandle>,
        release: Arc<AtomicBool>,
    }

    impl AnswerHandle for HoldHandle {
        fn cancel(&self) {
            self.release.store(true, Ordering::SeqCst);
            self.inner.cancel();
        }
    }

    impl AnswerSource for HoldFirstChunk {
        fn start(&self, prompt: &str, sink: AgentSink) -> Box<dyn AnswerHandle> {
            self.inner.start(prompt, sink)
        }

        fn start_in_context(
            &self,
            prompt: &str,
            sink: AgentSink,
            permissions: Arc<dyn PermissionPrompter>,
            workspace: Option<PathBuf>,
            route: Option<&str>,
            context: TurnContext,
        ) -> Box<dyn AnswerHandle> {
            if prompt != self.prompt {
                return self.inner.start_in_context(
                    prompt, sink, permissions, workspace, route, context,
                );
            }
            let (inner_sink, inner_stream) = AgentSink::channel();
            let inner = self.inner.start_in_context(
                prompt,
                inner_sink,
                permissions,
                workspace,
                route,
                context,
            );
            let release = Arc::new(AtomicBool::new(false));
            let gate = release.clone();
            std::thread::spawn(move || {
                let mut held = false;
                loop {
                    match inner_stream.recv_timeout(Duration::from_millis(10)) {
                        Ok(event) => {
                            let chunk = matches!(event, AgentEvent::Delta { .. });
                            if sink.send(event).is_err() {
                                break;
                            }
                            if chunk && !held {
                                held = true;
                                while !gate.load(Ordering::SeqCst) {
                                    std::thread::sleep(Duration::from_millis(2));
                                }
                            }
                        }
                        Err(AgentStreamError::Timeout | AgentStreamError::Empty) => continue,
                        Err(AgentStreamError::Closed) => break,
                    }
                }
            });
            Box::new(HoldHandle { inner, release })
        }
    }

    /// A source that plays a scripted turn against whatever prompter the
    /// bridge handed it — the same path a real backend takes.
    struct Scripted {
        script: Arc<dyn Fn(&AgentSink, Arc<dyn PermissionPrompter>) + Send + Sync>,
        started: Arc<AtomicUsize>,
    }

    impl Scripted {
        fn new(
            script: impl Fn(&AgentSink, Arc<dyn PermissionPrompter>) + Send + Sync + 'static,
        ) -> Arc<Self> {
            Arc::new(Self {
                script: Arc::new(script),
                started: Arc::new(AtomicUsize::new(0)),
            })
        }
    }

    /// Deliberately ignores `cancel`: the bridge must converge a turn whose
    /// backend keeps talking, which is the case that used to escalate.
    struct DeafHandle;

    impl AnswerHandle for DeafHandle {
        fn cancel(&self) {}
    }

    /// Echoes the worker's session context and emits replay + live traffic, so a
    /// test can prove replay never enters host events or the kernel audit log.
    struct SessionEcho;


    impl AnswerSource for SessionEcho {
        fn start(&self, prompt: &str, sink: AgentSink) -> Box<dyn AnswerHandle> {
            self.start_in_context(
                prompt,
                sink,
                Arc::new(eb_api::DenyAll),
                None,
                None,
                TurnContext::default(),
            )
        }

        fn start_in_context(
            &self,
            _prompt: &str,
            sink: AgentSink,
            _permissions: Arc<dyn PermissionPrompter>,
            _workspace: Option<PathBuf>,
            _route: Option<&str>,
            context: TurnContext,
        ) -> Box<dyn AnswerHandle> {
            std::thread::spawn(move || {
                let _ = sink.send(AgentEvent::Session { id: "sess_live".into() });
                let _ = sink.send(AgentEvent::Replay {
                    event: Box::new(AgentEvent::Delta {
                        text: "REPLAY_SHOULD_NOT_AUDIT".into(),
                    }),
                });
                let _ = sink.send(AgentEvent::Replay {
                    event: Box::new(AgentEvent::Failed {
                        message: "replay failure must not settle".into(),
                    }),
                });
                let _ = sink.send(AgentEvent::Replay {
                    event: Box::new(AgentEvent::Session { id: "sess_replay".into() }),
                });
                let sid = context.session_id.unwrap_or_else(|| "missing".into());
                let transcript = context.replay_transcript.unwrap_or_default();
                let transcript_seen = transcript.contains("TRANSCRIPT_SHOULD_NOT_AUDIT");
                let _ = sink.send(AgentEvent::Delta {
                    text: format!(
                        "context={sid} transcript_len={} transcript_seen={transcript_seen} LIVE_SHOULD_AUDIT",
                        transcript.len()
                    ),
                });
                let _ = sink.send(AgentEvent::Finished);
            });
            Box::new(DeafHandle)
        }
    }

    impl AnswerSource for Scripted {
        fn start(&self, prompt: &str, sink: AgentSink) -> Box<dyn AnswerHandle> {
            self.start_in_context(
                prompt,
                sink,
                Arc::new(eb_api::DenyAll),
                None,
                None,
                TurnContext::default(),
            )
        }

        fn start_in_context(
            &self,
            _prompt: &str,
            sink: AgentSink,
            permissions: Arc<dyn PermissionPrompter>,
            _workspace: Option<PathBuf>,
            _route: Option<&str>,
            _context: TurnContext,
        ) -> Box<dyn AnswerHandle> {
            let script = self.script.clone();
            let started = self.started.clone();
            std::thread::spawn(move || {
                started.fetch_add(1, Ordering::SeqCst);
                script(&sink, permissions);
            });
            Box::new(DeafHandle)
        }
    }

    fn temp_dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "eb-bridge-{name}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|time| time.as_nanos())
                .unwrap_or(0)
        ));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn bridge(dir: &Path, source: Arc<dyn AnswerSource>) -> KernelBridge {
        KernelBridge::open_in(dir, source, Arc::new(AgentRuntime::new())).unwrap()
    }

    /// The previous owner released the directory only when its lock file is
    /// gone; until then a second `open` would rightly be refused.
    fn wait_for_owner_release(dir: &Path) {
        let deadline = Instant::now() + Duration::from_secs(10);
        while dir.join("owner.lock").exists() {
            assert!(
                Instant::now() < deadline,
                "the previous owner never released {}",
                dir.display()
            );
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    /// Move this turn's events into `seen`, leaving every other turn's events
    /// in the bridge's queue: waiting for one turn must never swallow another
    /// turn's terminal event, or the later wait sees an empty transcript.
    fn drain_for(bridge: &KernelBridge, token: u64, seen: &mut Vec<AgentEvent>) {
        let mut others = Vec::new();
        for item in bridge.drain_events() {
            if item.token == token {
                seen.push(item.event);
            } else {
                others.push(item);
            }
        }
        if !others.is_empty() {
            let mut events = bridge.shared.events.lock().unwrap();
            others.append(&mut events);
            *events = others;
        }
    }

    fn wait_for_until(
        bridge: &KernelBridge,
        token: u64,
        what: &str,
        done: impl Fn(&[AgentEvent]) -> bool,
    ) -> Vec<AgentEvent> {
        let deadline = Instant::now() + Duration::from_secs(10);
        let mut seen = Vec::new();
        loop {
            drain_for(bridge, token, &mut seen);
            if done(&seen) {
                return seen;
            }
            assert!(Instant::now() < deadline, "timed out waiting for {what}: {seen:?}");
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    fn wait_for(bridge: &KernelBridge, token: u64, what: &str) -> Vec<AgentEvent> {
        wait_for_until(bridge, token, what, |seen| {
            seen.iter()
                .any(|event| matches!(event, AgentEvent::Finished | AgentEvent::Failed { .. }))
        })
    }

    fn request(prompt: &str, workspace: &Path) -> TurnRequest {
        TurnRequest {
            prompt: prompt.into(),
            workspace: Some(workspace.to_path_buf()),
            route: None,
            context: TurnContext::default(),
            legacy_plan: None,
            plan_item_id: None,
        }
    }

    /// The CI flake reported `timed out waiting for the second turn: []`:
    /// waiting for one turn drained the queue and swallowed another turn's
    /// terminal event. Waiting for one turn must leave the others intact.
    #[test]
    fn waiting_for_one_turn_keeps_another_turns_events() {
        let dir = temp_dir("drain-preserve");
        let bridge = bridge(
            &dir.join("kernel"),
            Scripted::new(|sink, _| {
                let _ = sink.send(AgentEvent::Finished);
            }),
        );
        bridge.shared.push_event(2, AgentEvent::Finished);
        let shared = bridge.shared.clone();
        let produce = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(20));
            shared.push_event(1, AgentEvent::Finished);
        });
        let first = wait_for(&bridge, 1, "the first turn");
        produce.join().unwrap();
        assert!(matches!(first.last(), Some(AgentEvent::Finished)), "{first:?}");
        let second = wait_for(&bridge, 2, "the second turn");
        assert!(matches!(second.last(), Some(AgentEvent::Finished)), "{second:?}");
        bridge.shutdown();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn replay_events_are_dropped_and_session_context_reaches_the_worker() {
        let dir = temp_dir("replay");
        let workdir = dir.join("work");
        std::fs::create_dir_all(&workdir).unwrap();
        let kernel_dir = dir.join("kernel");
        let bridge = bridge(&kernel_dir, Arc::new(SessionEcho));
        let mut request = request("hi", &workdir);
        request.context.session_id = Some("sess_prop".into());
        let transcript = "User: prior question\nAssistant: prior answer TRANSCRIPT_SHOULD_NOT_AUDIT\n";
        request.context.replay_transcript = Some(transcript.to_string());
        let token = bridge.submit(request);
        let events = wait_for(&bridge, token, "the turn to settle");
        assert!(
            events.iter().any(|event| matches!(event, AgentEvent::Session { id } if id == "sess_live")),
            "{events:?}"
        );
        assert!(
            events.iter().any(|event| matches!(event, AgentEvent::Delta { text } if *text == format!("context=sess_prop transcript_len={} transcript_seen=true LIVE_SHOULD_AUDIT", transcript.len()))),
            "{events:?}"
        );
        assert!(matches!(events.last(), Some(AgentEvent::Finished)), "{events:?}");
        assert!(
            !events.iter().any(|event| matches!(event, AgentEvent::Replay { .. })),
            "replay must never reach host events: {events:?}"
        );
        assert!(
            !events.iter().any(|event| matches!(event, AgentEvent::Failed { .. })),
            "a replayed Failed must not settle the turn: {events:?}"
        );
        assert!(
            !events.iter().any(|event| matches!(event, AgentEvent::Session { id } if id == "sess_replay")),
            "a replayed Session must not reach the host: {events:?}"
        );
        let log = std::fs::read_to_string(kernel_dir.join("events.jsonl")).unwrap_or_default();
        assert!(
            !log.contains("REPLAY_SHOULD_NOT_AUDIT"),
            "replay must never enter the kernel audit log: {log}"
        );
        assert!(
            !log.contains("TRANSCRIPT_SHOULD_NOT_AUDIT"),
            "rebuilt-session transcript must never enter the kernel audit log: {log}"
        );
        assert!(
            !log.contains("replay failure must not settle"),
            "replayed failures must never enter the audit log: {log}"
        );
        assert!(
            log.contains("LIVE_SHOULD_AUDIT"),
            "live worker events must still be audited: {log}"
        );
        bridge.shutdown();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_turn_streams_through_the_kernel_and_settles() {
        let dir = temp_dir("stream");
        let workdir = dir.join("work");
        std::fs::create_dir_all(&workdir).unwrap();
        let source = Scripted::new(|sink, _| {
            let _ = sink.send(AgentEvent::Started { name: "test".into() });
            let _ = sink.send(AgentEvent::Delta { text: "hello ".into() });
            let _ = sink.send(AgentEvent::Delta { text: "world".into() });
            let _ = sink.send(AgentEvent::Block {
                block: eb_api::model::Block::Text("done".into()),
            });
            let _ = sink.send(AgentEvent::Finished);
        });
        let bridge = bridge(&dir.join("kernel"), source.clone());
        let token = bridge.submit(request("hi", &workdir));
        let events = wait_for(&bridge, token, "the turn to settle");
        assert!(matches!(events.first(), Some(AgentEvent::Started { .. })), "{events:?}");
        assert!(
            events
                .iter()
                .any(|event| matches!(event, AgentEvent::Delta { text } if text == "world")),
            "{events:?}"
        );
        assert!(
            events
                .iter()
                .any(|event| matches!(event, AgentEvent::Block { .. })),
            "a rich payload must survive the round trip: {events:?}"
        );
        assert!(matches!(events.last(), Some(AgentEvent::Finished)), "{events:?}");
        assert_eq!(source.started.load(Ordering::SeqCst), 1);
        bridge.shutdown();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_second_owner_of_the_same_directory_is_refused() {
        let dir = temp_dir("owner");
        let kernel_dir = dir.join("kernel");
        let source = Scripted::new(|sink, _| {
            let _ = sink.send(AgentEvent::Finished);
        });
        let first = bridge(&kernel_dir, source.clone());
        let second = KernelBridge::open_in(&kernel_dir, source, Arc::new(AgentRuntime::new()));
        let error = second.err().expect("a second owner must not start");
        assert!(error.contains("kernel unavailable"), "{error}");
        first.shutdown();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_cancel_converges_without_a_late_result() {
        let dir = temp_dir("cancel");
        let workdir = dir.join("work");
        std::fs::create_dir_all(&workdir).unwrap();
        let release = Arc::new(AtomicBool::new(false));
        let script_release = release.clone();
        let source = Scripted::new(move |sink, _| {
            let _ = sink.send(AgentEvent::Delta { text: "streaming".into() });
            while !script_release.load(Ordering::SeqCst) {
                std::thread::sleep(Duration::from_millis(10));
            }
            // A late result after a cancel must not settle anything.
            let _ = sink.send(AgentEvent::Finished);
        });
        let bridge = bridge(&dir.join("kernel"), source);
        let token = bridge.submit(request("hi", &workdir));
        // Cancel only once the turn is actually streaming: a fixed sleep can
        // expire before the submit thread has dispatched under load, and the
        // cancel would then hit the run before the dispatch exists.
        wait_for_until(&bridge, token, "the turn to start streaming", |events| {
            events
                .iter()
                .any(|event| matches!(event, AgentEvent::Delta { text } if text == "streaming"))
        });
        bridge.cancel(token);
        let events = wait_for(&bridge, token, "the cancel to converge");
        assert!(
            events
                .iter()
                .any(|event| matches!(event, AgentEvent::Failed { message } if message == "Cancelled")),
            "{events:?}"
        );
        release.store(true, Ordering::SeqCst);
        bridge.shutdown();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_shared_directory_is_refused_and_says_so() {
        let dir = temp_dir("dirconflict");
        let workdir = dir.join("work");
        std::fs::create_dir_all(&workdir).unwrap();
        let release = Arc::new(AtomicBool::new(false));
        let script_release = release.clone();
        let source = Scripted::new(move |sink, _| {
            let _ = sink.send(AgentEvent::Delta { text: "first".into() });
            while !script_release.load(Ordering::SeqCst) {
                std::thread::sleep(Duration::from_millis(10));
            }
            let _ = sink.send(AgentEvent::Finished);
        });
        let bridge = bridge(&dir.join("kernel"), source);
        let first = bridge.submit(request("one", &workdir));
        // Wait until the first turn actually holds the directory (its worker
        // has started and streamed): a fixed sleep can expire before the
        // submit thread dispatched under load, letting the second turn win the
        // directory and putting the wait notice on the wrong turn.
        wait_for_until(&bridge, first, "the first turn to hold the directory", |events| {
            events
                .iter()
                .any(|event| matches!(event, AgentEvent::Delta { text } if text == "first"))
        });
        let second = bridge.submit(request("two", &workdir));
        // The second turn must not have started while the first holds the
        // directory, and the wait must be visible.
        let notices = wait_for_until(&bridge, second, "the second turn's wait notice", |events| {
            events.iter().any(|event| {
                matches!(
                    event,
                    AgentEvent::Status { text } if text.contains("in use by another turn")
                )
            })
        });
        assert!(
            notices.iter().any(|event| matches!(
                event,
                AgentEvent::Status { text } if text.contains("in use by another turn")
            )),
            "{notices:?}"
        );
        assert!(
            !notices
                .iter()
                .any(|event| matches!(event, AgentEvent::Finished | AgentEvent::Failed { .. })),
            "the second turn must not settle while the directory is held: {notices:?}"
        );
        release.store(true, Ordering::SeqCst);
        let first_events = wait_for(&bridge, first, "the first turn");
        assert!(matches!(first_events.last(), Some(AgentEvent::Finished)), "{first_events:?}");
        let events = wait_for(&bridge, second, "the second turn");
        assert!(matches!(events.last(), Some(AgentEvent::Finished)), "{events:?}");
        bridge.shutdown();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_permission_ask_is_never_answered_without_a_client() {
        let dir = temp_dir("permission");
        let workdir = dir.join("work");
        std::fs::create_dir_all(&workdir).unwrap();
        let target = workdir.join("a.txt");
        let source = Scripted::new(move |sink, prompter| {
            let decision = prompter.ask_scoped(
                PermissionRequest {
                    title: "Write /work/a.txt".into(),
                    options: vec![
                        PermissionOption {
                            id: "allow_once".into(),
                            label: "Allow".into(),
                            kind: "allow_once".into(),
                        },
                        PermissionOption {
                            id: "reject_once".into(),
                            label: "Reject".into(),
                            kind: "reject_once".into(),
                        },
                    ],
                },
                PermissionScope {
                    tool_class: Some("fs.write".into()),
                    path: Some(target.clone()),
                },
            );
            let _ = sink.send(AgentEvent::Delta {
                text: format!("{decision:?}"),
            });
            let _ = sink.send(AgentEvent::Finished);
        });
        let bridge = bridge(&dir.join("kernel"), source);
        let token = bridge.submit(request("hi", &workdir));

        // The ask reaches the window as a kernel approval record, and until
        // someone answers it the backend stays blocked: no auto-approve.
        let deadline = Instant::now() + Duration::from_secs(10);
        let mut ask = None;
        while Instant::now() < deadline && ask.is_none() {
            for item in bridge.take_host_requests() {
                if let HostRequest::Permission { request, scope, reply } = item {
                    assert_eq!(request.title, "Write /work/a.txt");
                    assert_eq!(scope.tool_class.as_deref(), Some("fs.write"));
                    ask = Some(reply);
                }
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        let ask = ask.expect("the ask must reach the window as a kernel approval");
        let pending = bridge
            .shared
            .with_session(|session| bridge.shared.kernel().list_pending_approvals(session))
            .unwrap();
        assert_eq!(pending.len(), 1, "the ask must be a durable pending record");
        assert!(
            bridge.drain_events().into_iter().all(|item| item.token != token
                || !matches!(item.event, AgentEvent::Finished | AgentEvent::Failed { .. })),
            "nothing may settle while the ask is unanswered"
        );

        // Answering it lets the turn through, and the answer is what the
        // backend receives.
        ask.send(PermissionDecision::Selected("allow_once".into()))
            .unwrap();
        let events = wait_for(&bridge, token, "the turn to settle");
        assert!(
            events
                .iter()
                .any(|event| matches!(event, AgentEvent::Delta { text } if text.contains("allow_once"))),
            "the backend must receive the user's answer: {events:?}"
        );
        assert!(matches!(events.last(), Some(AgentEvent::Finished)), "{events:?}");
        bridge.shutdown();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn an_inline_permission_card_is_mediated_by_the_kernel() {
        let dir = temp_dir("inline-permission");
        let workdir = dir.join("work");
        std::fs::create_dir_all(&workdir).unwrap();
        let target = workdir.join("b.txt");
        let source = Scripted::new(move |sink, _| {
            let (reply, answer) = mpsc::channel();
            let _ = sink.send(AgentEvent::PermissionRequested {
                request: PermissionRequest {
                    title: "Write b.txt".into(),
                    options: vec![
                        PermissionOption {
                            id: "allow_once".into(),
                            label: "Allow".into(),
                            kind: "allow_once".into(),
                        },
                        PermissionOption {
                            id: "reject_once".into(),
                            label: "Reject".into(),
                            kind: "reject_once".into(),
                        },
                    ],
                },
                responder: PermissionResponder::new(reply),
                scope: PermissionScope {
                    tool_class: Some("fs.write".into()),
                    path: Some(target.clone()),
                },
            });
            let decision = answer
                .recv_timeout(Duration::from_secs(10))
                .unwrap_or(PermissionDecision::Cancelled);
            let _ = sink.send(AgentEvent::Delta {
                text: format!("{decision:?}"),
            });
            let _ = sink.send(AgentEvent::Finished);
        });
        let bridge = bridge(&dir.join("kernel"), source);
        let token = bridge.submit(request("hi", &workdir));

        // The card the transcript renders is the proxied one, and the kernel
        // holds the record that actually authorizes the ask.
        let deadline = Instant::now() + Duration::from_secs(10);
        let mut card = None;
        while Instant::now() < deadline && card.is_none() {
            for item in bridge.drain_events() {
                if item.token != token {
                    continue;
                }
                if let AgentEvent::PermissionRequested { responder, .. } = item.event {
                    card = Some(responder);
                }
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        let card = card.expect("the inline card must reach the transcript");
        let pending = bridge
            .shared
            .with_session(|session| bridge.shared.kernel().list_pending_approvals(session))
            .unwrap();
        assert_eq!(pending.len(), 1, "the card must be backed by a kernel record");
        assert!(card.respond(PermissionDecision::Selected("allow_once".into())));

        let events = wait_for(&bridge, token, "the turn to settle");
        assert!(
            events
                .iter()
                .any(|event| matches!(event, AgentEvent::Delta { text } if text.contains("allow_once"))),
            "the source must receive the kernel-confirmed answer: {events:?}"
        );
        bridge.shutdown();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_legacy_plan_grant_is_never_inherited() {
        let dir = temp_dir("legacy");
        let workdir = dir.join("work");
        std::fs::create_dir_all(&workdir).unwrap();
        let source = Scripted::new(|sink, _| {
            let _ = sink.send(AgentEvent::Finished);
        });
        let bridge = bridge(&dir.join("kernel"), source.clone());
        let mut turn = request("plan item", &workdir);
        turn.legacy_plan = Some(LegacyPlanRef {
            plan_id: "item-1".into(),
            workspace: workdir.clone(),
            approved_at_ms: 1,
        });
        let token = bridge.submit(turn);

        // The migrated grant authorizes nothing until the window answers it.
        let deadline = Instant::now() + Duration::from_secs(10);
        let mut declined = false;
        while Instant::now() < deadline && !declined {
            for item in bridge.take_host_requests() {
                if let HostRequest::LegacyConfirm { reply, .. } = item {
                    let _ = reply.send(false);
                    declined = true;
                }
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(declined, "the migration must ask the window to re-confirm");
        let events = wait_for(&bridge, token, "the refused turn");
        assert!(
            events.iter().any(|event| matches!(
                event,
                AgentEvent::Failed { message } if message.contains("re-confirmed")
            )),
            "{events:?}"
        );
        assert_eq!(source.started.load(Ordering::SeqCst), 0, "nothing may run");
        bridge.shutdown();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_reconfirmed_legacy_grant_authorizes_exactly_one_turn() {
        let dir = temp_dir("legacy-ok");
        let workdir = dir.join("work");
        std::fs::create_dir_all(&workdir).unwrap();
        let source = Scripted::new(|sink, _| {
            let _ = sink.send(AgentEvent::Finished);
        });
        let bridge = bridge(&dir.join("kernel"), source.clone());
        let mut turn = request("plan item", &workdir);
        turn.legacy_plan = Some(LegacyPlanRef {
            plan_id: "item-2".into(),
            workspace: workdir.clone(),
            approved_at_ms: 1,
        });
        let token = bridge.submit(turn);
        let deadline = Instant::now() + Duration::from_secs(10);
        let mut confirmed = false;
        while Instant::now() < deadline && !confirmed {
            for item in bridge.take_host_requests() {
                if let HostRequest::LegacyConfirm { reply, .. } = item {
                    let _ = reply.send(true);
                    confirmed = true;
                }
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(confirmed, "the window must be asked to re-confirm");
        let events = wait_for(&bridge, token, "the confirmed turn");
        assert!(matches!(events.last(), Some(AgentEvent::Finished)), "{events:?}");
        assert_eq!(source.started.load(Ordering::SeqCst), 1);

        // The one-shot confirmation is spent: the same plan item cannot run
        // again on the strength of the old approval.
        let mut again = request("plan item", &workdir);
        again.legacy_plan = Some(LegacyPlanRef {
            plan_id: "item-2".into(),
            workspace: workdir.clone(),
            approved_at_ms: 1,
        });
        let second = bridge.submit(again);
        let events = wait_for(&bridge, second, "the spent grant");
        assert!(
            events.iter().any(|event| matches!(
                event,
                AgentEvent::Failed { message } if message.contains("already spent")
            )),
            "{events:?}"
        );
        assert_eq!(source.started.load(Ordering::SeqCst), 1, "nothing may run twice");
        bridge.shutdown();
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A clean exit and a restart on the same data directory must leave the
    /// first chat turn usable. The kernel binds an idempotency key to the
    /// entity's owning session for the life of the directory, so a key that
    /// only counted turns inside one process was refused as "owned by another
    /// session" on every restart.
    #[test]
    fn a_restarted_host_can_chat_again_in_the_same_directory() {
        let dir = temp_dir("restart");
        let kernel_dir = dir.join("kernel");
        let workdir = dir.join("work");
        std::fs::create_dir_all(&workdir).unwrap();
        let source = Scripted::new(|sink, _| {
            let _ = sink.send(AgentEvent::Started { name: "test".into() });
            let _ = sink.send(AgentEvent::Finished);
        });

        let first = bridge(&kernel_dir, source.clone());
        let token = first.submit(request("before the restart", &workdir));
        let events = wait_for(&first, token, "the first turn");
        assert!(matches!(events.last(), Some(AgentEvent::Finished)), "{events:?}");
        first.shutdown();
        drop(first);
        wait_for_owner_release(&kernel_dir);

        let second = bridge(&kernel_dir, source.clone());
        let token = second.submit(request("after the restart", &workdir));
        let events = wait_for(&second, token, "the first turn after a restart");
        assert!(
            !events.iter().any(|event| matches!(
                event,
                AgentEvent::Failed { message } if message.contains("idempotency")
            )),
            "a restart must not be refused as a replay: {events:?}"
        );
        assert!(matches!(events.last(), Some(AgentEvent::Finished)), "{events:?}");
        assert_eq!(source.started.load(Ordering::SeqCst), 2);
        second.shutdown();
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A re-confirmation dialog may stay open for minutes. Nothing else may
    /// queue behind it: a second turn's approval must still be answered, and a
    /// cancel must take effect at once.
    #[test]
    fn a_pending_reconfirmation_blocks_nothing_else() {
        let dir = temp_dir("legacy-lock");
        let kernel_dir = dir.join("kernel");
        let first_dir = dir.join("a");
        let second_dir = dir.join("b");
        std::fs::create_dir_all(&first_dir).unwrap();
        std::fs::create_dir_all(&second_dir).unwrap();
        let target = second_dir.join("b.txt");
        let source = Scripted::new(move |sink, prompter| {
            let decision = prompter.ask_scoped(
                PermissionRequest {
                    title: "Write b.txt".into(),
                    options: vec![
                        PermissionOption {
                            id: "allow_once".into(),
                            label: "Allow".into(),
                            kind: "allow_once".into(),
                        },
                        PermissionOption {
                            id: "reject_once".into(),
                            label: "Reject".into(),
                            kind: "reject_once".into(),
                        },
                    ],
                },
                PermissionScope {
                    tool_class: Some("fs.write".into()),
                    path: Some(target.clone()),
                },
            );
            let _ = sink.send(AgentEvent::Delta {
                text: format!("{decision:?}"),
            });
            let _ = sink.send(AgentEvent::Finished);
        });
        let bridge = bridge(&kernel_dir, source);

        // Turn one parks on a migrated plan approval that nobody answers.
        let mut waiting_turn = request("plan item", &first_dir);
        waiting_turn.legacy_plan = Some(LegacyPlanRef {
            plan_id: "item-open".into(),
            workspace: first_dir.clone(),
            approved_at_ms: 1,
        });
        let waiting = bridge.submit(waiting_turn);
        let deadline = Instant::now() + Duration::from_secs(10);
        let mut open_dialog = None;
        while open_dialog.is_none() && Instant::now() < deadline {
            for item in bridge.take_host_requests() {
                if let HostRequest::LegacyConfirm { reply, .. } = item {
                    // Held, never answered: the dialog stays open.
                    open_dialog = Some(reply);
                }
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        let open_dialog = open_dialog.expect("the migration must ask the window to re-confirm");

        // A second turn must still reach the kernel and have its ask answered
        // while that dialog is open.
        let second = bridge.submit(request("second", &second_dir));
        let deadline = Instant::now() + Duration::from_secs(10);
        let mut ask = None;
        while ask.is_none() && Instant::now() < deadline {
            for item in bridge.take_host_requests() {
                if let HostRequest::Permission { reply, .. } = item {
                    ask = Some(reply);
                }
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        let ask = ask.expect("a concurrent approval must not queue behind the open dialog");
        ask.send(PermissionDecision::Selected("allow_once".into()))
            .unwrap();
        let events = wait_for(&bridge, second, "the second turn");
        assert!(matches!(events.last(), Some(AgentEvent::Finished)), "{events:?}");

        // And a cancel must land immediately instead of waiting out the TTL.
        let cancelled_at = Instant::now();
        bridge.cancel(waiting);
        let events = wait_for(&bridge, waiting, "the cancelled turn");
        assert!(
            cancelled_at.elapsed() < Duration::from_secs(5),
            "cancel waited for the dialog: {:?}",
            cancelled_at.elapsed()
        );
        assert!(
            events.iter().any(|event| matches!(
                event,
                AgentEvent::Failed { message } if message == "Cancelled"
            )),
            "{events:?}"
        );

        let shutdown_at = Instant::now();
        bridge.shutdown();
        assert!(
            shutdown_at.elapsed() < Duration::from_secs(5),
            "shutdown waited for the dialog: {:?}",
            shutdown_at.elapsed()
        );
        drop(open_dialog);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Two concurrent dispatches of one real plugin backend, each in its own
    /// directory: separate sessions, separate messages, a cancel that touches
    /// only its own attempt, and results that stay in their own directory.
    #[test]
    fn two_workers_in_independent_directories_stay_isolated() {
        let dir = temp_dir("dual");
        let kernel_dir = dir.join("kernel");
        let first_dir = dir.join("worker-a");
        let second_dir = dir.join("worker-b");
        std::fs::create_dir_all(&first_dir).unwrap();
        std::fs::create_dir_all(&second_dir).unwrap();

        let source: Arc<dyn AnswerSource> = Arc::new(HoldFirstChunk {
            inner: Arc::new(
                eb_plugin_demo_agent::FakeAgent::writing_workspace(Duration::from_millis(40), 8),
            ),
            prompt: "first",
        });
        let bridge = bridge(&kernel_dir, source);
        let first = bridge.submit(request("first", &first_dir));
        let second = bridge.submit(request("second", &second_dir));

        // Cancel one attempt mid-stream; the other must run to its own end.
        // Mid-stream means after the bridge has delivered a streamed chunk:
        // waiting only for the note file (written before the first chunk) can
        // still miss the stream entirely on a machine slow enough to starve
        // this thread past the whole turn.
        let mut seen_first = Vec::new();
        let mut seen_second = Vec::new();
        let deadline = Instant::now() + Duration::from_secs(20);
        loop {
            for item in bridge.drain_events() {
                if item.token == first {
                    seen_first.push(item.event);
                } else if item.token == second {
                    seen_second.push(item.event);
                }
            }
            if seen_first
                .iter()
                .any(|event| matches!(event, AgentEvent::Delta { text } if text.starts_with("chunk ")))
            {
                break;
            }
            assert!(
                Instant::now() < deadline,
                "the first worker never streamed: {seen_first:?}"
            );
            std::thread::sleep(Duration::from_millis(5));
        }
        bridge.cancel(first);

        let deadline = Instant::now() + Duration::from_secs(20);
        let terminal = |events: &[AgentEvent]| {
            events
                .iter()
                .any(|event| matches!(event, AgentEvent::Finished | AgentEvent::Failed { .. }))
        };
        while !(terminal(&seen_first) && terminal(&seen_second)) {
            for item in bridge.drain_events() {
                if item.token == first {
                    seen_first.push(item.event);
                } else if item.token == second {
                    seen_second.push(item.event);
                }
            }
            assert!(
                Instant::now() < deadline,
                "timed out: first={seen_first:?} second={seen_second:?}"
            );
            std::thread::sleep(Duration::from_millis(10));
        }

        // Cancel isolation: only the cancelled attempt stopped.
        assert!(
            seen_first.iter().any(|event| matches!(
                event,
                AgentEvent::Failed { message } if message == "Cancelled"
            )),
            "{seen_first:?}"
        );
        assert!(matches!(seen_second.last(), Some(AgentEvent::Finished)), "{seen_second:?}");

        // Message isolation: neither turn ever mentions the other's directory,
        // and neither was made to wait for it.
        let mentions = |events: &[AgentEvent], needle: &str| {
            events.iter().any(|event| match event {
                AgentEvent::Status { text } | AgentEvent::Delta { text } => text.contains(needle),
                _ => false,
            })
        };
        assert!(mentions(&seen_first, &first_dir.display().to_string()), "{seen_first:?}");
        assert!(!mentions(&seen_first, &second_dir.display().to_string()), "{seen_first:?}");
        assert!(mentions(&seen_second, &second_dir.display().to_string()), "{seen_second:?}");
        assert!(!mentions(&seen_second, &first_dir.display().to_string()), "{seen_second:?}");
        for events in [&seen_first, &seen_second] {
            assert!(
                !mentions(events, "in use by another turn"),
                "independent directories must be admitted together: {events:?}"
            );
        }

        // Result isolation: each worker wrote only into the directory it was
        // handed, and nothing else landed there.
        for (workdir, other) in [(&first_dir, &second_dir), (&second_dir, &first_dir)] {
            let entries: Vec<String> = std::fs::read_dir(workdir)
                .unwrap()
                .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
                .collect();
            assert_eq!(entries, vec!["agent-note.txt".to_string()], "{entries:?}");
            let note = std::fs::read_to_string(workdir.join("agent-note.txt")).unwrap();
            assert!(note.contains(&workdir.display().to_string()), "{note}");
            assert!(!note.contains(&other.display().to_string()), "{note}");
        }

        // Two attempts, two workers — not one shared session.
        let log = std::fs::read_to_string(kernel_dir.join("events.jsonl")).unwrap_or_default();
        let dispatches: std::collections::HashSet<&str> = log
            .lines()
            .filter(|line| line.contains("\"type\":\"dispatch_intent\""))
            .filter_map(|line| line.split("\"dispatch\":\"").nth(1))
            .filter_map(|rest| rest.split('"').next())
            .collect();
        assert_eq!(dispatches.len(), 2, "each turn must own its dispatch: {log}");
        bridge.shutdown();
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The same isolation guarantee against the real custom-model backend —
    /// curl + SSE against a local OpenAI-compatible mock — rather than the
    /// demo plugin: two concurrent turns in independent directories each run
    /// to their own answer, on their own dispatch.
    ///
    /// Plain answers only: a tool round would ask the composer permission
    /// mode, which parallel tests in this binary mutate, so the workspace
    /// write path stays covered by the demo-plugin test above.
    #[test]
    fn two_real_model_turns_in_independent_directories_stay_isolated() {
        for tool in ["python3", "curl"] {
            let available = std::process::Command::new(tool)
                .arg("--version")
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .status()
                .map(|status| status.success())
                .unwrap_or(false);
            if !available {
                eprintln!("skipping: the custom-model backend needs {tool}");
                return;
            }
        }
        let dir = temp_dir("dual-real");
        let kernel_dir = dir.join("kernel");
        let first_dir = dir.join("worker-a");
        let second_dir = dir.join("worker-b");
        std::fs::create_dir_all(&first_dir).unwrap();
        std::fs::create_dir_all(&second_dir).unwrap();

        let server = crate::test_support::MockServer::start("plain");
        let address = server.address.clone();

        let source: Arc<dyn AnswerSource> = Arc::new(crate::custom_model::CustomModel::new(
            crate::custom_model::CustomConfig {
                name: "mock".into(),
                base_url: format!("http://{address}/v1"),
                api_key: "test-key".into(),
                model: "mock-model".into(),
                context_length: None,
            },
        ));
        let bridge = bridge(&kernel_dir, source);
        let first = bridge.submit(request("alpha turn", &first_dir));
        let second = bridge.submit(request("beta turn", &second_dir));

        let deadline = Instant::now() + Duration::from_secs(60);
        let mut seen_first = Vec::new();
        let mut seen_second = Vec::new();
        let terminal = |events: &[AgentEvent]| {
            events
                .iter()
                .any(|event| matches!(event, AgentEvent::Finished | AgentEvent::Failed { .. }))
        };
        while !(terminal(&seen_first) && terminal(&seen_second)) {
            for item in bridge.drain_events() {
                if item.token == first {
                    seen_first.push(item.event);
                } else if item.token == second {
                    seen_second.push(item.event);
                }
            }
            assert!(
                Instant::now() < deadline,
                "timed out: first={seen_first:?} second={seen_second:?}"
            );
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(matches!(seen_first.last(), Some(AgentEvent::Finished)), "{seen_first:?}");
        assert!(matches!(seen_second.last(), Some(AgentEvent::Finished)), "{seen_second:?}");

        // Answer isolation: the backend echoes the prompt it was handed, so
        // each turn must carry its own and never the other's.
        let text = |events: &[AgentEvent]| {
            events
                .iter()
                .filter_map(|event| match event {
                    AgentEvent::Delta { text } | AgentEvent::Status { text } => Some(text.as_str()),
                    _ => None,
                })
                .collect::<String>()
        };
        let first_text = text(&seen_first);
        let second_text = text(&seen_second);
        assert!(first_text.contains("alpha turn"), "{first_text}");
        assert!(!first_text.contains("beta turn"), "{first_text}");
        assert!(second_text.contains("beta turn"), "{second_text}");
        assert!(!second_text.contains("alpha turn"), "{second_text}");
        for events in [&seen_first, &seen_second] {
            assert!(
                !text(events).contains("in use by another turn"),
                "independent directories must be admitted together: {events:?}"
            );
        }

        // Two attempts, two workers — not one shared session.
        let log = std::fs::read_to_string(kernel_dir.join("events.jsonl")).unwrap_or_default();
        let dispatches: std::collections::HashSet<&str> = log
            .lines()
            .filter(|line| line.contains("\"type\":\"dispatch_intent\""))
            .filter_map(|line| line.split("\"dispatch\":\"").nth(1))
            .filter_map(|rest| rest.split('"').next())
            .collect();
        assert_eq!(dispatches.len(), 2, "each turn must own its dispatch: {log}");

        bridge.shutdown();
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A failed assertion unwinds past any explicit cleanup; the mock guard
    /// must reap its python child while unwinding so the port and process are
    /// not leaked into the rest of the run.
    #[test]
    fn a_panicking_test_still_reaps_the_mock_server() {
        let available = std::process::Command::new("python3")
            .arg("--version")
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
            .map(|status| status.success())
            .unwrap_or(false);
        if !available {
            eprintln!("skipping: python3 not available");
            return;
        }
        let seen = Arc::new(Mutex::new(None::<(u32, String)>));
        let sink = seen.clone();
        let outcome = std::thread::spawn(move || {
            let server = crate::test_support::MockServer::start("plain");
            *sink.lock().unwrap() = Some((server.pid(), server.address.clone()));
            panic!("simulated assertion failure");
        })
        .join();
        assert!(outcome.is_err(), "the spawned test must have panicked");
        let (pid, address) = seen
            .lock()
            .unwrap()
            .clone()
            .expect("the mock server started before panicking");

        #[cfg(unix)]
        {
            let alive = unsafe { libc::kill(pid as i32, 0) } == 0;
            assert!(!alive, "mock server pid {pid} is still alive after unwind");
        }
        let connect = std::net::TcpStream::connect_timeout(
            &address.parse().expect("a socket address"),
            Duration::from_millis(500),
        );
        assert!(connect.is_err(), "mock server still serving on {address}");
    }
}
