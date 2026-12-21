//! The kernel facade: one `Kernel` per data directory, owned via `owner.lock`,
//! driving the dispatch → worker → settle pipeline with crash-safe ordering
//! (FEAT#55 §1–§9).
//!
//! Ordering contract (P0.2): the dispatch INTENT is durable before any
//! execution starts; every non-terminal dispatch found at `open` becomes
//! `NeedsReview` — never auto-redispatched, never auto-settled.

use crate::agent::*;
use crate::approvals::{self, *};
use crate::events::*;
use crate::id::*;
use crate::mailbox::*;
use crate::owner::{self, *};
use crate::queue::*;
use crate::questions::{self, *};
use crate::sessions::{self, *};
use crate::states::*;
use crate::store::*;
use crate::workdir::*;
use crate::worktree::{self, WorktreeRecord, WorktreeStatus};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc, Mutex};
use std::time::{Duration, Instant};

#[derive(Clone, Debug)]
pub struct KernelConfig {
    /// How long a `CancelRequested` dispatch may stay unconfirmed before it
    /// escalates to `NeedsReview`.
    pub cancel_grace: Duration,
    /// Shared-directory policy for writable overlap (P0.4).
    pub dir_policy: DirPolicy,
    /// Live subscriber queue bound; overflow drops with a visible `LiveItem::Gap`.
    pub subscriber_capacity: usize,
    /// Ceiling on a worker-requested approval TTL: the persisted record
    /// expires at `min(worker ttl, approval_ttl)`, so an operator can bound
    /// how long an unanswered request may stay open.
    pub approval_ttl: Duration,
}

impl Default for KernelConfig {
    fn default() -> Self {
        Self {
            cancel_grace: Duration::from_secs(5),
            dir_policy: DirPolicy::Reject,
            subscriber_capacity: 256,
            approval_ttl: Duration::from_secs(600),
        }
    }
}

/// Block reason prefix for a task parked by an unmet dependency.
pub const DEP_REASON_PREFIX: &str = "deps:";
/// Block reason prefix for a task parked by a working-directory conflict.
pub const DIR_REASON_PREFIX: &str = "dir:";

/// Stable audit label for a mailbox recipient.
fn recipient_label(recipient: &Recipient) -> String {
    match recipient {
        Recipient::Coordinator { run } => format!("coordinator {run}"),
        Recipient::Dispatch { dispatch } => format!("dispatch {dispatch}"),
    }
}

/// Outcome of one scheduling pass.
#[derive(Debug, Default)]
pub struct ScheduleReport {
    /// Dispatches started (or replayed from an idempotency key).
    pub started: Vec<DispatchId>,
    /// Candidates that were refused, with the reason. A refusal never hides
    /// the rest of the queue.
    pub skipped: Vec<(TaskId, KernelError)>,
}

#[derive(Debug)]
pub enum KernelError {
    Io(std::io::Error),
    Owner(String),
    Store(StoreError),
    Transition(TransitionError),
    Approval(ApprovalError),
    Admission(AdmissionError),
    NotFound(String),
    Forbidden(String),
    /// Session kind cannot perform this operation.
    NeedsControl(String),
    /// Run is frozen after an owner crash until a control session adopts it.
    Frozen { run: RunId },
    /// The run has dispatches in NeedsReview; new dispatch paused (P0.2).
    BlockedByReview { run: RunId },
    /// Task cannot be dispatched from its current state.
    BadTaskState { task: TaskId, status: TaskStatus },
    /// The cancel could not be recorded: the attempt is already terminal or
    /// awaiting review. Returning `Ok` here would tell a caller it stopped
    /// something that keeps running.
    NotCancellable { dispatch: DispatchId, status: DispatchStatus },
    /// `resolve_review` only applies to a dispatch that is under review.
    NotUnderReview { dispatch: DispatchId, status: DispatchStatus },
    /// Factory id is not registered.
    UnknownFactory(String),
    /// Factory lacks a capability the dispatch requires.
    UnsupportedCapability { factory: String, missing: String },
    /// Shared writable directory conflict (Reject policy).
    DirConflict { holders: Vec<String> },
    /// Task parked in Blocked by DirPolicy::Queue.
    Queued { reason: String },
    /// `shutdown()` has begun: no new work is admitted.
    ShuttingDown(String),
    /// The idempotency key is already bound to a different entity/target, so
    /// replaying it would silently swallow a distinct request.
    IdempotencyConflict { key: String, detail: String },
    /// A migrated legacy plan grant is not in a state that allows this.
    LegacyGrantState { grant: LegacyGrantId, status: LegacyGrantStatus },
    /// The answer carries a `grant_version` older than the record's current one.
    LegacyGrantStale { grant: LegacyGrantId, expected: u64, got: u64 },
    /// The proposed scope authorizes more than the migrated baseline allows:
    /// history may be narrowed by a re-confirmation, never widened.
    LegacyGrantWidensScope { grant: LegacyGrantId, detail: String },
    /// The grant was migrated but never re-confirmed, so it authorizes nothing.
    LegacyGrantUnconfirmed { grant: LegacyGrantId },
    /// A concurrency ceiling refused the attempt (phase 2 §3).
    QuotaExceeded { scope: String, limit: usize, holders: Vec<String> },
    /// The run can no longer take new work: a late instruction or dispatch
    /// must not resume it (phase 2 §4).
    RunNotActive { run: RunId, status: RunStatus },
    /// The message cannot be sent to this recipient in its current state.
    RecipientUnavailable { detail: String },
    /// The acknowledgement does not apply to the message's current state.
    MessageState { message: MessageId, state: MessageState },
    /// The backend cannot receive follow-up messages, so the kernel refuses to
    /// claim a delivery it cannot make.
    DeliveryUnsupported { dispatch: DispatchId, detail: String },
    /// Question lookup/answer validation failure.
    Question(QuestionError),
    /// The question exists but its attempt can no longer act on an answer: a
    /// late answer is dropped, never applied.
    QuestionNotAnswerable {
        question: QuestionId,
        dispatch: Option<DispatchId>,
        status: Option<DispatchStatus>,
    },
    /// The task has no attempts left, or is not in a state a retry may reopen.
    NotRetryable { task: TaskId, status: TaskStatus, attempts: u32, max_attempts: u32 },
    /// A worktree could not be allocated or cleaned up safely (non-git workdir,
    /// path overlap, git failure). The reason is diagnostic, never a path to
    /// bypass admission.
    WorktreeUnavailable { reason: String },
    /// The task still owns a live or unreviewed attempt, so its worktree may
    /// not be reclaimed out from under it.
    WorktreeInUse { worktree: WorktreeId },
}

impl std::fmt::Display for KernelError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            KernelError::Io(e) => write!(f, "io: {e}"),
            KernelError::Owner(m) => write!(f, "owner: {m}"),
            KernelError::Store(e) => write!(f, "store: {e}"),
            KernelError::Transition(e) => write!(f, "{e}"),
            KernelError::Approval(e) => write!(f, "approval: {e}"),
            KernelError::Admission(e) => write!(f, "admission: {e}"),
            KernelError::NotFound(m) => write!(f, "not found: {m}"),
            KernelError::Forbidden(m) => write!(f, "forbidden: {m}"),
            KernelError::NeedsControl(m) => write!(f, "control session required: {m}"),
            KernelError::Frozen { run } => write!(f, "run {run} frozen pending review/adoption"),
            KernelError::BlockedByReview { run } => {
                write!(f, "run {run} has unresolved review dispatches")
            }
            KernelError::BadTaskState { task, status } => {
                write!(f, "task {task} cannot dispatch from {status:?}")
            }
            KernelError::NotCancellable { dispatch, status } => {
                write!(f, "dispatch {dispatch} cannot be cancelled from {status:?}")
            }
            KernelError::NotUnderReview { dispatch, status } => {
                write!(f, "dispatch {dispatch} is {status:?}, not NeedsReview")
            }
            KernelError::UnknownFactory(id) => write!(f, "unknown agent factory {id}"),
            KernelError::UnsupportedCapability { factory, missing } => {
                write!(f, "factory {factory} lacks capability: {missing}")
            }
            KernelError::DirConflict { holders } => {
                write!(f, "shared writable directory held by {holders:?}")
            }
            KernelError::Queued { reason } => write!(f, "queued: {reason}"),
            KernelError::ShuttingDown(op) => write!(f, "kernel is shutting down: {op} refused"),
            KernelError::IdempotencyConflict { key, detail } => {
                write!(f, "idempotency key {key} conflict: {detail}")
            }
            KernelError::LegacyGrantState { grant, status } => {
                write!(f, "legacy plan grant {grant} is {status:?}")
            }
            KernelError::LegacyGrantStale { grant, expected, got } => write!(
                f,
                "legacy plan grant {grant} version mismatch: have {got}, current {expected}"
            ),
            KernelError::LegacyGrantWidensScope { grant, detail } => {
                write!(f, "legacy plan grant {grant} cannot be widened: {detail}")
            }
            KernelError::LegacyGrantUnconfirmed { grant } => write!(
                f,
                "legacy plan grant {grant} has no re-confirmed scope yet"
            ),
            KernelError::QuotaExceeded { scope, limit, holders } => write!(
                f,
                "{scope} concurrency limit {limit} reached (held by {holders:?})"
            ),
            KernelError::RunNotActive { run, status } => {
                write!(f, "run {run} is {status:?} and takes no new work")
            }
            KernelError::RecipientUnavailable { detail } => write!(f, "recipient unavailable: {detail}"),
            KernelError::MessageState { message, state } => {
                write!(f, "message {message} is {state:?}")
            }
            KernelError::DeliveryUnsupported { dispatch, detail } => {
                write!(f, "dispatch {dispatch} cannot receive messages: {detail}")
            }
            KernelError::Question(e) => write!(f, "question: {e}"),
            KernelError::QuestionNotAnswerable { question, dispatch, status } => write!(
                f,
                "question {question} can no longer be answered (dispatch {dispatch:?} is {status:?})"
            ),
            KernelError::NotRetryable { task, status, attempts, max_attempts } => write!(
                f,
                "task {task} is {status:?} with {attempts}/{max_attempts} attempts used"
            ),
            KernelError::WorktreeUnavailable { reason } => {
                write!(f, "worktree unavailable: {reason}")
            }
            KernelError::WorktreeInUse { worktree } => {
                write!(f, "worktree {worktree} is still in use by its task")
            }
        }
    }
}
impl std::error::Error for KernelError {}
impl From<std::io::Error> for KernelError {
    fn from(e: std::io::Error) -> Self {
        KernelError::Io(e)
    }
}
impl From<StoreError> for KernelError {
    fn from(e: StoreError) -> Self {
        KernelError::Store(e)
    }
}
impl From<TransitionError> for KernelError {
    fn from(e: TransitionError) -> Self {
        KernelError::Transition(e)
    }
}
impl From<ApprovalError> for KernelError {
    fn from(e: ApprovalError) -> Self {
        KernelError::Approval(e)
    }
}
impl From<QuestionError> for KernelError {
    fn from(e: QuestionError) -> Self {
        KernelError::Question(e)
    }
}
impl From<QuotaError> for KernelError {
    fn from(e: QuotaError) -> Self {
        match e {
            QuotaError::Exceeded { scope, limit, holders } => KernelError::QuotaExceeded {
                scope: scope.to_string(),
                limit,
                holders,
            },
        }
    }
}
impl From<AcquireError> for KernelError {
    fn from(e: AcquireError) -> Self {
        KernelError::Owner(e.to_string())
    }
}

pub(crate) struct Inner {
    pub dir: PathBuf,
    pub owner: OwnerGuard,
    pub store: Mutex<Store>,
    pub bus: EventBus,
    pub factories: Mutex<HashMap<String, Arc<dyn AgentFactory>>>,
    pub sessions: Mutex<HashMap<SessionId, SessionState>>,
    /// Live worker handles by dispatch — runtime only, never persisted.
    pub handles: Mutex<HashMap<DispatchId, Box<dyn WorkerHandle>>>,
    /// Pending approval id → resolver for the blocked worker thread.
    pub approval_replies: Mutex<HashMap<ApprovalId, mpsc::Sender<ApprovalReply>>>,
    /// Pending question id → resolver for the blocked worker thread.
    pub question_replies: Mutex<HashMap<QuestionId, mpsc::Sender<QuestionReply>>>,
    pub config: KernelConfig,
    /// Phase-2 concurrency ceilings. Separate from `KernelConfig` so existing
    /// hosts that build that struct keep compiling unchanged.
    pub limits: ConcurrencyLimits,
    /// Serializes worktree creation/reclamation so one task never gets two
    /// worktrees and cleanup never races a fresh allocation.
    pub worktree_ops: Mutex<()>,
    pub shutdown: AtomicBool,
}

/// What a result did to its dispatch, decided under the store lock.
enum SettlePlan {
    /// Terminal dispatch: the result is late, nothing changes.
    Dropped,
    /// The result cannot legally settle from this status: audited as late and
    /// escalated to `NeedsReview` instead of settling.
    Escalated { task_move: Option<(TaskStatus, TaskStatus)> },
    Settled { to: DispatchStatus, task_move: Option<(TaskStatus, TaskStatus)> },
}

/// Why an answer was not applied. Decided under the store lock; the audit
/// events are emitted after the lock is released.
enum AnswerRefusal {
    /// Not open, expired, or a stale version — including a second concurrent
    /// answer that lost the race for the same question.
    Stale(QuestionError),
    /// The attempt or its run can no longer act on an answer.
    NotAnswerable {
        dispatch: Option<DispatchId>,
        status: Option<DispatchStatus>,
        run_status: Option<RunStatus>,
    },
    /// The durable write failed.
    Failed(KernelError),
}

/// Cloneable handle to the single kernel owning `dir`.
#[derive(Clone)]
pub struct Kernel {
    pub(crate) inner: Arc<Inner>,
}

impl std::fmt::Debug for Kernel {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Kernel")
            .field("dir", &self.inner.dir)
            .field("owner", &self.inner.owner.info.owner_id)
            .finish()
    }
}

impl Kernel {
    /// Become the owner of `dir`, load state, reconcile crash leftovers.
    /// `factories` registers agent factories by id before any dispatch.
    pub fn open(
        dir: &Path,
        factories: Vec<Arc<dyn AgentFactory>>,
        config: KernelConfig,
    ) -> Result<Kernel, KernelError> {
        Self::open_with_limits(dir, factories, config, ConcurrencyLimits::default())
    }

    /// Same as [`Kernel::open`] with explicit phase-2 concurrency ceilings.
    pub fn open_with_limits(
        dir: &Path,
        factories: Vec<Arc<dyn AgentFactory>>,
        config: KernelConfig,
        limits: ConcurrencyLimits,
    ) -> Result<Kernel, KernelError> {
        std::fs::create_dir_all(dir)?;
        let owner = owner::acquire(dir)?;
        let store = Store::open(dir)?;
        let inner = Arc::new(Inner {
            dir: dir.to_path_buf(),
            owner,
            store: Mutex::new(store),
            bus: EventBus::new(),
            factories: Mutex::new(
                factories.into_iter().map(|f| (f.id().to_string(), f)).collect(),
            ),
            sessions: Mutex::new(HashMap::new()),
            handles: Mutex::new(HashMap::new()),
            approval_replies: Mutex::new(HashMap::new()),
            question_replies: Mutex::new(HashMap::new()),
            config,
            limits,
            worktree_ops: Mutex::new(()),
            shutdown: AtomicBool::new(false),
        });
        let kernel = Kernel { inner };
        kernel.reconcile()?;
        Ok(kernel)
    }

    pub fn owner_info(&self) -> OwnerInfo {
        self.inner.owner.info.clone()
    }

    /// Read-only owner query without opening the kernel (CLI "is it running").
    pub fn inspect_owner(dir: &Path) -> Option<OwnerInfo> {
        owner::inspect(dir)
    }

    // ---------- sessions ----------

    pub fn control_session(&self) -> SessionHandle {
        self.session(SessionKind::Control)
    }

    pub fn observer_session(&self) -> SessionHandle {
        self.session(SessionKind::Observer)
    }

    fn session(&self, kind: SessionKind) -> SessionHandle {
        let id = SessionId::new();
        self.inner.sessions.lock().unwrap().insert(
            id.clone(),
            SessionState { id: id.clone(), kind, last_seen_ms: now_ms(), missed: 0 },
        );
        SessionHandle { inner: self.inner.clone(), id, kind, open: AtomicBool::new(true) }
    }

    /// Heartbeat for liveness detection; returns false if session is gone.
    pub fn heartbeat(&self, session: &SessionHandle) -> bool {
        let mut sessions = self.inner.sessions.lock().unwrap();
        match sessions.get_mut(&session.id) {
            Some(s) => {
                s.last_seen_ms = now_ms();
                s.missed = 0;
                true
            }
            None => false,
        }
    }

    /// Reap control sessions past the missed-heartbeat window; their runs get
    /// the normal cancel flow. Observer sessions are never reaped into cancels.
    pub fn reap_stale_sessions(&self) -> Vec<SessionId> {
        let reaped = {
            let mut sessions = self.inner.sessions.lock().unwrap();
            sessions::reap_stale(
                &mut *sessions,
                now_ms(),
                sessions::HEARTBEAT_INTERVAL_MS,
                sessions::MISSED_LIMIT,
            )
        };
        for id in &reaped {
            self.session_closed(id);
        }
        reaped
    }

    fn session_closed(&self, id: &SessionId) {
        let kind = {
            let mut sessions = self.inner.sessions.lock().unwrap();
            sessions.remove(id).map(|s| s.kind)
        };
        let Some(kind) = kind else { return };
        self.emit(KernelEvent::SessionClosed {
            session: id.clone(),
            kind: kind.as_str().to_string(),
        })
        .ok();
        if kind != SessionKind::Control {
            return; // observers own nothing
        }
        // Cancel every run this session owns, and invalidate its pending
        // approvals (P0.3: control-session exit kills its approval requests).
        let runs: Vec<RunId> = self
            .with_store(|s| {
                s.state
                    .runs
                    .iter()
                    .filter(|r| &r.control_session == id && !r.status.is_terminal())
                    .map(|r| r.id.clone())
                    .collect()
            });
        for run in runs {
            let _ = self.cancel_run_id(&run);
        }
        self.invalidate_approvals_for_session(id, "control session closed");
    }

    fn invalidate_approvals_for_session(&self, session: &SessionId, reason: &str) {
        let mut appended = Vec::new();
        {
            let mut store = self.inner.store.lock().unwrap();
            let ids = approvals::invalidate_pending(
                &mut store.state.approvals,
                |a| a.requester_session.as_ref() == Some(session),
                reason,
            );
            if ids.is_empty() {
                return;
            }
            for id in &ids {
                if let Some(reply) = self.inner.approval_replies.lock().unwrap().remove(id) {
                    let _ = reply.send(ApprovalReply::Cancelled);
                }
                if let Ok(ev) = store.append_event(KernelEvent::ApprovalInvalidated {
                    approval: id.clone(),
                    reason: reason.to_string(),
                }) {
                    appended.push(ev);
                }
            }
            let _ = store.persist();
        }
        for ev in appended {
            self.inner.bus.publish(&ev);
        }
    }

    /// P0.3: a cancelled or finished attempt keeps no authorization. Every
    /// pending request of `dispatch` is invalidated, its `grant_version` is
    /// bumped (so a late answer is stale), the waiting worker is released with
    /// `ApprovalReply::Cancelled`, and the invalidation is audited. Grants
    /// already handed to this attempt die with it too: a `Granted` scope must
    /// not stay reusable once the attempt is cancelled, settled or reviewed.
    fn invalidate_approvals_for_dispatch(&self, dispatch: &DispatchId, reason: &str) {
        let mut appended = Vec::new();
        {
            let mut store = self.inner.store.lock().unwrap();
            let ids = approvals::invalidate_authorizing(
                &mut store.state.approvals,
                |a| &a.dispatch == dispatch,
                reason,
            );
            if ids.is_empty() {
                return;
            }
            for id in &ids {
                if let Some(reply) = self.inner.approval_replies.lock().unwrap().remove(id) {
                    let _ = reply.send(ApprovalReply::Cancelled);
                }
                if let Ok(ev) = store.append_event(KernelEvent::ApprovalInvalidated {
                    approval: id.clone(),
                    reason: reason.to_string(),
                }) {
                    appended.push(ev);
                }
            }
            let _ = store.persist();
        }
        for ev in appended {
            self.inner.bus.publish(&ev);
        }
    }

    // ---------- runs & tasks ----------

    /// Create a run owned by a control session. Idempotent on `key`.
    pub fn create_run(
        &self,
        session: &SessionHandle,
        goal: &str,
        key: IdempotencyKey,
    ) -> Result<RunId, KernelError> {
        self.require_control(session, "create_run")?;
        let result = self.create_run_inner(session, goal, key);
        let target = result.as_ref().map(|run| run.to_string()).unwrap_or_default();
        self.audit(session, "create_run", target, &result);
        result
    }

    fn create_run_inner(
        &self,
        session: &SessionHandle,
        goal: &str,
        key: IdempotencyKey,
    ) -> Result<RunId, KernelError> {
        self.require_live("create_run")?;
        if let Some((target, _)) = self.with_store(|s| s.idem_lookup(&key)) {
            // A replay is only a replay for the session that owns the entity;
            // a key bound to another target kind is a conflict, never a
            // silently swallowed request.
            let detail = match target {
                IdemTarget::Run(id) => {
                    let owner = self.with_store(|s| s.run(&id).map(|r| r.control_session.clone()));
                    match owner {
                        Some(o) if o == session.id => return Ok(id),
                        Some(_) => format!("run {id} is owned by another session"),
                        None => return Err(KernelError::NotFound(format!("run {id}"))),
                    }
                }
                other => format!("key already bound to {other:?}"),
            };
            return Err(KernelError::IdempotencyConflict { key: key.to_string(), detail });
        }
        let run = RunId::new();
        {
            let mut store = self.inner.store.lock().unwrap();
            store.state.runs.push(RunRecord {
                id: run.clone(),
                goal: goal.to_string(),
                control_session: session.id.clone(),
                status: RunStatus::Active,
                frozen: false,
                created_at_ms: now_ms(),
            });
            store.idem_insert(&key, IdemTarget::Run(run.clone()), run.to_string());
            store.persist()?;
        }
        self.emit(KernelEvent::RunCreated { run: run.clone() })?;
        self.emit(KernelEvent::RunTransition {
            run: run.clone(),
            from: RunStatus::Created,
            to: RunStatus::Active,
        })?;
        Ok(run)
    }

    /// Add a task to a run with default scheduling: no dependencies, team
    /// class, one attempt — the task starts `Ready`.
    pub fn add_task(
        &self,
        session: &SessionHandle,
        run: &RunId,
        spec: TaskSpec,
        key: IdempotencyKey,
    ) -> Result<TaskId, KernelError> {
        self.add_task_with(session, run, spec, TaskScheduling::default(), key)
    }

    /// Add a task with explicit scheduling facts (phase 2 §3).
    ///
    /// A dependency must already exist in the SAME run, so the dependency graph
    /// is acyclic by construction: a task can only wait for work that was
    /// created before it. A task with dependencies starts `Pending` and becomes
    /// `Ready` only once every dependency has `Settled`.
    pub fn add_task_with(
        &self,
        session: &SessionHandle,
        run: &RunId,
        spec: TaskSpec,
        sched: TaskScheduling,
        key: IdempotencyKey,
    ) -> Result<TaskId, KernelError> {
        self.require_control(session, "add_task")?;
        let result = self.add_task_with_inner(session, run, spec, sched, key);
        let target = match &result {
            Ok(task) => task.to_string(),
            Err(_) => run.to_string(),
        };
        self.audit(session, "add_task", target, &result);
        result
    }

    fn add_task_with_inner(
        &self,
        session: &SessionHandle,
        run: &RunId,
        spec: TaskSpec,
        sched: TaskScheduling,
        key: IdempotencyKey,
    ) -> Result<TaskId, KernelError> {
        self.require_live("add_task")?;
        self.require_run_owner(session, run)?;
        // `Completed`/`Cancelled` are terminal: a finished run takes no new work.
        if let Some(status) = self.with_store(|s| s.run(run).map(|r| r.status)) {
            if status.is_terminal() {
                return Err(KernelError::Forbidden(format!("run {run} is {status:?}")));
            }
        }
        if let Some((target, _)) = self.with_store(|s| s.idem_lookup(&key)) {
            let detail = match target {
                IdemTarget::Task(id) => {
                    let bound_run = self.with_store(|s| s.task(&id).map(|t| t.run.clone()));
                    match bound_run {
                        Some(r) if &r == run => return Ok(id),
                        Some(r) => format!("task {id} belongs to run {r}, not {run}"),
                        None => return Err(KernelError::NotFound(format!("task {id}"))),
                    }
                }
                other => format!("key already bound to {other:?}"),
            };
            return Err(KernelError::IdempotencyConflict { key: key.to_string(), detail });
        }
        let task = TaskId::new();
        {
            let mut store = self.inner.store.lock().unwrap();
            for dep in &sched.deps {
                match store.task(dep) {
                    Some(record) if &record.run == run => {}
                    Some(record) => {
                        return Err(KernelError::Forbidden(format!(
                            "dependency {dep} belongs to run {}, not {run}",
                            record.run
                        )))
                    }
                    None => {
                        return Err(KernelError::NotFound(format!("dependency task {dep}")));
                    }
                }
            }
            let enqueue_seq = store.next_enqueue_seq();
            let status = if sched.deps.is_empty() {
                TaskStatus::Ready
            } else {
                TaskStatus::Pending
            };
            store.state.tasks.push(TaskRecord {
                id: task.clone(),
                run: run.clone(),
                spec,
                status,
                block_reason: None,
                result: None,
                created_at_ms: now_ms(),
                sched,
                attempts: 0,
                enqueue_seq,
            });
            store.idem_insert(&key, IdemTarget::Task(task.clone()), task.to_string());
            store.persist()?;
        }
        self.emit(KernelEvent::TaskAdded { task: task.clone(), run: run.clone() })?;
        // A dependency that already failed blocks the newcomer immediately.
        self.refresh_dependencies_of(&task);
        Ok(task)
    }

    // ---------- dispatch ----------

    /// Persist the dispatch intent, THEN start execution (P0.2 ordering).
    /// Returns the DispatchId — replaying with the same idempotency key
    /// returns the same id without a second side effect.
    pub fn dispatch(
        &self,
        session: &SessionHandle,
        task_id: &TaskId,
        key: IdempotencyKey,
    ) -> Result<DispatchId, KernelError> {
        let result = match self.plan_dispatch(session, task_id, key)? {
            DispatchPlan::Replay(id) => Ok(id),
            DispatchPlan::Start(planned) => {
                let id = planned.dispatch.clone();
                self.start_dispatch(planned)?;
                Ok(id)
            }
        };
        self.audit(session, "dispatch", task_id.to_string(), &result);
        result
    }

    /// Plan every dispatch first, then start them. All intents are durable
    /// before the first backend worker exists, so independent tasks really
    /// overlap: no attempt can settle before the last intent is on disk.
    /// A refused item leaves the others untouched; results keep input order.
    pub fn dispatch_batch(
        &self,
        session: &SessionHandle,
        items: &[(TaskId, IdempotencyKey)],
    ) -> Vec<Result<DispatchId, KernelError>> {
        let mut results: Vec<Result<DispatchId, KernelError>> = Vec::with_capacity(items.len());
        let mut pending: Vec<(usize, PlannedDispatch)> = Vec::new();
        for (index, (task_id, key)) in items.iter().enumerate() {
            match self.plan_dispatch(session, task_id, key.clone()) {
                Ok(DispatchPlan::Replay(id)) => results.push(Ok(id)),
                Ok(DispatchPlan::Start(planned)) => {
                    results.push(Ok(planned.dispatch.clone()));
                    pending.push((index, planned));
                }
                Err(error) => results.push(Err(error)),
            }
        }
        for (index, planned) in pending {
            if let Err(error) = self.start_dispatch(planned) {
                results[index] = Err(error);
            }
        }
        for (index, (task_id, _)) in items.iter().enumerate() {
            self.audit(session, "dispatch_batch", task_id.to_string(), &results[index]);
        }
        results
    }

    /// Validation, admission and intent persistence. No backend process
    /// exists when this returns: the intent is the crash boundary.
    fn plan_dispatch(
        &self,
        session: &SessionHandle,
        task_id: &TaskId,
        key: IdempotencyKey,
    ) -> Result<DispatchPlan, KernelError> {
        self.require_control(session, "dispatch")?;
        self.require_live("dispatch")?;
        if let Some((target, _)) = self.with_store(|s| s.idem_lookup(&key)) {
            // Replay only when the key is bound to a dispatch of THIS task; a
            // key reused across tasks must surface as a conflict instead of
            // returning another task's DispatchId with no side effect.
            let detail = match target {
                IdemTarget::Dispatch(id) => {
                    let bound_task = self.with_store(|s| s.dispatch(&id).map(|d| d.task.clone()));
                    match bound_task {
                        Some(t) if &t == task_id => return Ok(DispatchPlan::Replay(id)),
                        Some(t) => format!("dispatch {id} belongs to task {t}, not {task_id}"),
                        None => return Err(KernelError::NotFound(format!("dispatch {id}"))),
                    }
                }
                other => format!("key already bound to {other:?}"),
            };
            return Err(KernelError::IdempotencyConflict { key: key.to_string(), detail });
        }

        // ---- validation phase: nothing persisted yet ----
        let (run_id, spec, existing_worktree, legacy_prefix) = {
            let store = self.inner.store.lock().unwrap();
            let task = store.task(task_id).ok_or_else(|| {
                KernelError::NotFound(format!("task {task_id}"))
            })?;
            let run = store.run(&task.run).ok_or_else(|| {
                KernelError::NotFound(format!("run {}", task.run))
            })?;
            if &run.control_session != &session.id {
                return Err(KernelError::Forbidden(format!(
                    "run {} owned by another session",
                    run.id
                )));
            }
            if run.frozen {
                return Err(KernelError::Frozen { run: run.id.clone() });
            }
            if run.status != RunStatus::Active {
                return Err(KernelError::Forbidden(format!(
                    "run {} is {:?}",
                    run.id, run.status
                )));
            }
            if task.status != TaskStatus::Ready {
                return Err(KernelError::BadTaskState {
                    task: task.id.clone(),
                    status: task.status,
                });
            }
            // Unknown executions pause new dispatch for the whole run.
            let has_review = store
                .dispatches_of_run(&run.id)
                .iter()
                .any(|d| d.status == DispatchStatus::NeedsReview);
            if has_review {
                return Err(KernelError::BlockedByReview { run: run.id.clone() });
            }
            // A retry reuses the worktree bound to its task: that directory is
            // the attempt's workspace, so the legacy scope check below applies
            // to it as well as to the original directory.
            let existing_worktree = store.active_worktree_of_task(task_id).cloned();
            let effective_for_scope = existing_worktree
                .as_ref()
                .map(|w| w.workdir.clone())
                .unwrap_or_else(|| task.spec.workdir.clone());
            // P0.3: a task carrying a migrated legacy plan grant is authorized
            // only by a scope the user re-confirmed. An unconfirmed grant
            // authorizes nothing, and the task's directory must stay inside the
            // confirmed scope.
            let mut legacy_prefix = None;
            if let Some(grant_id) = &task.spec.legacy_grant {
                let grant = store.legacy_grant(grant_id).ok_or_else(|| {
                    KernelError::NotFound(format!("legacy plan grant {grant_id}"))
                })?;
                if !grant.status.authorizes_dispatch() {
                    return Err(legacy_grant_refusal(grant_id, grant.status));
                }
                let scope = grant.confirmed_scope.as_ref().ok_or_else(|| {
                    KernelError::LegacyGrantState {
                        grant: grant_id.clone(),
                        status: grant.status,
                    }
                })?;
                if let Some(prefix) = &scope.path_prefix {
                    let workdir = normalize_dir(&effective_for_scope);
                    let prefix = normalize_dir(prefix);
                    if !workdir.starts_with(&prefix) {
                        return Err(KernelError::LegacyGrantWidensScope {
                            grant: grant_id.clone(),
                            detail: format!(
                                "task workdir {} is outside the confirmed scope {}",
                                workdir.display(),
                                prefix.display()
                            ),
                        });
                    }
                    legacy_prefix = Some(prefix);
                }
            }
            (run.id.clone(), task.spec.clone(), existing_worktree, legacy_prefix)
        };
        let mut effective_workdir = existing_worktree
            .as_ref()
            .map(|w| w.workdir.clone())
            .unwrap_or_else(|| spec.workdir.clone());

        // Capability + directory admission BEFORE writing intent: a refused
        // or queued dispatch leaves no half-persisted attempt behind.
        let factory = {
            let factories = self.inner.factories.lock().unwrap();
            factories
                .get(&spec.agent_factory)
                .cloned()
                .ok_or_else(|| KernelError::UnknownFactory(spec.agent_factory.clone()))?
        };
        let caps = factory.capabilities();
        // A task that needs mid-turn permission decisions cannot run on a
        // backend that never declared the capability: refuse loudly instead of
        // silently downgrading to "no approval".
        if spec.requires_approval && !caps.permission_approval {
            return Err(KernelError::UnsupportedCapability {
                factory: spec.agent_factory.clone(),
                missing: "permission_approval".into(),
            });
        }

        // P2 tightening (design §4.4): a worker whose exit could not be proven
        // keeps its directory and its quota slot even when its attempt already
        // settled — "settled" is not "resources released".
        let active_workers: Vec<WorkerRecord> = self.with_store(|s| {
            s.state
                .workers
                .iter()
                .filter(|w| w.status != WorkerStatus::Exited)
                .filter(|w| s.dispatch(&w.dispatch).is_some())
                .cloned()
                .collect()
        });
        // Quota counts the same set: every attempt that still holds resources,
        // plus every worker whose exit is unknown.
        let holdings: Vec<Holding> = self.with_store(|s| {
            s.state
                .dispatches
                .iter()
                .filter_map(|d| {
                    let worker = s.worker(&d.worker)?;
                    let holds = d.status.holds_resources() || worker.status != WorkerStatus::Exited;
                    holds.then(|| Holding {
                        dispatch: d.id.clone(),
                        factory: worker.factory.clone(),
                        workdir: worker.workdir.clone(),
                    })
                })
                .collect()
        });
        if let Err(error) = check_quota(
            &holdings,
            &spec.agent_factory,
            &effective_workdir,
            &self.inner.limits,
            caps.max_concurrent,
        ) {
            let QuotaError::Exceeded { scope, limit, .. } = &error;
            self.emit(KernelEvent::QuotaRefused {
                task: task_id.clone(),
                scope: scope.to_string(),
                limit: *limit,
            })
            .ok();
            return Err(error.into());
        }
        let ro_isolated = caps.workspace_constraint;
        let admission = |dir: &Path| {
            check_admission(
                &active_workers,
                dir,
                spec.read_only,
                ro_isolated,
                self.inner.config.dir_policy,
            )
        };
        let mut conflict = match admission(&effective_workdir) {
            Ok(()) => None,
            Err(AdmissionError::Conflict { holders }) => Some(holders),
        };
        // Phase-3 upgrade (FEAT#55 §6): under `DirPolicy::Queue`, a writable
        // task conflicting on a shared directory first gets an independent
        // kernel worktree. Only when that is impossible (non-git source, root
        // overlap, legacy scope, admission refusal) does it park Blocked.
        if conflict.is_some()
            && self.inner.config.dir_policy == DirPolicy::Queue
            && existing_worktree.is_none()
            && !spec.read_only
        {
            match self.allocate_worktree_with_ops(
                task_id,
                &run_id,
                &spec,
                legacy_prefix.as_deref(),
                Some((&active_workers, ro_isolated)),
            ) {
                Ok(record) => {
                    effective_workdir = record.workdir.clone();
                    conflict = match admission(&effective_workdir) {
                        Ok(()) => None,
                        Err(AdmissionError::Conflict { holders }) => Some(holders),
                    };
                }
                Err(error) => {
                    self.emit(KernelEvent::WorktreeAllocationFailed {
                        task: task_id.clone(),
                        run: run_id.clone(),
                        reason: error.to_string(),
                    })
                    .ok();
                    let failed: Result<WorktreeRecord, KernelError> = Err(error);
                    self.audit(session, "allocate_worktree", task_id.to_string(), &failed);
                }
            }
        }
        if let Some(holders) = conflict {
            match self.inner.config.dir_policy {
                DirPolicy::Reject => {
                    self.emit(KernelEvent::AdmissionConflict {
                        task: task_id.clone(),
                        holders: holders.clone(),
                    })
                    .ok();
                    return Err(KernelError::DirConflict { holders });
                }
                DirPolicy::Queue => {
                    let reason = format!(
                        "{DIR_REASON_PREFIX} shared writable dir held by {}",
                        holders.join(", ")
                    );
                    {
                        let mut store = self.inner.store.lock().unwrap();
                        if let Some(t) = store.task_mut(task_id) {
                            t.status = t.status.transition(TaskStatus::Blocked).unwrap_or(t.status);
                            t.block_reason = Some(reason.clone());
                            store.persist()?;
                        }
                    }
                    self.emit(KernelEvent::AdmissionConflict {
                        task: task_id.clone(),
                        holders,
                    })
                    .ok();
                    return Err(KernelError::Queued { reason });
                }
            }
        }

        // ---- intent persistence: the crash boundary ----
        let dispatch_id = DispatchId::new();
        let worker_id = WorkerId::new();
        let mut launch_spec = spec.clone();
        launch_spec.workdir = effective_workdir.clone();
        {
            let mut store = self.inner.store.lock().unwrap();
            // Re-check under the intent lock: two concurrent dispatches of the
            // same task must not both persist an attempt.
            let current_status = store.task(task_id).map(|t| t.status).ok_or_else(|| {
                KernelError::NotFound(format!("task {task_id}"))
            })?;
            if current_status != TaskStatus::Ready {
                return Err(KernelError::BadTaskState {
                    task: task_id.clone(),
                    status: current_status,
                });
            }
            // The one-shot legacy confirmation is re-read under THIS lock: a
            // revoke or a concurrent dispatch between validation and here must
            // not let two attempts spend the same confirmation.
            let legacy = match &spec.legacy_grant {
                Some(id) => {
                    let grant = store.legacy_grant(id).cloned().ok_or_else(|| {
                        KernelError::NotFound(format!("legacy plan grant {id}"))
                    })?;
                    if !grant.status.authorizes_dispatch() {
                        return Err(legacy_grant_refusal(id, grant.status));
                    }
                    Some(grant)
                }
                None => None,
            };
            store.state.dispatches.push(DispatchRecord {
                id: dispatch_id.clone(),
                task: task_id.clone(),
                worker: worker_id.clone(),
                status: DispatchStatus::Intent,
                created_at_ms: now_ms(),
                outcome: None,
                settled_at_ms: None,
            });
            store.state.workers.push(WorkerRecord {
                id: worker_id.clone(),
                dispatch: dispatch_id.clone(),
                factory: spec.agent_factory.clone(),
                workdir: effective_workdir.clone(),
                read_only: spec.read_only,
                status: WorkerStatus::Registered,
                pid_hint: None,
                created_at_ms: now_ms(),
            });
            {
                let task = store.task_mut(task_id).unwrap();
                task.status = task.status.transition(TaskStatus::InProgress)?;
                // Every attempt counts: a retry needs a NEW DispatchId and is
                // refused once the budget is spent.
                task.attempts += 1;
            }
            if let Some(grant) = &legacy {
                // The re-confirmed scope becomes this attempt's authorization:
                // bound to this dispatch and worker, expiring with the operator
                // ceiling, and dying with the attempt like any other grant.
                let now = now_ms();
                store.state.approvals.push(ApprovalRecord {
                    id: ApprovalId::new(),
                    dispatch: dispatch_id.clone(),
                    worker: worker_id.clone(),
                    scope: grant
                        .confirmed_scope
                        .clone()
                        .expect("a confirmed grant carries its scope"),
                    status: ApprovalStatus::Granted,
                    grant_version: 1,
                    created_at_ms: now,
                    expires_at_ms: now + self.inner.config.approval_ttl.as_millis() as u64,
                    requester_session: Some(session.id.clone()),
                });
                let record = store.legacy_grant_mut(&grant.id).unwrap();
                record.status = LegacyGrantStatus::Consumed;
                record.consumed_by = Some(dispatch_id.clone());
            }
            store.idem_insert(&key, IdemTarget::Dispatch(dispatch_id.clone()), dispatch_id.to_string());
            store.persist()?;
        }
        self.emit(KernelEvent::DispatchIntent {
            dispatch: dispatch_id.clone(),
            task: task_id.clone(),
            worker: worker_id.clone(),
        })?;
        if let Some(grant_id) = &spec.legacy_grant {
            self.emit(KernelEvent::LegacyGrantConsumed {
                grant: grant_id.clone(),
                dispatch: dispatch_id.clone(),
            })?;
        }
        Ok(DispatchPlan::Start(PlannedDispatch {
            dispatch: dispatch_id,
            worker: worker_id,
            spec: launch_spec,
            factory,
        }))
    }

    /// Start a planned dispatch: spawn the backend, register the handle, move
    /// the attempt to Running and hand its event channel to a driver thread.
    /// Returns as soon as the worker exists — never at the end of its life.
    fn start_dispatch(&self, planned: PlannedDispatch) -> Result<(), KernelError> {
        let PlannedDispatch { dispatch: dispatch_id, worker: worker_id, spec, factory } = planned;
        // ---- execution: intent is durable, now spawn ----
        let (sink, rx) = WorkerEventSink::channel(256);
        let worker_spec = WorkerSpec {
            worker_id: worker_id.clone(),
            dispatch_id: dispatch_id.clone(),
            prompt: spec.prompt.clone(),
            workdir: spec.workdir.clone(),
            read_only: spec.read_only,
            auth: AuthContext::default(),
            meta: spec.meta.clone(),
        };
        match factory.spawn(worker_spec, sink) {
            Ok(handle) => {
                // The handle is registered BEFORE the status decision so a
                // cancel arriving right after this point always finds it.
                self.inner.handles.lock().unwrap().insert(dispatch_id.clone(), handle);
                // One store lock decides everything: a cancel recorded while
                // `spawn()` was running left the attempt in `CancelRequested`,
                // and the normal Running path must never overwrite that.
                let (started, worker_move, under_review) = {
                    let mut store = self.inner.store.lock().unwrap();
                    let status = store.dispatch(&dispatch_id).map(|d| d.status);
                    let mut worker_move = None;
                    let started = match status {
                        Some(DispatchStatus::Intent) => {
                            let d = store.dispatch_mut(&dispatch_id).unwrap();
                            d.status = DispatchStatus::Intent.transition(DispatchStatus::Starting)?;
                            d.status = d.status.transition(DispatchStatus::Running)?;
                            let w = store.worker_mut(&worker_id).unwrap();
                            let from = w.status;
                            let to = from.transition(WorkerStatus::Running)?;
                            w.status = to;
                            if to != from {
                                worker_move = Some((from, to));
                            }
                            store.persist()?;
                            true
                        }
                        // Cancelled (or already escalated) while spawn was in
                        // flight: the backend did start, so record that and
                        // converge through the cancel grace — never Running.
                        _ => {
                            if let Some(w) = store.worker_mut(&worker_id) {
                                let from = w.status;
                                if from == WorkerStatus::Registered {
                                    if let Ok(to) = from.transition(WorkerStatus::Running) {
                                        w.status = to;
                                        worker_move = Some((from, to));
                                    }
                                }
                            }
                            store.persist()?;
                            false
                        }
                    };
                    (started, worker_move, status == Some(DispatchStatus::NeedsReview))
                };
                if started {
                    self.emit_dispatch_transition(&dispatch_id, DispatchStatus::Intent, DispatchStatus::Running)?;
                } else {
                    // The handle is the only way to reach a backend that started
                    // anyway, so it is always cancelled. The grace convergence
                    // is NOT repeated when the attempt already escalated: a
                    // second thread would only re-announce the same review.
                    if let Some(handle) = self.inner.handles.lock().unwrap().get(&dispatch_id) {
                        handle.cancel();
                    }
                    if !under_review {
                        self.spawn_cancel_grace(&dispatch_id);
                    }
                }
                // Only a transition that actually happened is announced: a
                // worker already moved to `CancelUnconfirmed` by shutdown must
                // never get a bogus `Registered → Running` line contradicting
                // the persisted state.
                if let Some((from, to)) = worker_move {
                    self.emit_worker_transition(&worker_id, from, to).ok();
                }
                let inner = self.inner.clone();
                let did = dispatch_id.clone();
                std::thread::Builder::new()
                    .name(format!("eb-kernel-dispatch-{dispatch_id}"))
                    .spawn(move || drive_worker(inner, did, rx))
                    .map_err(|e| KernelError::Store(StoreError::Io(std::io::Error::other(e))))?;
            }
            Err(message) => {
                self.fail_dispatch(&dispatch_id, format!("spawn failed: {message}"))?;
            }
        }
        Ok(())
    }

    /// Terminal failure for an attempt that never produced a result (spawn
    /// refused, admission race). `spawn()` returning `Err` is definite proof
    /// that no worker exists, so this also settles an attempt that already
    /// escalated to `NeedsReview`: leaving it there would hold concurrency
    /// quota and directory admission forever on something nobody can adjudicate.
    fn fail_dispatch(&self, dispatch: &DispatchId, reason: String) -> Result<(), KernelError> {
        let outcome = DispatchOutcome::Failed { reason };
        let mut store = self.inner.store.lock().unwrap();
        let Some(d) = store.dispatch(dispatch) else { return Ok(()) };
        let from = d.status;
        let task_id = d.task.clone();
        let worker_id = d.worker.clone();
        if from.is_terminal() && from != DispatchStatus::NeedsReview {
            return Ok(());
        }
        let Ok(failed) = from.transition(DispatchStatus::Failed) else {
            // A cancel was recorded while `spawn()` was in flight and the spawn
            // then failed: no worker exists, so the cancel is already confirmed.
            drop(store);
            self.worker_exited(dispatch, None);
            return Ok(());
        };
        {
            let d = store.dispatch_mut(dispatch).unwrap();
            d.status = failed;
            d.outcome = Some(outcome.clone());
            d.settled_at_ms = Some(now_ms());
        }
        store.mark_settled(dispatch, &outcome);
        let mut task_move = None;
        if let Some(t) = store.task_mut(&task_id) {
            let task_from = t.status;
            if task_from.rides_dispatch() || task_from == TaskStatus::NeedsReview {
                if let Ok(to) = task_from.transition(TaskStatus::Failed) {
                    t.status = to;
                    t.result = Some(outcome.clone());
                    task_move = Some((task_from, to));
                }
            }
        }
        // No process was ever created: the worker record releases its resources.
        let mut worker_move = None;
        if let Some(w) = store.worker_mut(&worker_id) {
            let worker_from = w.status;
            if worker_from != WorkerStatus::Exited {
                if let Ok(to) = worker_from.transition(WorkerStatus::Exited) {
                    w.status = to;
                    worker_move = Some((worker_from, to));
                }
            }
        }
        let run = store.task(&task_id).map(|t| t.run.clone());
        let result_message = run.as_ref().and_then(|run| {
            Self::record_result_message(&mut store, dispatch, &task_id, run, &outcome)
        });
        store.persist()?;
        drop(store);
        self.emit_dispatch_transition(dispatch, from, failed).ok();
        if let Some((task_from, task_to)) = task_move {
            self.emit_task_transition(&task_id, task_from, task_to).ok();
        }
        if let Some((worker_from, worker_to)) = worker_move {
            self.emit_worker_transition(&worker_id, worker_from, worker_to).ok();
        }
        self.emit(KernelEvent::DispatchSettled {
            dispatch: dispatch.clone(),
            outcome,
        })?;
        if let (Some(message), Some(run)) = (&result_message, &run) {
            self.emit(KernelEvent::MessageQueued {
                message: message.clone(),
                run: run.clone(),
                kind: MessageKind::Result,
                recipient: recipient_label(&Recipient::Coordinator { run: run.clone() }),
            })
            .ok();
        }
        self.invalidate_questions_for_dispatch(dispatch, "attempt failed");
        self.drop_messages_for_dispatch(dispatch, "attempt failed");
        self.maybe_release_worktrees_for_task(&task_id);
        if let Some(run) = &run {
            self.refresh_blocked(run);
        }
        // A refused spawn is a settled attempt: the run must not hang `Active`.
        if let Some(run) = run {
            self.maybe_finish_run(&run);
        }
        Ok(())
    }

    // ---------- cancellation ----------

    /// Request cancellation of a whole run. Callable by the owning control
    /// session or by an observer command addressing this run explicitly.
    pub fn cancel_run(&self, session: &SessionHandle, run: &RunId) -> Result<(), KernelError> {
        let result = self.require_run_owner(session, run).and_then(|()| self.cancel_run_id(run));
        self.audit(session, "cancel_run", run.to_string(), &result);
        result
    }

    fn cancel_run_id(&self, run: &RunId) -> Result<(), KernelError> {
        let (from, to) = {
            let mut store = self.inner.store.lock().unwrap();
            let r = store.run_mut(run).ok_or_else(|| KernelError::NotFound(run.to_string()))?;
            if r.status.is_terminal() {
                return Ok(());
            }
            let from = r.status;
            let to = r.status.transition(if from == RunStatus::Created {
                RunStatus::Cancelled
            } else {
                RunStatus::Cancelling
            })?;
            r.status = to;
            store.persist()?;
            (from, to)
        };
        self.emit(KernelEvent::RunTransition { run: run.clone(), from, to })?;
        let dispatches = self.with_store(|s| s.dispatches_of_run(run));
        for d in dispatches {
            if d.status.holds_resources() {
                // An attempt that cannot take a cancel (already under review)
                // stays visible as such; the run-level cancel is recorded.
                let _ = self.request_cancel_dispatch(&d.id);
            }
        }
        self.cancel_undispatched_tasks(run);
        // Nothing this run asked may still be answered, and no instruction may
        // still reach an attempt of it.
        self.invalidate_questions_for_run(run, "run cancel requested");
        self.drop_actionable_messages_of_run(run, "run cancel requested");
        self.maybe_finish_run(run);
        Ok(())
    }

    /// Tasks that never got a dispatch can never start now: mark them
    /// Cancelled (with a transition event) so a cancelling run with no live
    /// attempt can actually finish.
    fn cancel_undispatched_tasks(&self, run: &RunId) {
        let mut moved = Vec::new();
        {
            let mut store = self.inner.store.lock().unwrap();
            let ids: Vec<TaskId> = store
                .tasks_of_run(run)
                .iter()
                .filter(|t| {
                    matches!(
                        t.status,
                        TaskStatus::Pending | TaskStatus::Ready | TaskStatus::Blocked
                    )
                })
                .map(|t| t.id.clone())
                .collect();
            for id in ids {
                if let Some(t) = store.task_mut(&id) {
                    let from = t.status;
                    if let Ok(to) = from.transition(TaskStatus::Cancelled) {
                        t.status = to;
                        moved.push((id, from, to));
                    }
                }
            }
            if !moved.is_empty() {
                store.persist().ok();
            }
        }
        let moved_tasks: Vec<TaskId> = moved.iter().map(|(task, _, _)| task.clone()).collect();
        for (task, from, to) in moved {
            self.emit_task_transition(&task, from, to).ok();
        }
        for task in moved_tasks {
            self.maybe_release_worktrees_for_task(&task);
        }
    }

    /// Request cancellation of one dispatch. Callable by the run's control
    /// session or by an observer command addressing this dispatch explicitly.
    /// Refuses with [`KernelError::NotCancellable`] when the cancel cannot be
    /// recorded — an `Ok` here always means the attempt was told to stop.
    pub fn cancel_dispatch(&self, session: &SessionHandle, dispatch: &DispatchId) -> Result<(), KernelError> {
        let run = {
            let store = self.inner.store.lock().unwrap();
            let d = store.dispatch(dispatch).ok_or_else(|| KernelError::NotFound(dispatch.to_string()))?;
            let t = store.task(&d.task).ok_or_else(|| KernelError::NotFound(d.task.to_string()))?;
            t.run.clone()
        };
        let result = self
            .require_run_owner(session, &run)
            .and_then(|()| self.request_cancel_dispatch(dispatch));
        self.audit(session, "cancel_dispatch", dispatch.to_string(), &result);
        result?;
        self.maybe_finish_run(&run);
        Ok(())
    }

    /// Record a cancel against one attempt. `Intent` is included: `spawn()` may
    /// still be running, and a cancel that arrives in that window must be
    /// recorded — `dispatch()` converges it when the handle comes back instead
    /// of taking the Running path.
    fn request_cancel_dispatch(&self, dispatch: &DispatchId) -> Result<(), KernelError> {
        let (from, spawn_in_flight) = {
            let mut store = self.inner.store.lock().unwrap();
            let status = store
                .dispatch(dispatch)
                .map(|d| d.status)
                .ok_or_else(|| KernelError::NotFound(dispatch.to_string()))?;
            match status {
                // Already recorded: re-requesting changes nothing.
                DispatchStatus::CancelRequested | DispatchStatus::CancelUnconfirmed => return Ok(()),
                DispatchStatus::Intent | DispatchStatus::Starting | DispatchStatus::Running => {}
                status => {
                    return Err(KernelError::NotCancellable {
                        dispatch: dispatch.clone(),
                        status,
                    })
                }
            }
            let to = status.transition(DispatchStatus::CancelRequested)?;
            store.dispatch_mut(dispatch).unwrap().status = to;
            store.persist()?;
            (status, status == DispatchStatus::Intent)
        };
        // P0.3: cancelling an attempt kills its authorization context. This runs
        // only AFTER the cancel is durable — releasing a waiting worker first
        // would let its late result settle an attempt that is still `Running`.
        self.invalidate_approvals_for_dispatch(dispatch, "dispatch cancel requested");
        self.invalidate_questions_for_dispatch(dispatch, "dispatch cancel requested");
        self.drop_messages_for_dispatch(dispatch, "dispatch cancel requested");
        self.emit(KernelEvent::CancelRequested { target: dispatch.to_string() }).ok();
        self.emit_dispatch_transition(dispatch, from, DispatchStatus::CancelRequested).ok();
        if spawn_in_flight {
            // No handle exists yet: `dispatch()` signals the worker the moment
            // `spawn()` returns and owns the grace convergence from there.
            return Ok(());
        }
        if let Some(handle) = self.inner.handles.lock().unwrap().get(dispatch) {
            handle.cancel();
        }
        self.spawn_cancel_grace(dispatch);
        Ok(())
    }

    /// Grace window, then escalate an unconfirmed cancel to NeedsReview.
    fn spawn_cancel_grace(&self, dispatch: &DispatchId) {
        let inner = self.inner.clone();
        let dispatch = dispatch.clone();
        let grace = self.inner.config.cancel_grace;
        std::thread::Builder::new()
            .name(format!("eb-kernel-cancelgrace-{dispatch}"))
            .spawn(move || {
                std::thread::sleep(grace);
                Kernel { inner }.converge_unconfirmed(&dispatch, false);
            })
            .ok();
    }

    /// After the grace window: a proven exit settles as Cancelled; anything
    /// else becomes visibly unconfirmed → NeedsReview (never assumed dead).
    /// `shutdown` widens the set to every attempt still holding resources,
    /// including one whose `spawn()` never came back.
    fn converge_unconfirmed(&self, dispatch: &DispatchId, shutdown: bool) {
        // Late exit proof still wins.
        if let Some(handle) = self.inner.handles.lock().unwrap().get(dispatch) {
            if let WorkerLiveness::Exited { code } = handle.poll_exit() {
                self.worker_exited(dispatch, code);
                return;
            }
        }
        let (from, worker_id, worker_from, task_move) = {
            let mut store = self.inner.store.lock().unwrap();
            let Some(d) = store.dispatch(dispatch) else { return };
            let eligible = match d.status {
                DispatchStatus::CancelRequested | DispatchStatus::CancelUnconfirmed => true,
                status => shutdown && status.holds_resources() && !status.is_terminal(),
            };
            if !eligible {
                return;
            }
            let from = d.status;
            let Ok(to) = from.transition(DispatchStatus::NeedsReview) else { return };
            let worker_id = d.worker.clone();
            let task_id = d.task.clone();
            store.dispatch_mut(dispatch).unwrap().status = to;
            let mut worker_from = None;
            if let Some(w) = store.worker_mut(&worker_id) {
                let wf = w.status;
                w.status = wf.transition(WorkerStatus::CancelUnconfirmed).unwrap_or(wf);
                if w.status != wf {
                    worker_from = Some(wf);
                }
            }
            let mut task_move = None;
            if let Some(t) = store.task_mut(&task_id) {
                if t.status.rides_dispatch() {
                    let task_from = t.status;
                    if let Ok(task_to) = task_from.transition(TaskStatus::NeedsReview) {
                        t.status = task_to;
                        task_move = Some((task_id, task_from, task_to));
                    }
                }
            }
            store.persist().ok();
            (from, worker_id, worker_from, task_move)
        };
        // Release any waiting worker only once the escalation is durable.
        self.invalidate_approvals_for_dispatch(dispatch, "dispatch cancel unconfirmed");
        self.invalidate_questions_for_dispatch(dispatch, "dispatch cancel unconfirmed");
        self.drop_messages_for_dispatch(dispatch, "dispatch cancel unconfirmed");
        self.emit(KernelEvent::ReviewRequired { dispatch: dispatch.clone() }).ok();
        self.emit_dispatch_transition(dispatch, from, DispatchStatus::NeedsReview).ok();
        if let Some(worker_from) = worker_from {
            self.emit_worker_transition(&worker_id, worker_from, WorkerStatus::CancelUnconfirmed).ok();
        }
        if let Some((task, from, to)) = task_move {
            self.emit_task_transition(&task, from, to).ok();
        }
        if let Some(run) = self.run_of_dispatch(dispatch) {
            self.maybe_finish_run(&run);
        }
    }

    // ---------- review resolution ----------

    /// Human verdict on a NeedsReview dispatch (P0.2: the ONLY way unknown
    /// executions leave review — never automatic). Callable by the run's
    /// control session or by an observer command addressing this dispatch.
    ///
    /// One audit line per call, written only once the verdict is settled: a
    /// line emitted before the verdict is applied would record an acceptance
    /// the log may never show (§13.15).
    pub fn resolve_review(
        &self,
        session: &SessionHandle,
        dispatch: &DispatchId,
        verdict: ReviewVerdict,
    ) -> Result<(), KernelError> {
        let result = self.apply_review_verdict(session, dispatch, verdict);
        self.audit(session, "resolve_review", dispatch.to_string(), &result);
        result
    }

    fn apply_review_verdict(
        &self,
        session: &SessionHandle,
        dispatch: &DispatchId,
        verdict: ReviewVerdict,
    ) -> Result<(), KernelError> {
        let (task_id, worker_id) = {
            let store = self.inner.store.lock().unwrap();
            let d = store.dispatch(dispatch).ok_or_else(|| KernelError::NotFound(dispatch.to_string()))?;
            if d.status != DispatchStatus::NeedsReview {
                return Err(KernelError::NotUnderReview {
                    dispatch: dispatch.clone(),
                    status: d.status,
                });
            }
            (d.task.clone(), d.worker.clone())
        };
        let run = {
            let store = self.inner.store.lock().unwrap();
            store.task(&task_id).and_then(|t| store.run(&t.run)).map(|r| r.id.clone())
        };
        let Some(run) = run else {
            return Err(KernelError::NotFound(format!("run for task {task_id}")));
        };
        self.require_run_owner(session, &run)?;
        // A verdict ends this attempt's authority to ask or to be told
        // anything: an answer or instruction still in flight is now late.
        self.invalidate_questions_for_dispatch(dispatch, "review resolved");
        self.drop_messages_for_dispatch(dispatch, "review resolved");

        match verdict {
            ReviewVerdict::ConfirmedExited => {
                // Old attempt is provably dead: record it failed-for-review,
                // free the worker, and let the task retry under a NEW
                // DispatchId — but only while its run can still dispatch. A
                // `Cancelling`/terminal run refuses new dispatch, so a `Ready`
                // task there could neither start nor be cancelled again: it
                // lands terminal instead of becoming unadvanceable.
                let outcome = DispatchOutcome::Failed {
                    reason: "review: confirmed exited".into(),
                };
                let (worker_move, task_move) = {
                    let mut store = self.inner.store.lock().unwrap();
                    // The run status is re-read under THIS lock: a `cancel_run`
                    // that lands after the owner check must not leave a `Ready`
                    // task in a run that can no longer dispatch.
                    let task_target = match store.run(&run).map(|r| r.status) {
                        Some(RunStatus::Active) => TaskStatus::Ready,
                        _ => TaskStatus::Cancelled,
                    };
                    if let Some(d) = store.dispatch_mut(dispatch) {
                        d.status = DispatchStatus::NeedsReview.transition(DispatchStatus::Failed)?;
                        d.outcome = Some(outcome.clone());
                        d.settled_at_ms = Some(now_ms());
                        store.mark_settled(dispatch, &outcome);
                    }
                    let mut worker_move = None;
                    if let Some(w) = store.worker_mut(&worker_id) {
                        let from = w.status;
                        if let Ok(to) = from.transition(WorkerStatus::Exited) {
                            w.status = to;
                            if to != from {
                                worker_move = Some((from, to));
                            }
                        }
                    }
                    let mut task_move = None;
                    if let Some(t) = store.task_mut(&task_id) {
                        let from = t.status;
                        let to = from.transition(task_target)?;
                        t.status = to;
                        t.result = None;
                        if to != from {
                            task_move = Some((from, to));
                        }
                    }
                    store.persist()?;
                    (worker_move, task_move)
                };
                self.emit(KernelEvent::ReviewResolved {
                    dispatch: dispatch.clone(),
                    verdict: ReviewVerdict::ConfirmedExited,
                })?;
                self.emit(KernelEvent::DispatchSettled {
                    dispatch: dispatch.clone(),
                    outcome,
                })?;
                if let Some((from, to)) = worker_move {
                    self.emit_worker_transition(&worker_id, from, to).ok();
                }
                if let Some((from, to)) = task_move {
                    self.emit_task_transition(&task_id, from, to).ok();
                }
            }
            ReviewVerdict::StillRunning => {
                // Adopt: the dispatch returns to Running supervision. Phase 1
                // has no handle for a post-crash worker, so the worker record
                // is left as it was found (ExitUnconfirmed) rather than
                // promoted to Running on no evidence — the next reconcile or
                // exit probe re-reviews it.
                //
                // Adopting is NOT revoking a run-level cancel: in a `Cancelling`
                // or terminal run the cancel is re-issued against the adopted
                // attempt, so a worker that is verifiably still running cannot
                // slip out of the cancel flow (P0.1: the kernel keeps its
                // cleanup responsibility after a cancel was requested).
                let (dispatch_move, worker_move, task_move, run_status) = {
                    let mut store = self.inner.store.lock().unwrap();
                    let Some(run_status) = store.run(&run).map(|r| r.status) else {
                        return Err(KernelError::NotFound(format!("run {run}")));
                    };
                    let mut dispatch_move = None;
                    if let Some(d) = store.dispatch_mut(dispatch) {
                        let from = d.status;
                        let to = from.transition(DispatchStatus::Running)?;
                        d.status = to;
                        if to != from {
                            dispatch_move = Some((from, to));
                        }
                    }
                    let mut worker_move = None;
                    if let Some(w) = store.worker_mut(&worker_id) {
                        let from = w.status;
                        if let Ok(to) = from.transition(WorkerStatus::Running) {
                            w.status = to;
                            if to != from {
                                worker_move = Some((from, to));
                            }
                        }
                    }
                    let mut task_move = None;
                    if let Some(t) = store.task_mut(&task_id) {
                        let from = t.status;
                        let to = from.transition(TaskStatus::InProgress)?;
                        t.status = to;
                        if to != from {
                            task_move = Some((from, to));
                        }
                    }
                    store.persist()?;
                    (dispatch_move, worker_move, task_move, run_status)
                };
                self.emit(KernelEvent::ReviewResolved {
                    dispatch: dispatch.clone(),
                    verdict: ReviewVerdict::StillRunning,
                })?;
                if let Some((from, to)) = dispatch_move {
                    self.emit_dispatch_transition(dispatch, from, to).ok();
                }
                if let Some((from, to)) = worker_move {
                    self.emit_worker_transition(&worker_id, from, to).ok();
                }
                if let Some((from, to)) = task_move {
                    self.emit_task_transition(&task_id, from, to).ok();
                }
                if run_status != RunStatus::Active {
                    // Re-record the cancel (Running → CancelRequested), signal
                    // the handle again and restart the grace window. A late
                    // result may already have settled the attempt, in which
                    // case there is nothing left to cancel.
                    let _ = self.request_cancel_dispatch(dispatch);
                }
            }
            ReviewVerdict::Abandon { ref reason } => {
                let outcome = DispatchOutcome::Failed { reason: reason.clone() };
                let mut store = self.inner.store.lock().unwrap();
                if let Some(d) = store.dispatch_mut(dispatch) {
                    d.status = DispatchStatus::NeedsReview.transition(DispatchStatus::Failed)?;
                    d.outcome = Some(outcome.clone());
                    d.settled_at_ms = Some(now_ms());
                    store.mark_settled(dispatch, &outcome);
                }
                // Worker exit state stays whatever it was — abandoning the
                // attempt does not prove the process died.
                if let Some(t) = store.task_mut(&task_id) {
                    t.status = t.status.transition(TaskStatus::Failed)?;
                    t.result = Some(outcome.clone());
                }
                store.persist()?;
                drop(store);
                self.emit(KernelEvent::ReviewResolved {
                    dispatch: dispatch.clone(),
                    verdict,
                })?;
                self.emit(KernelEvent::DispatchSettled {
                    dispatch: dispatch.clone(),
                    outcome,
                })?;
            }
        }
        // The old attempt's authorization context dies with the verdict: no
        // pending request of it may be answered afterwards (P0.3). Done after
        // the verdict is durable so a released worker cannot settle the attempt
        // before the human decision is recorded.
        self.invalidate_approvals_for_dispatch(dispatch, "review resolved");
        self.maybe_release_worktrees_for_task(&task_id);
        self.maybe_finish_run(&run);
        Ok(())
    }

    /// Adopt a frozen run under a new live control session.
    pub fn resume_control(&self, session: &SessionHandle, run: &RunId) -> Result<(), KernelError> {
        self.require_control(session, "resume_control")?;
        let result = self.resume_control_inner(session, run);
        self.audit(session, "resume_control", run.to_string(), &result);
        result
    }

    fn resume_control_inner(&self, session: &SessionHandle, run: &RunId) -> Result<(), KernelError> {
        let mut store = self.inner.store.lock().unwrap();
        let r = store.run_mut(run).ok_or_else(|| KernelError::NotFound(run.to_string()))?;
        if r.status.is_terminal() {
            return Err(KernelError::Forbidden(format!("run {run} is terminal")));
        }
        r.control_session = session.id.clone();
        r.frozen = false;
        store.persist()?;
        Ok(())
    }

    // ---------- approvals ----------

    /// Pending approvals visible to any session (they persist across observer
    /// disconnects — P0.3).
    pub fn list_pending_approvals(&self, _session: &SessionHandle) -> Vec<ApprovalRecord> {
        self.with_store(|s| {
            s.state
                .approvals
                .iter()
                .filter(|a| a.status.is_open())
                .cloned()
                .collect()
        })
    }

    /// Answer a pending approval. `grant_version` must match the record's
    /// current version; stale versions are rejected so revoked grants cannot
    /// be resurrected by late answers.
    ///
    /// Any live session may answer — the record is the authorization — and a
    /// refusal is audited exactly like an acceptance (§13.15).
    pub fn respond_approval(
        &self,
        session: &SessionHandle,
        approval: &ApprovalId,
        grant_version: u64,
        allow: bool,
    ) -> Result<(), KernelError> {
        let now = now_ms();
        let applied = self.with_store(|store| {
            let rec = store.approval(approval).ok_or(ApprovalError::NotFound(approval.clone()))?;
            approvals::check_answer(rec, grant_version, now)?;
            let decision = if allow { ApprovalDecision::Allow } else { ApprovalDecision::Deny };
            let status = if allow { ApprovalStatus::Granted } else { ApprovalStatus::Denied };
            let reply = match decision {
                ApprovalDecision::Allow => ApprovalReply::Granted,
                _ => ApprovalReply::Denied,
            };
            {
                let rec = store.approval_mut(approval).unwrap();
                rec.status = status;
                // Version stays: a second answer hits NotPending.
            }
            let sender = self.inner.approval_replies.lock().unwrap().remove(approval);
            store.persist()?;
            let appended = store.append_event(KernelEvent::ApprovalResolved {
                approval: approval.clone(),
                decision: format!("{decision:?}"),
            })?;
            Ok::<_, KernelError>((sender, reply, appended))
        });
        let result = applied.map(|(sender, reply, appended)| {
            if let Some(tx) = sender {
                let _ = tx.send(reply);
            }
            self.inner.bus.publish(&appended);
        });
        self.audit(session, "respond_approval", approval.to_string(), &result);
        result
    }

    /// Revoke an approval (P0.3): the record becomes `Invalidated`, its
    /// `grant_version` is bumped so any late answer is stale, a worker still
    /// waiting is released with `ApprovalReply::Cancelled`, and a scope-reuse
    /// match against it stops applying. Idempotent.
    pub fn revoke_approval(
        &self,
        session: &SessionHandle,
        approval: &ApprovalId,
        reason: &str,
    ) -> Result<(), KernelError> {
        self.require_control(session, "revoke_approval")?;
        let result = self.revoke_approval_inner(approval, reason);
        self.audit(session, "revoke_approval", approval.to_string(), &result);
        result
    }

    fn revoke_approval_inner(&self, approval: &ApprovalId, reason: &str) -> Result<(), KernelError> {
        let appended = {
            let mut store = self.inner.store.lock().unwrap();
            let status = store
                .approval(approval)
                .map(|a| a.status)
                .ok_or_else(|| KernelError::Approval(ApprovalError::NotFound(approval.clone())))?;
            if status == ApprovalStatus::Invalidated {
                return Ok(());
            }
            {
                let rec = store.approval_mut(approval).unwrap();
                rec.status = ApprovalStatus::Invalidated;
                rec.grant_version += 1;
            }
            if let Some(tx) = self.inner.approval_replies.lock().unwrap().remove(approval) {
                let _ = tx.send(ApprovalReply::Cancelled);
            }
            let appended = store.append_event(KernelEvent::ApprovalInvalidated {
                approval: approval.clone(),
                reason: reason.to_string(),
            })?;
            store.persist()?;
            appended
        };
        self.inner.bus.publish(&appended);
        Ok(())
    }

    // ---------- legacy AllowPlan migration (P0.3) ----------

    /// Migrate one legacy `AllowPlan` approval into the authorization model.
    ///
    /// The result is a **question**, never a grant: the record lands in
    /// `ScopeUnconfirmed`, and a task that references it cannot be dispatched
    /// until [`Kernel::confirm_legacy_grant_scope`] records a user answer.
    /// History is used only to bound what the re-confirmation may ask for
    /// ([`approvals::legacy_baseline_scope`]) — it never authorizes anything by
    /// itself and never widens what was recorded.
    ///
    /// This is the kernel-side entry point the chat integration will call; it
    /// carries no chat-specific knowledge.
    pub fn migrate_legacy_plan_grant(
        &self,
        session: &SessionHandle,
        legacy: LegacyPlanGrant,
        key: IdempotencyKey,
    ) -> Result<LegacyGrantId, KernelError> {
        self.require_control(session, "migrate_legacy_plan_grant")?;
        self.require_live("migrate_legacy_plan_grant")?;
        if let Some((target, _)) = self.with_store(|s| s.idem_lookup(&key)) {
            let detail = match target {
                IdemTarget::LegacyGrant(id) => {
                    let plan = self.with_store(|s| s.legacy_grant(&id).map(|g| g.plan_id.clone()));
                    match plan {
                        Some(p) if p == legacy.plan_id => return Ok(id),
                        Some(p) => format!("grant {id} was migrated from plan {p}, not {}", legacy.plan_id),
                        None => return Err(KernelError::NotFound(format!("legacy plan grant {id}"))),
                    }
                }
                other => format!("key already bound to {other:?}"),
            };
            return Err(KernelError::IdempotencyConflict { key: key.to_string(), detail });
        }
        let id = LegacyGrantId::new();
        let baseline = approvals::legacy_baseline_scope(&legacy);
        let summary = scope_summary(&baseline);
        {
            let mut store = self.inner.store.lock().unwrap();
            store.state.legacy_grants.push(LegacyGrantRecord {
                id: id.clone(),
                plan_id: legacy.plan_id.clone(),
                workspace: legacy.workspace.clone(),
                legacy_approved_at_ms: legacy.approved_at_ms,
                baseline_scope: baseline,
                status: LegacyGrantStatus::ScopeUnconfirmed,
                confirmed_scope: None,
                grant_version: 1,
                created_at_ms: now_ms(),
                confirmed_at_ms: None,
                consumed_by: None,
            });
            store.idem_insert(&key, IdemTarget::LegacyGrant(id.clone()), id.to_string());
            store.persist()?;
        }
        self.emit(KernelEvent::LegacyGrantMigrated {
            grant: id.clone(),
            plan_id: legacy.plan_id,
            scope_summary: summary,
        })?;
        Ok(id)
    }

    /// Answer a migrated grant with the scope the user re-confirms.
    ///
    /// The scope must stay within the migrated baseline: a re-confirmation may
    /// narrow what history recorded, never grow it. Any live session may answer
    /// — the record plus its `grant_version` is the authorization, exactly as
    /// for a pending approval.
    pub fn confirm_legacy_grant_scope(
        &self,
        _session: &SessionHandle,
        grant: &LegacyGrantId,
        grant_version: u64,
        scope: ApprovalScope,
    ) -> Result<(), KernelError> {
        let summary = {
            let mut store = self.inner.store.lock().unwrap();
            let record = store
                .legacy_grant(grant)
                .cloned()
                .ok_or_else(|| KernelError::NotFound(format!("legacy plan grant {grant}")))?;
            if grant_version != record.grant_version {
                return Err(KernelError::LegacyGrantStale {
                    grant: grant.clone(),
                    expected: record.grant_version,
                    got: grant_version,
                });
            }
            if record.status != LegacyGrantStatus::ScopeUnconfirmed {
                return Err(KernelError::LegacyGrantState {
                    grant: grant.clone(),
                    status: record.status,
                });
            }
            if let Some(detail) = approvals::scope_widening(&scope, &record.baseline_scope) {
                return Err(KernelError::LegacyGrantWidensScope {
                    grant: grant.clone(),
                    detail,
                });
            }
            let summary = scope_summary(&scope);
            let record = store.legacy_grant_mut(grant).unwrap();
            record.status = LegacyGrantStatus::Confirmed;
            record.confirmed_scope = Some(scope);
            record.confirmed_at_ms = Some(now_ms());
            store.persist()?;
            summary
        };
        self.emit(KernelEvent::LegacyGrantConfirmed {
            grant: grant.clone(),
            scope_summary: summary,
        })?;
        Ok(())
    }

    /// Refuse or revoke a migrated grant. Bumps `grant_version`, so a late
    /// confirmation carrying the old version is stale. Idempotent on an
    /// already-rejected record; a spent (`Consumed`) grant cannot be revoked
    /// — its authorization died with the attempt that consumed it.
    pub fn revoke_legacy_grant(
        &self,
        session: &SessionHandle,
        grant: &LegacyGrantId,
        reason: &str,
    ) -> Result<(), KernelError> {
        self.require_control(session, "revoke_legacy_grant")?;
        {
            let mut store = self.inner.store.lock().unwrap();
            let record = store
                .legacy_grant(grant)
                .cloned()
                .ok_or_else(|| KernelError::NotFound(format!("legacy plan grant {grant}")))?;
            if record.status == LegacyGrantStatus::Rejected {
                return Ok(());
            }
            if record.status == LegacyGrantStatus::Consumed {
                return Err(KernelError::LegacyGrantState {
                    grant: grant.clone(),
                    status: record.status,
                });
            }
            let record = store.legacy_grant_mut(grant).unwrap();
            record.status = LegacyGrantStatus::Rejected;
            record.grant_version += 1;
            store.persist()?;
        }
        self.emit(KernelEvent::LegacyGrantRejected {
            grant: grant.clone(),
            reason: reason.to_string(),
        })?;
        Ok(())
    }

    pub fn legacy_grant(&self, id: &LegacyGrantId) -> Option<LegacyGrantRecord> {
        self.with_store(|s| s.legacy_grant(id).cloned())
    }

    pub fn list_legacy_grants(&self) -> Vec<LegacyGrantRecord> {
        self.with_store(|s| s.state.legacy_grants.clone())
    }

    // ---------- queries ----------

    pub fn run(&self, id: &RunId) -> Option<RunRecord> {
        self.with_store(|s| s.run(id).cloned())
    }
    pub fn task(&self, id: &TaskId) -> Option<TaskRecord> {
        self.with_store(|s| s.task(id).cloned())
    }
    /// Dispatch attempt lookup (the `dispatch` command is `dispatch_task`-free:
    /// it is `Kernel::dispatch`; this getter is `get_dispatch`).
    pub fn get_dispatch(&self, id: &DispatchId) -> Option<DispatchRecord> {
        self.with_store(|s| s.dispatch(id).cloned())
    }
    pub fn worker(&self, id: &WorkerId) -> Option<WorkerRecord> {
        self.with_store(|s| s.worker(id).cloned())
    }
    pub fn approval(&self, id: &ApprovalId) -> Option<ApprovalRecord> {
        self.with_store(|s| s.approval(id).cloned())
    }

    /// Dispatches awaiting human review (unknown execution — P0.2).
    pub fn pending_reviews(&self) -> Vec<DispatchRecord> {
        self.with_store(|s| {
            s.state
                .dispatches
                .iter()
                .filter(|d| d.status == DispatchStatus::NeedsReview)
                .cloned()
                .collect()
        })
    }

    // ---------- worktrees (FEAT#55 §6 phase 3) ----------

    /// Look up a worktree record by id. Records survive reclamation so the
    /// path -> task/branch/base mapping remains auditable.
    pub fn worktree(&self, id: &WorktreeId) -> Option<WorktreeRecord> {
        self.with_store(|s| s.worktree(id).cloned())
    }

    pub fn worktrees(&self) -> Vec<WorktreeRecord> {
        self.with_store(|s| s.state.worktrees.clone())
    }

    pub fn worktrees_of_task(&self, task: &TaskId) -> Vec<WorktreeRecord> {
        self.with_store(|s| {
            s.state
                .worktrees
                .iter()
                .filter(|w| &w.task == task)
                .cloned()
                .collect()
        })
    }

    fn worktree_root(&self) -> PathBuf {
        self.inner.dir.join("worktrees")
    }

    fn active_workers_snapshot(&self) -> Vec<WorkerRecord> {
        self.with_store(|s| {
            s.state
                .workers
                .iter()
                .filter(|w| w.status != WorkerStatus::Exited)
                .filter(|w| s.dispatch(&w.dispatch).is_some())
                .cloned()
                .collect()
        })
    }

    /// A task's worktree may be released once the task can no longer run an
    /// attempt on it and every worker it ever spawned is proven exited.
    /// Retryable failures and unreviewed attempts keep their worktree.
    fn task_worktree_release_ready(store: &Store, task_id: &TaskId) -> bool {
        let Some(task) = store.task(task_id) else {
            return false;
        };
        let terminal_for_release = match task.status {
            TaskStatus::Settled | TaskStatus::Cancelled => true,
            TaskStatus::Failed => !task.retryable(),
            _ => false,
        };
        if !terminal_for_release {
            return false;
        }
        store.dispatches_of_task(task_id).iter().all(|d| {
            store
                .worker(&d.worker)
                .map(|w| w.status == WorkerStatus::Exited)
                .unwrap_or(true)
        })
    }

    /// Explicit controlled allocation of an isolated worktree for `task_id`.
    /// Idempotent while a worktree is already active for the task.
    pub fn allocate_worktree(
        &self,
        session: &SessionHandle,
        task_id: &TaskId,
    ) -> Result<WorktreeRecord, KernelError> {
        let result: Result<WorktreeRecord, KernelError> = (|| {
            if session.kind != SessionKind::Control {
                return Err(KernelError::NeedsControl("allocate_worktree".into()));
            }
            self.require_live("allocate_worktree")?;
            let (spec, run_id, legacy_prefix) = self.with_store(|s| {
                let task = s
                    .task(task_id)
                    .ok_or_else(|| KernelError::NotFound(format!("task {task_id}")))?;
                let allowed = matches!(
                    task.status,
                    TaskStatus::Pending | TaskStatus::Ready | TaskStatus::Blocked
                ) || task.retryable();
                if !allowed {
                    return Err(KernelError::BadTaskState {
                        task: task_id.clone(),
                        status: task.status,
                    });
                }
                let run_id = task.run.clone();
                let legacy_prefix = match &task.spec.legacy_grant {
                    Some(gid) => {
                        let grant = s.legacy_grant(gid).ok_or_else(|| {
                            KernelError::NotFound(format!("legacy plan grant {gid}"))
                        })?;
                        grant
                            .confirmed_scope
                            .as_ref()
                            .and_then(|scope| scope.path_prefix.clone())
                            .map(|prefix| normalize_dir(&prefix))
                    }
                    None => None,
                };
                Ok((task.spec.clone(), run_id, legacy_prefix))
            })?;
            let active = self.active_workers_snapshot();
            let ro_isolated = {
                let factories = self.inner.factories.lock().unwrap();
                factories
                    .get(&spec.agent_factory)
                    .map(|f| f.capabilities().workspace_constraint)
                    .unwrap_or(false)
            };
            self.allocate_worktree_with_ops(
                task_id,
                &run_id,
                &spec,
                legacy_prefix.as_deref(),
                Some((&active, ro_isolated)),
            )
        })();
        self.audit(session, "allocate_worktree", task_id.to_string(), &result);
        result
    }

    /// Explicit controlled reclamation of a worktree. Clean worktrees are
    /// removed with their kernel branch; worktrees carrying uncommitted or
    /// unmerged work are retained with a reason. Reclaiming an already
    /// reclaimed worktree is an idempotent no-op.
    pub fn reclaim_worktree(
        &self,
        session: &SessionHandle,
        worktree: &WorktreeId,
    ) -> Result<WorktreeRecord, KernelError> {
        let result: Result<WorktreeRecord, KernelError> = (|| {
            if session.kind != SessionKind::Control {
                return Err(KernelError::NeedsControl("reclaim_worktree".into()));
            }
            self.require_live("reclaim_worktree")?;
            let _ops = self.inner.worktree_ops.lock().unwrap();
            let record = self
                .with_store(|s| s.worktree(worktree).cloned())
                .ok_or_else(|| KernelError::NotFound(format!("worktree {worktree}")))?;
            if record.status == WorktreeStatus::Reclaimed {
                return Ok(record);
            }
            let task_status = self.with_store(|s| s.task(&record.task).map(|t| t.status));
            if matches!(
                task_status,
                Some(TaskStatus::InProgress) | Some(TaskStatus::NeedsReview)
            ) {
                return Err(KernelError::WorktreeInUse { worktree: worktree.clone() });
            }
            self.run_cleanup_locked(&record)
        })();
        self.audit(session, "reclaim_worktree", worktree.to_string(), &result);
        result
    }

    /// Allocate (or reuse) the active worktree of a task. Serialized by
    /// `worktree_ops`; git commands run without the store lock held.
    fn allocate_worktree_with_ops(
        &self,
        task_id: &TaskId,
        run_id: &RunId,
        spec: &TaskSpec,
        legacy_prefix: Option<&Path>,
        admission: Option<(&[WorkerRecord], bool)>,
    ) -> Result<WorktreeRecord, KernelError> {
        let _ops = self.inner.worktree_ops.lock().unwrap();
        if let Some(existing) = self.with_store(|s| s.active_worktree_of_task(task_id).cloned()) {
            return Ok(existing);
        }
        let ctx = worktree::inspect_source(&spec.workdir)
            .map_err(|reason| KernelError::WorktreeUnavailable { reason })?;
        let id = WorktreeId::new();
        let root = self.worktree_root();
        let plan = worktree::plan(&ctx, &root, id.clone())
            .map_err(|reason| KernelError::WorktreeUnavailable { reason })?;
        if let Some(prefix) = legacy_prefix {
            let prefix = normalize_dir(prefix);
            if !plan.workdir.starts_with(&prefix) {
                return Err(KernelError::WorktreeUnavailable {
                    reason: format!(
                        "worktree workdir {} is outside the confirmed legacy scope {}",
                        plan.workdir.display(),
                        prefix.display()
                    ),
                });
            }
        }
        if let Some((active, ro_isolated)) = admission {
            if let Err(AdmissionError::Conflict { holders }) = check_admission(
                active,
                &plan.workdir,
                spec.read_only,
                ro_isolated,
                self.inner.config.dir_policy,
            ) {
                return Err(KernelError::WorktreeUnavailable {
                    reason: format!(
                        "worktree workdir {} conflicts with holders {holders:?}",
                        plan.workdir.display()
                    ),
                });
            }
        }
        let created = worktree::create_planned(&ctx, &root, &plan)
            .map_err(|reason| KernelError::WorktreeUnavailable { reason })?;
        let record = WorktreeRecord {
            id: id.clone(),
            task: task_id.clone(),
            run: run_id.clone(),
            repo_root: ctx.repo_root.clone(),
            source_workdir: ctx.source_workdir.clone(),
            path: created.path.clone(),
            workdir: created.workdir.clone(),
            branch: created.branch.clone(),
            base_commit: created.base_commit.clone(),
            status: WorktreeStatus::Active,
            retained_reason: None,
            created_at_ms: now_ms(),
            released_at_ms: None,
        };
        let persisted = self.with_store(|s| {
            s.state.worktrees.push(record.clone());
            s.persist()
        });
        if let Err(error) = persisted {
            let _ = worktree::cleanup(&root, &record);
            return Err(KernelError::Store(error));
        }
        self.emit(KernelEvent::WorktreeAllocated {
            worktree: id,
            task: task_id.clone(),
            run: run_id.clone(),
            path: created.path.to_string_lossy().into_owned(),
            branch: created.branch,
        })?;
        Ok(record)
    }

    /// Release every active worktree of a task once it is safely reclaimable.
    /// Auto reclaim never fails a task transition; a cleanup error leaves the
    /// record Active for a later attempt or explicit reclaim.
    fn maybe_release_worktrees_for_task(&self, task_id: &TaskId) {
        if !self.with_store(|s| Self::task_worktree_release_ready(s, task_id)) {
            return;
        }
        let _ops = self.inner.worktree_ops.lock().unwrap();
        let active: Vec<WorktreeRecord> = self.with_store(|s| {
            s.state
                .worktrees
                .iter()
                .filter(|w| &w.task == task_id && w.status == WorktreeStatus::Active)
                .cloned()
                .collect()
        });
        for record in active {
            if !self.with_store(|s| Self::task_worktree_release_ready(s, task_id)) {
                break;
            }
            let _ = self.run_cleanup_locked(&record);
        }
    }

    /// Reclaimed records whose branch reappeared after the cleanup CAS delete
    /// (a surviving in-flight writer): a base-only orphan is removed with the
    /// same expected-tip CAS; a branch carrying unmerged work is kept and
    /// surfaced as Retained with a reason and a `WorktreeReleased` event.
    fn reconcile_reclaimed_worktree_branches(&self) {
        let reclaimed: Vec<WorktreeRecord> = self.with_store(|s| {
            s.state
                .worktrees
                .iter()
                .filter(|w| w.status == WorktreeStatus::Reclaimed)
                .cloned()
                .collect()
        });
        if reclaimed.is_empty() {
            return;
        }
        let root = self.worktree_root();
        let _ops = self.inner.worktree_ops.lock().unwrap();
        for record in reclaimed {
            let outcome = match worktree::reconcile_reclaimed_branch(&root, &record) {
                Ok(outcome) => outcome,
                Err(_) => continue,
            };
            let worktree::ReclaimedBranchOutcome::Retained(reason) = outcome else {
                continue;
            };
            {
                let mut store = self.inner.store.lock().unwrap();
                let Some(entry) = store.worktree_mut(&record.id) else {
                    continue;
                };
                if entry.status != WorktreeStatus::Reclaimed {
                    continue;
                }
                entry.status = WorktreeStatus::Retained;
                entry.retained_reason = Some(reason.clone());
                entry.released_at_ms = Some(now_ms());
                if store.persist().is_err() {
                    continue;
                }
            }
            let _ = self.emit(KernelEvent::WorktreeReleased {
                worktree: record.id.clone(),
                task: record.task.clone(),
                reclaimed: false,
                reason: Some(reason),
            });
        }
    }

    /// Run the safety-checked cleanup and persist the resulting record.
    fn run_cleanup_locked(&self, record: &WorktreeRecord) -> Result<WorktreeRecord, KernelError> {
        let root = self.worktree_root();
        let outcome = worktree::cleanup(&root, record)
            .map_err(|reason| KernelError::WorktreeUnavailable { reason })?;
        let (status, reason) = match outcome {
            worktree::CleanupOutcome::Reclaimed => (WorktreeStatus::Reclaimed, None),
            worktree::CleanupOutcome::Retained(reason) => {
                (WorktreeStatus::Retained, Some(reason))
            }
        };
        if record.status == WorktreeStatus::Retained
            && status == WorktreeStatus::Retained
            && record.retained_reason == reason
        {
            return Ok(record.clone());
        }
        {
            let mut store = self.inner.store.lock().unwrap();
            let r = store
                .worktree_mut(&record.id)
                .ok_or_else(|| KernelError::NotFound(format!("worktree {}", record.id)))?;
            r.status = status;
            r.retained_reason = reason.clone();
            r.released_at_ms = Some(now_ms());
            store.persist()?;
        }
        let updated = self
            .with_store(|s| s.worktree(&record.id).cloned())
            .unwrap_or_else(|| record.clone());
        self.emit(KernelEvent::WorktreeReleased {
            worktree: record.id.clone(),
            task: record.task.clone(),
            reclaimed: status == WorktreeStatus::Reclaimed,
            reason,
        })?;
        Ok(updated)
    }

    // ---------- events ----------

    /// Cursor read over the durable log — the only lossless read path.
    pub fn events_since(&self, cursor: EventCursor) -> Vec<PersistedEvent> {
        self.with_store(|s| s.events_since(cursor))
    }

    pub fn latest_cursor(&self) -> EventCursor {
        self.with_store(|s| s.latest_cursor())
    }

    /// Best-effort live stream; slow consumers get `LiveItem::Gap`.
    pub fn subscribe(&self) -> EventReader {
        self.inner.bus.subscribe(self.inner.config.subscriber_capacity)
    }

    // ---------- shutdown ----------

    /// Normal stop (§1.3): refuse new work, put every live run into
    /// `Cancelling`, send the cancels, wait the configured grace (bounded),
    /// then record whatever stayed unconfirmed as `CancelUnconfirmed` /
    /// `NeedsReview` and persist before returning. Unconfirmed cancels remain
    /// visible for the next owner.
    pub fn shutdown(&self) {
        self.inner.shutdown.store(true, Ordering::SeqCst);
        let runs: Vec<RunId> = self.with_store(|s| {
            s.state
                .runs
                .iter()
                .filter(|r| !r.status.is_terminal())
                .map(|r| r.id.clone())
                .collect()
        });
        for run in runs {
            let _ = self.cancel_run_id(&run);
        }
        // Bounded wait: a worker that confirms its exit settles the cancel; the
        // grace is a ceiling, never an unbounded block on a stuck backend. The
        // set is every attempt still holding resources — including one whose
        // `spawn()` has not returned yet, whose cancel only lands afterwards.
        let deadline = Instant::now() + self.inner.config.cancel_grace;
        loop {
            let unconfirmed = self.with_store(|s| {
                s.state
                    .dispatches
                    .iter()
                    .filter(|d| d.status.holds_resources() && !d.status.is_terminal())
                    .map(|d| d.id.clone())
                    .collect::<Vec<_>>()
            });
            if unconfirmed.is_empty() || Instant::now() >= deadline {
                for id in unconfirmed {
                    self.converge_unconfirmed(&id, true);
                }
                break;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        self.with_store(|s| s.persist()).ok();
    }

    // ================= phase 2: dependencies, queue, retry =================

    /// Re-evaluate one task's dependencies. Only a task that is still waiting
    /// moves: `Pending`, or `Blocked` for a dependency reason. A task parked by
    /// a directory conflict keeps that reason until admission frees it.
    fn refresh_dependencies_of(&self, task: &TaskId) {
        let Some((deps, status, reason)) = self.with_store(|s| {
            s.task(task)
                .map(|t| (t.sched.deps.clone(), t.status, t.block_reason.clone()))
        }) else {
            return;
        };
        if deps.is_empty() {
            return;
        }
        let waits_on_deps = status == TaskStatus::Pending
            || (status == TaskStatus::Blocked
                && reason
                    .as_deref()
                    .map(|r| r.starts_with(DEP_REASON_PREFIX))
                    .unwrap_or(false));
        if !waits_on_deps {
            return;
        }
        let verdict = self.with_store(|s| evaluate_deps(&deps, |dep| s.task(dep).map(|t| t.status)));
        let (to, reason) = match verdict {
            DepVerdict::Ready => (TaskStatus::Ready, None),
            DepVerdict::Waiting => (TaskStatus::Pending, None),
            DepVerdict::Failed { dep, status } => (
                TaskStatus::Blocked,
                Some(format!("{DEP_REASON_PREFIX} task {dep} is {status:?}")),
            ),
            DepVerdict::Unknown { dep } => (
                TaskStatus::Blocked,
                Some(format!("{DEP_REASON_PREFIX} unknown task {dep}")),
            ),
        };
        self.move_task(task, to, reason);
    }

    /// Move a task under the store lock; only a status that actually changed is
    /// announced, so the event log never contradicts the snapshot.
    fn move_task(&self, task: &TaskId, to: TaskStatus, reason: Option<String>) -> bool {
        let moved = {
            let mut store = self.inner.store.lock().unwrap();
            let Some(from) = store.task(task).map(|t| t.status) else {
                return false;
            };
            if from == to {
                return false;
            }
            let Ok(next) = from.transition(to) else {
                return false;
            };
            if let Some(record) = store.task_mut(task) {
                record.status = next;
                record.block_reason = reason.clone();
            }
            store.persist().ok();
            Some((from, next))
        };
        let Some((from, next)) = moved else {
            return false;
        };
        self.emit_task_transition(task, from, next).ok();
        if next == TaskStatus::Blocked {
            if let Some(reason) = reason {
                self.emit(KernelEvent::DependencyBlocked { task: task.clone(), reason }).ok();
            }
        }
        true
    }

    /// Re-check tasks parked by a shared-directory conflict. Called whenever a
    /// worker releases its directory and before scheduling, so a blocked task
    /// is retried by the rules instead of by array order.
    fn refresh_dir_blocked(&self, run: &RunId) -> usize {
        let parked: Vec<(TaskId, TaskSpec)> = self.with_store(|s| {
            s.tasks_of_run(run)
                .into_iter()
                .filter(|t| {
                    t.status == TaskStatus::Blocked
                        && t.block_reason
                            .as_deref()
                            .map(|r| r.starts_with(DIR_REASON_PREFIX))
                            .unwrap_or(false)
                })
                .map(|t| (t.id, t.spec))
                .collect()
        });
        let mut moved = 0;
        for (task, spec) in parked {
            let active: Vec<WorkerRecord> = self.with_store(|s| {
                s.state
                    .workers
                    .iter()
                    .filter(|w| w.status != WorkerStatus::Exited)
                    .filter(|w| s.dispatch(&w.dispatch).is_some())
                    .cloned()
                    .collect()
            });
            let ro_isolated = {
                let factories = self.inner.factories.lock().unwrap();
                factories
                    .get(&spec.agent_factory)
                    .map(|f| f.capabilities().workspace_constraint)
                    .unwrap_or(false)
            };
            // A directory conflict never overrides an unmet dependency: the
            // dependency rule is re-applied before the task is freed.
            let deps_ready = self.with_store(|s| {
                let deps = s.task(&task).map(|t| t.sched.deps.clone()).unwrap_or_default();
                matches!(
                    evaluate_deps(&deps, |dep| s.task(dep).map(|t| t.status)),
                    DepVerdict::Ready
                )
            });
            let effective = self
                .with_store(|s| s.active_worktree_of_task(&task).map(|w| w.workdir.clone()))
                .unwrap_or_else(|| spec.workdir.clone());
            if deps_ready
                && check_admission(
                    &active,
                    &effective,
                    spec.read_only,
                    ro_isolated,
                    self.inner.config.dir_policy,
                )
                .is_ok()
                && self.move_task(&task, TaskStatus::Ready, None)
            {
                moved += 1;
            }
        }
        moved
    }

    /// Re-evaluate every blocked/pending task of a run: dependencies first,
    /// then directory admission. Returns how many tasks became `Ready`.
    fn refresh_blocked(&self, run: &RunId) -> usize {
        let tasks: Vec<TaskId> = self.with_store(|s| s.tasks_of_run(run).into_iter().map(|t| t.id).collect());
        let mut moved = 0;
        for task in tasks {
            let before = self.with_store(|s| s.task(&task).map(|t| t.status));
            self.refresh_dependencies_of(&task);
            let after = self.with_store(|s| s.task(&task).map(|t| t.status));
            if before != Some(TaskStatus::Ready) && after == Some(TaskStatus::Ready) {
                moved += 1;
            }
        }
        moved + self.refresh_dir_blocked(run)
    }

    /// Public retry of the blocked/pending evaluation. It changes no work by
    /// itself: it only re-applies the dependency and admission rules.
    pub fn requeue_blocked(&self, session: &SessionHandle, run: &RunId) -> Result<usize, KernelError> {
        self.require_run_owner(session, run)?;
        let moved = self.refresh_blocked(run);
        self.audit(session, "requeue_blocked", run.to_string(), &Ok::<_, KernelError>(moved));
        Ok(moved)
    }

    /// Admit every eligible task of a run under the explicit queue rule:
    /// fairness promotion, then class rank, then priority, then enqueue order.
    /// A refused candidate is reported and the next one is still considered —
    /// one blocked task never hides the rest of the queue.
    pub fn schedule_run(&self, session: &SessionHandle, run: &RunId) -> Result<ScheduleReport, KernelError> {
        let result = self.schedule_run_inner(session, run);
        self.audit(session, "schedule_run", run.to_string(), &result);
        result
    }

    fn schedule_run_inner(&self, session: &SessionHandle, run: &RunId) -> Result<ScheduleReport, KernelError> {
        self.require_control(session, "schedule_run")?;
        self.require_live("schedule_run")?;
        self.require_run_owner(session, run)?;
        let status = self
            .with_store(|s| s.run(run).map(|r| r.status))
            .ok_or_else(|| KernelError::NotFound(run.to_string()))?;
        if status != RunStatus::Active {
            return Err(KernelError::RunNotActive { run: run.clone(), status });
        }
        self.refresh_blocked(run);
        let candidates: Vec<Candidate> = self.with_store(|s| {
            s.tasks_of_run(run)
                .into_iter()
                .filter(|t| t.dispatchable())
                .map(|t| Candidate {
                    task: t.id.clone(),
                    class: t.sched.class,
                    priority: t.sched.priority,
                    enqueue_seq: t.enqueue_seq,
                    enqueued_at_ms: t.created_at_ms,
                })
                .collect()
        });
        let ordered = order_candidates(&candidates, now_ms(), self.inner.limits.fairness_window_ms);
        let mut started = Vec::new();
        let mut skipped = Vec::new();
        let mut pending: Vec<(TaskId, PlannedDispatch)> = Vec::new();
        for candidate in ordered {
            // The key is derived from the task and the attempt it is about to
            // start: scheduling twice replays instead of double-dispatching.
            let attempt = self
                .with_store(|s| s.task(&candidate.task).map(|t| t.attempts + 1))
                .unwrap_or(1);
            let key = IdempotencyKey::new(format!("sched:{}:{attempt}", candidate.task));
            match self.plan_dispatch(session, &candidate.task, key) {
                Ok(DispatchPlan::Replay(id)) => started.push(id),
                Ok(DispatchPlan::Start(planned)) => {
                    pending.push((candidate.task, planned));
                }
                Err(error) => skipped.push((candidate.task, error)),
            }
        }
        // Every intent is durable before the first backend worker exists.
        for (task, planned) in pending {
            let id = planned.dispatch.clone();
            match self.start_dispatch(planned) {
                Ok(()) => started.push(id),
                Err(error) => skipped.push((task, error)),
            }
        }
        Ok(ScheduleReport { started, skipped })
    }

    /// Reopen a failed task for one more attempt under a NEW DispatchId. The
    /// old attempt's late events cannot settle it: settlement is by dispatch id.
    pub fn retry_task(
        &self,
        session: &SessionHandle,
        task: &TaskId,
        key: IdempotencyKey,
    ) -> Result<DispatchId, KernelError> {
        let result = self.retry_task_inner(session, task, key);
        self.audit(session, "retry_task", task.to_string(), &result);
        result
    }

    fn retry_task_inner(
        &self,
        session: &SessionHandle,
        task: &TaskId,
        key: IdempotencyKey,
    ) -> Result<DispatchId, KernelError> {
        self.require_control(session, "retry_task")?;
        self.require_live("retry_task")?;
        let (run, status, attempts, max_attempts) = self
            .with_store(|s| {
                s.task(task)
                    .map(|t| (t.run.clone(), t.status, t.attempts, t.sched.max_attempts))
            })
            .ok_or_else(|| KernelError::NotFound(task.to_string()))?;
        self.require_run_owner(session, &run)?;
        if status != TaskStatus::Failed || attempts >= max_attempts {
            return Err(KernelError::NotRetryable {
                task: task.clone(),
                status,
                attempts,
                max_attempts,
            });
        }
        let run_status = self
            .with_store(|s| s.run(&run).map(|r| r.status))
            .ok_or_else(|| KernelError::NotFound(run.to_string()))?;
        if run_status != RunStatus::Active {
            return Err(KernelError::RunNotActive { run: run.clone(), status: run_status });
        }
        if self
            .with_store(|s| s.dispatches_of_run(&run))
            .iter()
            .any(|d| d.status == DispatchStatus::NeedsReview)
        {
            return Err(KernelError::BlockedByReview { run: run.clone() });
        }
        {
            let mut store = self.inner.store.lock().unwrap();
            let Some(record) = store.task(task) else {
                return Err(KernelError::NotFound(task.to_string()));
            };
            let from = record.status;
            let next = from.transition(TaskStatus::Ready)?;
            if let Some(record) = store.task_mut(task) {
                record.status = next;
                record.result = None;
                record.block_reason = None;
            }
            store.persist()?;
            drop(store);
            self.emit_task_transition(task, from, next).ok();
            self.emit(KernelEvent::TaskRetryRequested {
                task: task.clone(),
                attempt: attempts + 1,
            })
            .ok();
        }
        self.dispatch(session, task, key)
    }

    // ================= phase 2: mailbox =================

    /// Persist a message. Identity is bound to the calling session: the run's
    /// control session addresses its own run, an observer command may address
    /// an existing run explicitly (operator role) but never creates work.
    ///
    /// A run that is no longer `Active` takes no message at all: a late
    /// instruction must not resume a cancelled run (issue §4).
    pub fn send_message(
        &self,
        session: &SessionHandle,
        draft: MessageDraft,
        key: IdempotencyKey,
    ) -> Result<MessageId, KernelError> {
        let target = format!("{} -> {}", draft.run, recipient_label(&draft.recipient));
        let result = self.send_message_inner(session, draft, key);
        self.audit(session, "send_message", target, &result);
        result
    }

    fn send_message_inner(
        &self,
        session: &SessionHandle,
        draft: MessageDraft,
        key: IdempotencyKey,
    ) -> Result<MessageId, KernelError> {
        self.require_live("send_message")?;
        let run = draft.run.clone();
        self.require_run_owner(session, &run)?;
        let body = cap_body(draft.body.clone());
        if let Some((target, _)) = self.with_store(|s| s.idem_lookup(&key)) {
            return match target {
                IdemTarget::Message(id) => {
                    let existing = self.with_store(|s| {
                        s.message(&id)
                            .map(|m| (m.run.clone(), m.recipient.clone(), m.kind, m.body.clone()))
                    });
                    match existing {
                        Some((r, recipient, kind, existing_body))
                            if r == run
                                && recipient == draft.recipient
                                && kind == draft.kind
                                && existing_body == body =>
                        {
                            Ok(id)
                        }
                        Some(_) => Err(KernelError::IdempotencyConflict {
                            key: key.to_string(),
                            detail: "key already bound to a different message".into(),
                        }),
                        None => Err(KernelError::NotFound(format!("message {id}"))),
                    }
                }
                other => Err(KernelError::IdempotencyConflict {
                    key: key.to_string(),
                    detail: format!("key already bound to {other:?}"),
                }),
            };
        }
        if let Recipient::Dispatch { dispatch } = &draft.recipient {
            let status = self
                .with_store(|s| s.dispatch(dispatch).map(|d| (d.task.clone(), d.status)))
                .ok_or_else(|| KernelError::NotFound(format!("dispatch {dispatch}")))?;
            let belongs = self
                .with_store(|s| s.task(&status.0).map(|t| t.run.clone()))
                .map(|r| r == run)
                .unwrap_or(false);
            if !belongs {
                return Err(KernelError::Forbidden(format!(
                    "dispatch {dispatch} does not belong to run {run}"
                )));
            }
            if !status.1.is_executable() {
                return Err(KernelError::RecipientUnavailable {
                    detail: format!("dispatch {dispatch} is {:?}", status.1),
                });
            }
        }
        let role = if session.kind == SessionKind::Observer {
            SenderRole::Operator
        } else {
            SenderRole::Coordinator
        };
        let mut record = MessageRecord::new(
            run.clone(),
            draft.recipient.clone(),
            draft.kind,
            body,
            MessageSender::session(role, &session.id),
            now_ms(),
        );
        record.task = draft.task.clone();
        record.dispatch = draft
            .dispatch
            .clone()
            .or_else(|| draft.recipient.dispatch().cloned());
        record.question = draft.question.clone();
        let id = record.id.clone();
        let kind = record.kind;
        {
            let mut store = self.inner.store.lock().unwrap();
            // Re-read the run under THIS lock: a cancel that landed after the
            // check above must not be raced into a fresh instruction.
            let status = store
                .run(&run)
                .map(|r| r.status)
                .ok_or_else(|| KernelError::NotFound(run.to_string()))?;
            if status != RunStatus::Active {
                return Err(KernelError::RunNotActive { run: run.clone(), status });
            }
            store.state.messages.push(record);
            store.idem_insert(&key, IdemTarget::Message(id.clone()), id.to_string());
            store.persist()?;
        }
        self.emit(KernelEvent::MessageQueued {
            message: id.clone(),
            run,
            kind,
            recipient: recipient_label(&draft.recipient),
        })?;
        Ok(id)
    }

    /// Hand unprocessed messages to a reader (at-least-once). Messages already
    /// `Handled`/`Settled`/`Dropped` are deduped by their persisted record, so a
    /// repeated fetch — or a coordinator restart — never re-runs handled work.
    pub fn deliver_messages(
        &self,
        session: &SessionHandle,
        recipient: Recipient,
        limit: usize,
    ) -> Result<Vec<MessageRecord>, KernelError> {
        let result = self.deliver_messages_inner(session, &recipient, limit);
        self.audit(
            session,
            "deliver_messages",
            recipient_label(&recipient),
            &result,
        );
        result
    }

    fn deliver_messages_inner(
        &self,
        session: &SessionHandle,
        recipient: &Recipient,
        limit: usize,
    ) -> Result<Vec<MessageRecord>, KernelError> {
        self.require_live("deliver_messages")?;
        let run = match recipient {
            Recipient::Coordinator { run } => run.clone(),
            Recipient::Dispatch { dispatch } => self
                .with_store(|s| s.dispatch(dispatch).and_then(|d| s.task(&d.task)).map(|t| t.run.clone()))
                .ok_or_else(|| KernelError::NotFound(format!("dispatch {dispatch}")))?,
        };
        self.require_run_owner(session, &run)?;
        if limit == 0 {
            return Ok(Vec::new());
        }
        let mut candidates: Vec<MessageRecord> = self.with_store(|s| {
            let mut open: Vec<MessageRecord> = s
                .state
                .messages
                .iter()
                .filter(|m| &m.recipient == recipient && m.state.is_open())
                .cloned()
                .collect();
            open.sort_by(|a, b| {
                a.created_at_ms
                    .cmp(&b.created_at_ms)
                    .then(a.id.0.cmp(&b.id.0))
            });
            open.truncate(limit);
            open
        });
        let mut delivered = Vec::new();
        for mut message in candidates.drain(..) {
            // Set once a backend accepted the message. The record can already
            // be past `Delivered` by the time this thread takes the store
            // lock: a backend that acknowledges handling inside
            // `deliver_message` reaches the event pump before this ack does.
            let mut handed_to_backend = false;
            if let Recipient::Dispatch { dispatch } = recipient {
                // A late instruction to an attempt that can no longer run is
                // dropped, never delivered.
                let executable = self
                    .with_store(|s| s.dispatch(dispatch).map(|d| d.status.is_executable()))
                    .unwrap_or(false);
                if !executable {
                    self.drop_message(&message.id, "dispatch can no longer execute");
                    continue;
                }
                let handle = {
                    let handles = self.inner.handles.lock().unwrap();
                    handles.get(dispatch).map(|h| h.deliver_message(&message.id, &message.body))
                };
                match handle {
                    Some(Ok(())) => handed_to_backend = true,
                    Some(Err(detail)) => {
                        return Err(KernelError::DeliveryUnsupported {
                            dispatch: dispatch.clone(),
                            detail,
                        })
                    }
                    None => {
                        return Err(KernelError::DeliveryUnsupported {
                            dispatch: dispatch.clone(),
                            detail: "no live worker handle".into(),
                        })
                    }
                }
            }
            let acked = {
                let mut store = self.inner.store.lock().unwrap();
                let Some(record) = store.message_mut(&message.id) else {
                    continue;
                };
                if !record.state.is_open() && !handed_to_backend {
                    // Already finished and nothing was handed over: a handled
                    // message is deduped by its durable record, never redelivered.
                    None
                } else {
                    let now = now_ms();
                    let (changed, backfilled) = if record.state.is_open() {
                        (record.ack(MessageState::Delivered, now).unwrap_or(false), false)
                    } else {
                        // The backend recorded handling before this ack landed.
                        // Acks never walk backwards, so only the delivery
                        // timestamp the four-ack contract promises is filled in.
                        let missing = record.delivered_at_ms.is_none();
                        if missing {
                            record.delivered_at_ms = Some(now);
                        }
                        (false, missing)
                    };
                    record.delivery_attempts += 1;
                    let snapshot = record.clone();
                    store.persist().ok();
                    Some((changed || backfilled, snapshot))
                }
            };
            let Some((announce, snapshot)) = acked else {
                continue;
            };
            if announce {
                self.emit(KernelEvent::MessageDelivered {
                    message: snapshot.id.clone(),
                    attempts: snapshot.delivery_attempts,
                })
                .ok();
            }
            message = snapshot;
            if let Recipient::Dispatch { dispatch } = recipient {
                // An instruction or answer that reached a waiting attempt
                // resumes its turn (docs §13.6); anything else changes no state.
                if matches!(message.kind, MessageKind::Instruction | MessageKind::Answer) {
                    self.turn_resumed(dispatch);
                }
            }
            delivered.push(message);
        }
        Ok(delivered)
    }

    /// The reader claimed these messages. Separate from delivery and from
    /// handling: a claim is not a completion.
    pub fn ack_read(&self, session: &SessionHandle, messages: &[MessageId]) -> Result<usize, KernelError> {
        let result = self.ack_read_inner(session, messages);
        self.audit(
            session,
            "ack_read",
            messages
                .iter()
                .map(|m| m.to_string())
                .collect::<Vec<_>>()
                .join(","),
            &result,
        );
        result
    }

    fn ack_read_inner(&self, session: &SessionHandle, messages: &[MessageId]) -> Result<usize, KernelError> {
        let mut acked = Vec::new();
        for id in messages {
            let run = self
                .with_store(|s| s.message(id).map(|m| m.run.clone()))
                .ok_or_else(|| KernelError::NotFound(format!("message {id}")))?;
            self.require_run_owner(session, &run)?;
            let changed = {
                let mut store = self.inner.store.lock().unwrap();
                let Some(record) = store.message_mut(id) else {
                    return Err(KernelError::NotFound(format!("message {id}")));
                };
                if record.state == MessageState::Queued {
                    return Err(KernelError::MessageState {
                        message: id.clone(),
                        state: record.state,
                    });
                }
                let changed = record.ack(MessageState::Read, now_ms()).unwrap_or(false);
                if changed {
                    store.persist().ok();
                }
                changed
            };
            if changed {
                acked.push(id.clone());
            }
        }
        for id in &acked {
            self.emit(KernelEvent::MessageRead { message: id.clone() }).ok();
        }
        Ok(acked.len())
    }

    /// Processing finished and the handling record is durable. Idempotent: a
    /// repeated call on a handled message changes nothing.
    pub fn mark_handled(&self, session: &SessionHandle, message: &MessageId) -> Result<(), KernelError> {
        let result = self.mark_handled_inner(session, message);
        self.audit(session, "mark_handled", message.to_string(), &result);
        result
    }

    fn mark_handled_inner(&self, session: &SessionHandle, message: &MessageId) -> Result<(), KernelError> {
        let run = self
            .with_store(|s| s.message(message).map(|m| m.run.clone()))
            .ok_or_else(|| KernelError::NotFound(format!("message {message}")))?;
        self.require_run_owner(session, &run)?;
        let changed = {
            let mut store = self.inner.store.lock().unwrap();
            let Some(record) = store.message_mut(message) else {
                return Err(KernelError::NotFound(format!("message {message}")));
            };
            if record.state.is_terminal() {
                if record.state == MessageState::Dropped {
                    return Err(KernelError::MessageState {
                        message: message.clone(),
                        state: record.state,
                    });
                }
                // Already handled or settled: the dedup record says so.
                return Ok(());
            }
            let changed = record.ack(MessageState::Handled, now_ms()).unwrap_or(false);
            if changed {
                store.persist().ok();
            }
            changed
        };
        if changed {
            self.emit(KernelEvent::MessageHandled { message: message.clone() }).ok();
        }
        Ok(())
    }

    /// The effect a handled message carried is settled.
    pub fn settle_message(&self, session: &SessionHandle, message: &MessageId) -> Result<(), KernelError> {
        let result = self.settle_message_inner(session, message);
        self.audit(session, "settle_message", message.to_string(), &result);
        result
    }

    fn settle_message_inner(&self, session: &SessionHandle, message: &MessageId) -> Result<(), KernelError> {
        let run = self
            .with_store(|s| s.message(message).map(|m| m.run.clone()))
            .ok_or_else(|| KernelError::NotFound(format!("message {message}")))?;
        self.require_run_owner(session, &run)?;
        let changed = {
            let mut store = self.inner.store.lock().unwrap();
            let Some(record) = store.message_mut(message) else {
                return Err(KernelError::NotFound(format!("message {message}")));
            };
            if record.state == MessageState::Settled {
                return Ok(());
            }
            if record.state != MessageState::Handled {
                return Err(KernelError::MessageState {
                    message: message.clone(),
                    state: record.state,
                });
            }
            let changed = record.ack(MessageState::Settled, now_ms()).unwrap_or(false);
            if changed {
                store.persist().ok();
            }
            changed
        };
        if changed {
            self.emit(KernelEvent::MessageSettled { message: message.clone() }).ok();
        }
        Ok(())
    }

    /// Invalidate one open message; its effect can no longer happen.
    fn drop_message(&self, message: &MessageId, reason: &str) {
        let changed = {
            let mut store = self.inner.store.lock().unwrap();
            let Some(record) = store.message_mut(message) else {
                return;
            };
            if !record.state.is_open() {
                return;
            }
            record.dropped_reason = Some(reason.to_string());
            let changed = record.ack(MessageState::Dropped, now_ms()).unwrap_or(false);
            if changed {
                store.persist().ok();
            }
            changed
        };
        if changed {
            self.emit(KernelEvent::MessageDropped {
                message: message.clone(),
                reason: reason.to_string(),
            })
            .ok();
        }
    }

    /// Drop what an attempt that can no longer run must never act on: mail
    /// addressed TO it, and the coordinator-facing question it can no longer
    /// answer. A worker's own report to the coordinator survives — that is
    /// exactly what a restarted coordinator still has to read.
    fn drop_messages_for_dispatch(&self, dispatch: &DispatchId, reason: &str) {
        let ids: Vec<MessageId> = self.with_store(|s| {
            s.state
                .messages
                .iter()
                .filter(|m| {
                    m.state.is_open()
                        && (matches!(&m.recipient, Recipient::Dispatch { dispatch: d } if d == dispatch)
                            || (m.kind == MessageKind::Question
                                && m.dispatch.as_ref() == Some(dispatch)
                                // An answered question's mail is a record the
                                // coordinator may still have to handle; only a
                                // question that can no longer be answered dies
                                // with the attempt.
                                && m.question
                                    .as_ref()
                                    .map(|q| {
                                        s.question(q)
                                            .map(|r| r.status != QuestionStatus::Answered)
                                            .unwrap_or(true)
                                    })
                                    .unwrap_or(true)))
                })
                .map(|m| m.id.clone())
                .collect()
        });
        for id in ids {
            self.drop_message(&id, reason);
        }
    }

    /// Drop every open instruction/answer of a run that can no longer act.
    fn drop_actionable_messages_of_run(&self, run: &RunId, reason: &str) {
        let ids: Vec<MessageId> = self.with_store(|s| {
            s.state
                .messages
                .iter()
                .filter(|m| {
                    &m.run == run
                        && m.state.is_open()
                        && matches!(m.kind, MessageKind::Instruction | MessageKind::Answer)
                })
                .map(|m| m.id.clone())
                .collect()
        });
        for id in ids {
            self.drop_message(&id, reason);
        }
    }

    pub fn message(&self, id: &MessageId) -> Option<MessageRecord> {
        self.with_store(|s| s.message(id).cloned())
    }

    pub fn messages_of_run(&self, run: &RunId) -> Vec<MessageRecord> {
        self.with_store(|s| s.messages_of_run(run))
    }

    /// Every durable message in the data directory, in persistence order.
    /// Read-only: an entry point that lists mail across runs (CLI/MCP mailbox
    /// query) needs it, and filtering stays in the entry layer. Reads are not
    /// audited — §13.7 audits mutating entries only.
    pub fn all_messages(&self) -> Vec<MessageRecord> {
        self.with_store(|s| s.state.messages.clone())
    }

    /// Everything a recipient has not finished handling — the record a
    /// restarted coordinator re-reads.
    pub fn unprocessed_messages(&self, recipient: &Recipient) -> Vec<MessageRecord> {
        self.with_store(|s| s.unprocessed_messages(recipient))
    }

    /// Tell the coordinator there is unprocessed mail. Idempotent on `key`, and
    /// it dispatches nothing: a repeated wake cannot cause a second dispatch.
    /// A run that is no longer `Active` is never woken.
    pub fn wake_coordinator(
        &self,
        session: &SessionHandle,
        run: &RunId,
        reason: &str,
        key: IdempotencyKey,
    ) -> Result<Option<MessageId>, KernelError> {
        let result = self.wake_coordinator_inner(session, run, reason, key);
        self.audit(session, "wake_coordinator", run.to_string(), &result);
        result
    }

    fn wake_coordinator_inner(
        &self,
        session: &SessionHandle,
        run: &RunId,
        reason: &str,
        key: IdempotencyKey,
    ) -> Result<Option<MessageId>, KernelError> {
        self.require_run_owner(session, run)?;
        let status = self
            .with_store(|s| s.run(run).map(|r| r.status))
            .ok_or_else(|| KernelError::NotFound(run.to_string()))?;
        if status != RunStatus::Active {
            // The coordinator's run is cancelled or finished: no wake.
            return Ok(None);
        }
        if let Some((target, _)) = self.with_store(|s| s.idem_lookup(&key)) {
            return match target {
                IdemTarget::Message(id) => {
                    let same = self
                        .with_store(|s| s.message(&id).map(|m| m.run.clone() == *run && m.kind == MessageKind::Wake));
                    match same {
                        Some(true) => Ok(Some(id)),
                        Some(false) => Err(KernelError::IdempotencyConflict {
                            key: key.to_string(),
                            detail: "key already bound to a different message".into(),
                        }),
                        None => Err(KernelError::NotFound(format!("message {id}"))),
                    }
                }
                other => Err(KernelError::IdempotencyConflict {
                    key: key.to_string(),
                    detail: format!("key already bound to {other:?}"),
                }),
            };
        }
        let recipient = Recipient::Coordinator { run: run.clone() };
        let unprocessed = self.with_store(|s| s.unprocessed_messages(&recipient));
        if unprocessed.is_empty() {
            self.emit(KernelEvent::CoordinatorWoken { run: run.clone(), message: None }).ok();
            return Ok(None);
        }
        let mut record = MessageRecord::new(
            run.clone(),
            recipient,
            MessageKind::Wake,
            format!("{reason}: {} unprocessed message(s)", unprocessed.len()),
            MessageSender::kernel(),
            now_ms(),
        );
        let id = record.id.clone();
        {
            let mut store = self.inner.store.lock().unwrap();
            record.state = MessageState::Queued;
            store.state.messages.push(record);
            store.idem_insert(&key, IdemTarget::Message(id.clone()), id.to_string());
            store.persist()?;
        }
        self.emit(KernelEvent::MessageQueued {
            message: id.clone(),
            run: run.clone(),
            kind: MessageKind::Wake,
            recipient: recipient_label(&Recipient::Coordinator { run: run.clone() }),
        })?;
        self.emit(KernelEvent::CoordinatorWoken { run: run.clone(), message: Some(id.clone()) }).ok();
        Ok(Some(id))
    }

    /// Durable completion report for a settled attempt, written in the SAME
    /// transaction as the settlement, so a report can never describe a state
    /// that is not on disk. The report itself stays unprocessed: it is never
    /// marked handled/settled before the coordinator durably records that it
    /// read it, and a replayed settlement adds no second report.
    fn record_result_message(
        store: &mut Store,
        dispatch: &DispatchId,
        task: &TaskId,
        run: &RunId,
        outcome: &DispatchOutcome,
    ) -> Option<MessageId> {
        if store
            .state
            .messages
            .iter()
            .any(|m| m.dispatch.as_ref() == Some(dispatch) && m.kind == MessageKind::Result)
        {
            return None;
        }
        let body = match outcome {
            DispatchOutcome::Succeeded { output } => format!("succeeded: {output}"),
            DispatchOutcome::Failed { reason } => format!("failed: {reason}"),
        };
        let mut record = MessageRecord::new(
            run.clone(),
            Recipient::Coordinator { run: run.clone() },
            MessageKind::Result,
            body,
            MessageSender { role: SenderRole::Worker, session: None },
            now_ms(),
        );
        record.task = Some(task.clone());
        record.dispatch = Some(dispatch.clone());
        let id = record.id.clone();
        store.state.messages.push(record);
        Some(id)
    }

    /// A worker reported a durable message to its coordinator.
    fn record_worker_message(&self, dispatch: &DispatchId, kind: MessageKind, body: String) {
        let Some((task, run, status)) = self.with_store(|s| {
            s.dispatch(dispatch)
                .and_then(|d| s.task(&d.task).map(|t| (d.task.clone(), t.run.clone(), d.status)))
        }) else {
            return;
        };
        if !status.is_executable() {
            // A late status from an attempt that is over changes nothing.
            self.emit(KernelEvent::LateEventDropped { dispatch: dispatch.clone() }).ok();
            return;
        }
        let mut record = MessageRecord::new(
            run.clone(),
            Recipient::Coordinator { run: run.clone() },
            kind,
            body,
            MessageSender { role: SenderRole::Worker, session: None },
            now_ms(),
        );
        record.task = Some(task);
        record.dispatch = Some(dispatch.clone());
        let id = record.id.clone();
        {
            let mut store = self.inner.store.lock().unwrap();
            store.state.messages.push(record);
            store.persist().ok();
        }
        self.emit(KernelEvent::MessageQueued {
            message: id,
            run: run.clone(),
            kind,
            recipient: recipient_label(&Recipient::Coordinator { run }),
        })
        .ok();
    }

    /// The worker finished handling a message the kernel delivered to it.
    fn worker_handled_message(&self, dispatch: &DispatchId, message: &MessageId) {
        let changed = {
            let mut store = self.inner.store.lock().unwrap();
            let Some(record) = store.message_mut(message) else {
                return;
            };
            if record.dispatch.as_ref() != Some(dispatch) || !record.state.is_open() {
                return;
            }
            let changed = record.ack(MessageState::Handled, now_ms()).unwrap_or(false);
            if changed {
                store.persist().ok();
            }
            changed
        };
        if changed {
            self.emit(KernelEvent::MessageHandled { message: message.clone() }).ok();
        }
    }

    // ================= phase 2: questions =================

    /// Record a question on behalf of an attempt. The question is bound to its
    /// request id, its dispatch and a validity version; the coordinator sees it
    /// as a durable mailbox message.
    pub fn ask_question(
        &self,
        session: &SessionHandle,
        dispatch: &DispatchId,
        question: &str,
        ttl: Duration,
        key: IdempotencyKey,
    ) -> Result<QuestionId, KernelError> {
        let result = self.ask_question_inner(session, dispatch, question, ttl, key);
        self.audit(session, "ask_question", dispatch.to_string(), &result);
        result
    }

    fn ask_question_inner(
        &self,
        session: &SessionHandle,
        dispatch: &DispatchId,
        question: &str,
        ttl: Duration,
        key: IdempotencyKey,
    ) -> Result<QuestionId, KernelError> {
        self.require_live("ask_question")?;
        let (task, run, status) = self
            .with_store(|s| {
                s.dispatch(dispatch)
                    .and_then(|d| s.task(&d.task).map(|t| (d.task.clone(), t.run.clone(), d.status)))
            })
            .ok_or_else(|| KernelError::NotFound(format!("dispatch {dispatch}")))?;
        self.require_run_owner(session, &run)?;
        if !status.is_executable() {
            return Err(KernelError::Forbidden(format!(
                "dispatch {dispatch} is {status:?} and cannot ask"
            )));
        }
        if let Some((target, _)) = self.with_store(|s| s.idem_lookup(&key)) {
            return match target {
                IdemTarget::Question(id) => {
                    let same = self.with_store(|s| {
                        s.question(&id)
                            .map(|q| q.dispatch.as_ref() == Some(dispatch) && q.question == question)
                    });
                    match same {
                        Some(true) => Ok(id),
                        Some(false) => Err(KernelError::IdempotencyConflict {
                            key: key.to_string(),
                            detail: "key already bound to a different question".into(),
                        }),
                        None => Err(KernelError::NotFound(format!("question {id}"))),
                    }
                }
                other => Err(KernelError::IdempotencyConflict {
                    key: key.to_string(),
                    detail: format!("key already bound to {other:?}"),
                }),
            };
        }
        let now = now_ms();
        let ttl = ttl.min(self.inner.config.approval_ttl);
        let record = QuestionRecord {
            id: QuestionId::new(),
            run: run.clone(),
            task: Some(task.clone()),
            dispatch: Some(dispatch.clone()),
            question: questions::cap_text(question.to_string()),
            status: QuestionStatus::Open,
            version: 1,
            created_at_ms: now,
            expires_at_ms: now + ttl.as_millis() as u64,
            answer: None,
            answered_at_ms: None,
            requester_session: Some(session.id.clone()),
        };
        let id = record.id.clone();
        let message = self.persist_question(record, None, Some(key));
        self.emit(KernelEvent::QuestionAsked {
            question: id.clone(),
            dispatch: Some(dispatch.clone()),
        })
        .ok();
        if let Some(message) = message {
            self.emit(KernelEvent::MessageQueued {
                message,
                run: run.clone(),
                kind: MessageKind::Question,
                recipient: recipient_label(&Recipient::Coordinator { run }),
            })
            .ok();
        }
        Ok(id)
    }

    /// Persist the question and its coordinator-facing message in one
    /// transaction; register the worker resolver before anyone can answer.
    fn persist_question(
        &self,
        record: QuestionRecord,
        reply: Option<mpsc::Sender<QuestionReply>>,
        key: Option<IdempotencyKey>,
    ) -> Option<MessageId> {
        let id = record.id.clone();
        let run = record.run.clone();
        let dispatch = record.dispatch.clone();
        let mut message = MessageRecord::new(
            run.clone(),
            Recipient::Coordinator { run },
            MessageKind::Question,
            record.question.clone(),
            MessageSender { role: SenderRole::Worker, session: None },
            now_ms(),
        );
        message.dispatch = dispatch;
        message.question = Some(id.clone());
        let message_id = message.id.clone();
        {
            let mut store = self.inner.store.lock().unwrap();
            store.state.questions.push(record);
            store.state.messages.push(message);
            if let Some(key) = key {
                store.idem_insert(&key, IdemTarget::Question(id.clone()), id.to_string());
            }
            if let Some(reply) = reply {
                self.inner
                    .question_replies
                    .lock()
                    .unwrap()
                    .insert(id.clone(), reply);
            }
            store.persist().ok();
        }
        Some(message_id)
    }

    /// Worker-side question: the attempt is blocked until answered,
    /// invalidated or expired.
    fn register_question(
        &self,
        dispatch: &DispatchId,
        question: String,
        reply: mpsc::Sender<QuestionReply>,
        ttl: Duration,
    ) {
        let executable = self.with_store(|s| {
            s.dispatch(dispatch)
                .map(|d| d.status.is_executable())
                .unwrap_or(false)
        });
        if !executable {
            let _ = reply.send(QuestionReply::Cancelled);
            return;
        }
        let Some((task, run)) = self.with_store(|s| {
            s.dispatch(dispatch)
                .and_then(|d| s.task(&d.task).map(|t| (d.task.clone(), t.run.clone())))
        }) else {
            let _ = reply.send(QuestionReply::Cancelled);
            return;
        };
        let session = self.with_store(|s| s.run(&run).map(|r| r.control_session.clone()));
        let now = now_ms();
        let ttl = ttl.min(self.inner.config.approval_ttl);
        let record = QuestionRecord {
            id: QuestionId::new(),
            run: run.clone(),
            task: Some(task),
            dispatch: Some(dispatch.clone()),
            question: questions::cap_text(question),
            status: QuestionStatus::Open,
            version: 1,
            created_at_ms: now,
            expires_at_ms: now + ttl.as_millis() as u64,
            answer: None,
            answered_at_ms: None,
            requester_session: session,
        };
        let id = record.id.clone();
        let message = self.persist_question(record, Some(reply), None);
        self.emit(KernelEvent::QuestionAsked {
            question: id,
            dispatch: Some(dispatch.clone()),
        })
        .ok();
        if let Some(message) = message {
            self.emit(KernelEvent::MessageQueued {
                message,
                run: run.clone(),
                kind: MessageKind::Question,
                recipient: recipient_label(&Recipient::Coordinator { run }),
            })
            .ok();
        }
    }

    /// Answer an open question. The answer must carry the current version and
    /// its attempt must still be executable: an answer that arrives after a
    /// cancel is audited as late and dropped — it never resumes execution.
    pub fn answer_question(
        &self,
        session: &SessionHandle,
        question: &QuestionId,
        version: u64,
        answer: &str,
    ) -> Result<(), KernelError> {
        let result = self.answer_question_inner(session, question, version, answer);
        self.audit(session, "answer_question", question.to_string(), &result);
        result
    }

    fn answer_question_inner(
        &self,
        session: &SessionHandle,
        question: &QuestionId,
        version: u64,
        answer: &str,
    ) -> Result<(), KernelError> {
        let now = now_ms();
        // Validity, attempt state and the write are decided under ONE lock. A
        // second answer that raced in between must not also take effect: two
        // Answer messages to one attempt would make handling non-idempotent
        // (issue #55 §4).
        let outcome = {
            let mut store = self.inner.store.lock().unwrap();
            let Some(record) = store.question(question).cloned() else {
                return Err(KernelError::Question(QuestionError::NotFound(question.clone())));
            };
            if let Err(error) = questions::check_answer(&record, version, now) {
                Err(AnswerRefusal::Stale(error))
            } else {
                let dispatch_status = record
                    .dispatch
                    .as_ref()
                    .and_then(|d| store.dispatch(d).map(|x| x.status));
                let run_status = store.run(&record.run).map(|r| r.status);
                let attempt_ok = match (&record.dispatch, dispatch_status) {
                    (Some(_), Some(status)) => status.is_executable(),
                    (None, _) => true,
                    (Some(_), None) => false,
                };
                if !attempt_ok || run_status != Some(RunStatus::Active) {
                    Err(AnswerRefusal::NotAnswerable {
                        dispatch: record.dispatch.clone(),
                        status: dispatch_status,
                        run_status,
                    })
                } else {
                    let recipient = match &record.dispatch {
                        Some(dispatch) => Recipient::Dispatch { dispatch: dispatch.clone() },
                        None => Recipient::Coordinator { run: record.run.clone() },
                    };
                    let mut message = MessageRecord::new(
                        record.run.clone(),
                        recipient.clone(),
                        MessageKind::Answer,
                        answer.to_string(),
                        MessageSender::session(SenderRole::Coordinator, &session.id),
                        now,
                    );
                    message.task = record.task.clone();
                    message.dispatch = record.dispatch.clone();
                    message.question = Some(question.clone());
                    let message_id = message.id.clone();
                    if let Some(q) = store.question_mut(question) {
                        q.status = QuestionStatus::Answered;
                        q.answer = Some(answer.to_string());
                        q.answered_at_ms = Some(now);
                    }
                    store.state.messages.push(message);
                    match store.persist() {
                        Ok(()) => Ok((record, message_id, recipient)),
                        Err(error) => Err(AnswerRefusal::Failed(error.into())),
                    }
                }
            }
        };
        let (record, message_id, recipient) = match outcome {
            Ok(applied) => applied,
            Err(AnswerRefusal::Stale(error)) => {
                self.emit(KernelEvent::LateAnswerDropped {
                    question: question.clone(),
                    reason: error.to_string(),
                })
                .ok();
                return Err(error.into());
            }
            Err(AnswerRefusal::NotAnswerable { dispatch, status, run_status }) => {
                let reason = format!("attempt is {:?}, run is {:?}", status, run_status);
                self.invalidate_question(question, &reason);
                self.emit(KernelEvent::LateAnswerDropped {
                    question: question.clone(),
                    reason: reason.clone(),
                })
                .ok();
                return Err(KernelError::QuestionNotAnswerable {
                    question: question.clone(),
                    dispatch,
                    status,
                });
            }
            Err(AnswerRefusal::Failed(error)) => return Err(error),
        };
        self.emit(KernelEvent::QuestionAnswered {
            question: question.clone(),
            dispatch: record.dispatch.clone(),
        })?;
        self.emit(KernelEvent::MessageQueued {
            message: message_id.clone(),
            run: record.run.clone(),
            kind: MessageKind::Answer,
            recipient: recipient_label(&recipient),
        })
        .ok();
        // The waiting worker is released only after the answer is durable.
        let reply = self.inner.question_replies.lock().unwrap().remove(question);
        if let Some(tx) = reply {
            let _ = tx.send(QuestionReply::Answered { answer: answer.to_string() });
        }
        if let (Some(dispatch), Recipient::Dispatch { .. }) = (&record.dispatch, &recipient) {
            self.turn_resumed(dispatch);
        }
        Ok(())
    }

    fn invalidate_question(&self, question: &QuestionId, reason: &str) {
        let changed = {
            let mut store = self.inner.store.lock().unwrap();
            let Some(record) = store.question_mut(question) else {
                return;
            };
            if record.status != QuestionStatus::Open {
                return;
            }
            record.status = QuestionStatus::Invalidated;
            record.version += 1;
            store.persist().ok();
            true
        };
        if !changed {
            return;
        }
        if let Some(tx) = self.inner.question_replies.lock().unwrap().remove(question) {
            let _ = tx.send(QuestionReply::Cancelled);
        }
        self.emit(KernelEvent::QuestionInvalidated {
            question: question.clone(),
            reason: reason.to_string(),
        })
        .ok();
    }

    /// Invalidate every open question of an attempt that can no longer act.
    fn invalidate_questions_for_dispatch(&self, dispatch: &DispatchId, reason: &str) {
        let ids = {
            let mut store = self.inner.store.lock().unwrap();
            let ids = questions::invalidate(&mut store.state.questions, |q| {
                q.dispatch.as_ref() == Some(dispatch)
            });
            if !ids.is_empty() {
                store.persist().ok();
            }
            ids
        };
        for id in ids {
            if let Some(tx) = self.inner.question_replies.lock().unwrap().remove(&id) {
                let _ = tx.send(QuestionReply::Cancelled);
            }
            self.emit(KernelEvent::QuestionInvalidated { question: id, reason: reason.to_string() })
                .ok();
        }
    }

    fn invalidate_questions_for_run(&self, run: &RunId, reason: &str) {
        let ids = {
            let mut store = self.inner.store.lock().unwrap();
            let ids = questions::invalidate(&mut store.state.questions, |q| &q.run == run);
            if !ids.is_empty() {
                store.persist().ok();
            }
            ids
        };
        for id in ids {
            if let Some(tx) = self.inner.question_replies.lock().unwrap().remove(&id) {
                let _ = tx.send(QuestionReply::Cancelled);
            }
            self.emit(KernelEvent::QuestionInvalidated { question: id, reason: reason.to_string() })
                .ok();
        }
    }

    /// Expire open questions of one attempt (drive-thread tick).
    fn expire_questions_for(&self, dispatch: &DispatchId) {
        let ids = {
            let mut store = self.inner.store.lock().unwrap();
            let now = now_ms();
            let ids: Vec<QuestionId> = store
                .state
                .questions
                .iter_mut()
                .filter(|q| q.dispatch.as_ref() == Some(dispatch) && q.status == QuestionStatus::Open)
                .filter(|q| now > q.expires_at_ms)
                .map(|q| {
                    q.status = QuestionStatus::Expired;
                    q.version += 1;
                    q.id.clone()
                })
                .collect();
            if !ids.is_empty() {
                store.persist().ok();
            }
            ids
        };
        for id in ids {
            if let Some(tx) = self.inner.question_replies.lock().unwrap().remove(&id) {
                let _ = tx.send(QuestionReply::Cancelled);
            }
            self.emit(KernelEvent::QuestionExpired { question: id }).ok();
        }
    }

    /// Sweep every open question past its deadline. Headless callers use this
    /// when no worker drive thread is ticking for the attempt.
    pub fn sweep_questions(&self) -> usize {
        let ids = {
            let mut store = self.inner.store.lock().unwrap();
            let ids = questions::expire(&mut store.state.questions, now_ms());
            if !ids.is_empty() {
                store.persist().ok();
            }
            ids
        };
        for id in &ids {
            if let Some(tx) = self.inner.question_replies.lock().unwrap().remove(id) {
                let _ = tx.send(QuestionReply::Cancelled);
            }
            self.emit(KernelEvent::QuestionExpired { question: id.clone() }).ok();
        }
        ids.len()
    }

    pub fn question(&self, id: &QuestionId) -> Option<QuestionRecord> {
        self.with_store(|s| s.question(id).cloned())
    }

    pub fn open_questions(&self) -> Vec<QuestionRecord> {
        self.with_store(|s| s.open_questions())
    }

    // ================= phase 2: turn boundary =================

    /// The worker finished a turn: the attempt stays open and waits for input.
    fn turn_ended(&self, dispatch: &DispatchId) {
        let (dispatch_move, task_move) = {
            let mut store = self.inner.store.lock().unwrap();
            let Some(record) = store.dispatch(dispatch) else {
                return;
            };
            let from = record.status;
            let task_id = record.task.clone();
            let Ok(to) = from.transition(DispatchStatus::AwaitingInput) else {
                return;
            };
            store.dispatch_mut(dispatch).unwrap().status = to;
            let mut task_move = None;
            if let Some(task) = store.task_mut(&task_id) {
                if task.status == TaskStatus::InProgress {
                    if let Ok(next) = task.status.transition(TaskStatus::AwaitingInput) {
                        task.status = next;
                        task_move = Some((task_id.clone(), TaskStatus::InProgress, next));
                    }
                }
            }
            store.persist().ok();
            (Some((from, to)), task_move)
        };
        if let Some((from, to)) = dispatch_move {
            self.emit(KernelEvent::TurnEnded { dispatch: dispatch.clone() }).ok();
            self.emit_dispatch_transition(dispatch, from, to).ok();
        }
        if let Some((task, from, to)) = task_move {
            self.emit_task_transition(&task, from, to).ok();
        }
    }

    /// A follow-up instruction or answer reached an attempt that was waiting.
    fn turn_resumed(&self, dispatch: &DispatchId) {
        let (dispatch_move, task_move) = {
            let mut store = self.inner.store.lock().unwrap();
            let Some(record) = store.dispatch(dispatch) else {
                return;
            };
            if record.status != DispatchStatus::AwaitingInput {
                return;
            }
            let from = record.status;
            let task_id = record.task.clone();
            let Ok(to) = from.transition(DispatchStatus::Running) else {
                return;
            };
            store.dispatch_mut(dispatch).unwrap().status = to;
            let mut task_move = None;
            if let Some(task) = store.task_mut(&task_id) {
                if task.status == TaskStatus::AwaitingInput {
                    if let Ok(next) = task.status.transition(TaskStatus::InProgress) {
                        task.status = next;
                        task_move = Some((task_id.clone(), TaskStatus::AwaitingInput, next));
                    }
                }
            }
            store.persist().ok();
            (Some((from, to)), task_move)
        };
        if let Some((from, to)) = dispatch_move {
            self.emit(KernelEvent::TurnResumed { dispatch: dispatch.clone() }).ok();
            self.emit_dispatch_transition(dispatch, from, to).ok();
        }
        if let Some((task, from, to)) = task_move {
            self.emit_task_transition(&task, from, to).ok();
        }
    }

    // ================= phase 2: audit =================

    /// One audit line for an entry-layer call that no mutating kernel entry
    /// point audited: read-only queries, and refusals an entry makes before it
    /// reaches the kernel (bad arguments, unknown tool, unauthenticated
    /// client). Callers that delegate to a mutating entry point must NOT also
    /// call this — that entry already writes its own line, and a tool call is
    /// exactly one line.
    ///
    /// Identity is taken from `session`, never from the caller: the role in
    /// the line is derived from the session kind, so an entry cannot
    /// self-certify one (§13.7). The line is durable before it is published;
    /// an `Err` means nothing was recorded and the caller must fail closed.
    pub fn audit_entry(
        &self,
        session: &SessionHandle,
        op: &str,
        target: &str,
        allowed: bool,
        reason: Option<String>,
    ) -> Result<(), KernelError> {
        self.emit(KernelEvent::EntryAudited {
            op: op.to_string(),
            target: target.to_string(),
            session: session.id.clone(),
            kind: session.kind.as_str().to_string(),
            allowed,
            reason,
        })
    }

    /// One audit line per entry-point call, allowed or refused. Every entry
    /// (kernel API, CLI, MCP) goes through the same identity binding, so no
    /// entry can act unaudited.
    fn audit<T>(&self, session: &SessionHandle, op: &str, target: impl Into<String>, result: &Result<T, KernelError>) {
        let (allowed, reason) = match result {
            Ok(_) => (true, None),
            Err(error) => (false, Some(error.to_string())),
        };
        self.emit(KernelEvent::EntryAudited {
            op: op.to_string(),
            target: target.into(),
            session: session.id.clone(),
            kind: session.kind.as_str().to_string(),
            allowed,
            reason,
        })
        .ok();
    }

    // ---------- internals ----------

    fn with_store<R>(&self, f: impl FnOnce(&mut Store) -> R) -> R {
        f(&mut self.inner.store.lock().unwrap())
    }

    /// Persist event line then publish live. Ordering: durable first.
    fn emit(&self, event: KernelEvent) -> Result<(), KernelError> {
        let ev = {
            let mut store = self.inner.store.lock().unwrap();
            let ev = store.append_event(event)?;
            ev
        };
        self.inner.bus.publish(&ev);
        Ok(())
    }

    fn emit_dispatch_transition(
        &self,
        dispatch: &DispatchId,
        from: DispatchStatus,
        to: DispatchStatus,
    ) -> Result<(), KernelError> {
        self.emit(KernelEvent::DispatchTransition {
            dispatch: dispatch.clone(),
            from,
            to,
        })
    }

    fn emit_worker_transition(
        &self,
        worker: &WorkerId,
        from: WorkerStatus,
        to: WorkerStatus,
    ) -> Result<(), KernelError> {
        self.emit(KernelEvent::WorkerTransition {
            worker: worker.clone(),
            from,
            to,
        })
    }

    fn emit_task_transition(
        &self,
        task: &TaskId,
        from: TaskStatus,
        to: TaskStatus,
    ) -> Result<(), KernelError> {
        self.emit(KernelEvent::TaskTransition { task: task.clone(), from, to })
    }

    fn require_control(&self, session: &SessionHandle, op: &str) -> Result<(), KernelError> {
        if session.kind != SessionKind::Control {
            let error = KernelError::NeedsControl(op.to_string());
            self.audit_refused(session, op, "", &error);
            return Err(error);
        }
        Ok(())
    }

    /// Audit line for a refused entry point. Every refusal is recorded, so a
    /// cross-entry audit sees denied calls as well as accepted ones.
    fn audit_refused(&self, session: &SessionHandle, op: &str, target: &str, error: &KernelError) {
        self.emit(KernelEvent::EntryAudited {
            op: op.to_string(),
            target: target.to_string(),
            session: session.id.clone(),
            kind: session.kind.as_str().to_string(),
            allowed: false,
            reason: Some(error.to_string()),
        })
        .ok();
    }

    /// A stopping kernel admits no new work: anything created now would only
    /// be cancelled immediately.
    fn require_live(&self, op: &str) -> Result<(), KernelError> {
        if self.inner.shutdown.load(Ordering::SeqCst) {
            return Err(KernelError::ShuttingDown(op.to_string()));
        }
        Ok(())
    }

    /// A control session may only address the runs it owns. An observer
    /// command addresses an existing run explicitly and acquires no ownership,
    /// so its exit cancels nothing — the short-lived CLI/MCP path of P0.1.
    fn require_run_owner(&self, session: &SessionHandle, run: &RunId) -> Result<(), KernelError> {
        let owner = self.with_store(|s| s.run(run).map(|r| r.control_session.clone()));
        match owner {
            None => {
                let error = KernelError::NotFound(run.to_string());
                self.audit_refused(session, "run_owner", &run.to_string(), &error);
                Err(error)
            }
            Some(o) if o == session.id => Ok(()),
            Some(_) if session.kind == SessionKind::Observer => Ok(()),
            Some(_) => {
                let error = KernelError::Forbidden(format!("run {run} owned by another session"));
                self.audit_refused(session, "run_owner", &run.to_string(), &error);
                Err(error)
            }
        }
    }

    /// Run completion:
    /// - a `Cancelling` run becomes `Cancelled` once every dispatch is
    ///   terminal, none awaits review and every task reached a terminal state
    ///   (a run with zero tasks already satisfies this — P0.1: never claim all
    ///   stopped early, but never hang on nothing either);
    /// - an `Active` run becomes `Completed` once every task reached a real
    ///   terminal state with nothing left to review.
    ///
    /// Both use the same task predicate on purpose: a task left `Ready` in a
    /// `Cancelling` run can neither dispatch (non-`Active` run) nor be
    /// cancelled again, so it must block convergence instead of being
    /// silently abandoned.
    fn maybe_finish_run(&self, run: &RunId) {
        let mut store = self.inner.store.lock().unwrap();
        let Some(r) = store.run(run) else { return };
        let from = r.status;
        if !matches!(from, RunStatus::Cancelling | RunStatus::Active) {
            return;
        }
        let dispatches = store.dispatches_of_run(run);
        let tasks = store.tasks_of_run(run);
        let dispatches_clean = dispatches
            .iter()
            .all(|d| d.status.is_terminal() && d.status != DispatchStatus::NeedsReview);
        let tasks_settled = tasks
            .iter()
            .all(|t| t.status.is_terminal() && t.status != TaskStatus::NeedsReview);
        // A failed task that still has attempts left is an explicit retry
        // decision, not a finished run: the run stays Active until someone
        // retries it or gives up (phase 2 §3).
        let retry_pending = tasks.iter().any(|t| t.retryable());
        let to = match from {
            RunStatus::Cancelling if dispatches_clean && tasks_settled => RunStatus::Cancelled,
            RunStatus::Active
                if !tasks.is_empty() && dispatches_clean && tasks_settled && !retry_pending =>
            {
                RunStatus::Completed
            }
            _ => return,
        };
        let Ok(to) = from.transition(to) else { return };
        if let Some(r) = store.run_mut(run) {
            r.status = to;
        }
        store.persist().ok();
        drop(store);
        self.emit(KernelEvent::RunTransition { run: run.clone(), from, to }).ok();
    }

    fn run_of_dispatch(&self, dispatch: &DispatchId) -> Option<RunId> {
        self.with_store(|s| {
            s.dispatch(dispatch)
                .and_then(|d| s.task(&d.task))
                .map(|t| t.run.clone())
        })
    }

    // ---------- reconcile (owner crash recovery) ----------

    /// New-owner checklist (design §1.3): every non-terminal dispatch becomes
    /// NeedsReview, every non-exited worker ExitUnconfirmed, pending approvals
    /// of dead sessions Invalidated, runs of dead sessions frozen. Nothing is
    /// auto-redispatched or auto-settled.
    fn reconcile(&self) -> Result<(), KernelError> {
        let mut reviews = 0usize;
        let mut frozen = 0usize;
        {
            let mut store = self.inner.store.lock().unwrap();
            // Dispatches: any non-terminal status is unknowable post-crash.
            let live: Vec<DispatchId> = store
                .state
                .dispatches
                .iter()
                .filter(|d| !d.status.is_terminal())
                .map(|d| d.id.clone())
                .collect();
            for id in &live {
                if let Some(d) = store.dispatch_mut(id) {
                    d.status = DispatchStatus::NeedsReview;
                }
                reviews += 1;
            }
            // Workers: cannot confirm exit without the old process handles.
            for w in store.state.workers.iter_mut() {
                if w.status != WorkerStatus::Exited && w.status != WorkerStatus::NeedsReview {
                    w.status = WorkerStatus::ExitUnconfirmed;
                }
            }
            // Tasks riding a reviewed dispatch go to NeedsReview too.
            let reviewed_tasks: Vec<TaskId> = store
                .state
                .tasks
                .iter()
                .filter(|t| t.status == TaskStatus::InProgress || t.status == TaskStatus::Ready)
                .map(|t| t.id.clone())
                .collect();
            for tid in reviewed_tasks {
                let has_live_dispatch = store
                    .dispatches_of_task(&tid)
                    .iter()
                    .any(|d| d.status == DispatchStatus::NeedsReview);
                if has_live_dispatch {
                    if let Some(t) = store.task_mut(&tid) {
                        t.status = TaskStatus::NeedsReview;
                    }
                }
            }
            // Approvals: requester sessions are all dead → invalidate pending.
            approvals::invalidate_pending(
                &mut store.state.approvals,
                |_| true,
                "owner restart",
            );
            // Questions: no attempt survived the restart, so nothing may be
            // answered; the version bump makes an in-flight answer stale.
            let dead_questions = questions::invalidate(&mut store.state.questions, |_| true);
            // Mail addressed to an attempt can never be delivered now. Mail
            // addressed to a coordinator stays: a restarted coordinator must
            // still be able to re-fetch what it never handled.
            let stale_mail: Vec<(MessageId, String)> = store
                .state
                .messages
                .iter_mut()
                .filter(|m| m.state.is_open() && matches!(m.recipient, Recipient::Dispatch { .. }))
                .map(|m| {
                    m.dropped_reason = Some("owner restart".into());
                    let _ = m.ack(MessageState::Dropped, now_ms());
                    (m.id.clone(), "owner restart".to_string())
                })
                .collect();
            // Runs whose control session is gone (all of them, post-restart):
            // freeze dispatch until a live session adopts via resume_control.
            for r in store.state.runs.iter_mut() {
                if !r.status.is_terminal() {
                    r.frozen = true;
                    frozen += 1;
                }
            }
            store.persist()?;
            for id in &live {
                store.append_event(KernelEvent::ReviewRequired { dispatch: id.clone() })?;
            }
            for question in &dead_questions {
                store.append_event(KernelEvent::QuestionInvalidated {
                    question: question.clone(),
                    reason: "owner restart".into(),
                })?;
            }
            for (message, reason) in &stale_mail {
                store.append_event(KernelEvent::MessageDropped {
                    message: message.clone(),
                    reason: reason.clone(),
                })?;
            }
            store.append_event(KernelEvent::OwnerReconciled { reviews, frozen_runs: frozen })?;
            let mut release_tasks: Vec<TaskId> = store
                .state
                .worktrees
                .iter()
                .filter(|w| w.status == WorktreeStatus::Active)
                .map(|w| w.task.clone())
                .filter(|tid| Self::task_worktree_release_ready(&store, tid))
                .collect();
            release_tasks.sort();
            release_tasks.dedup();
            drop(store);
            for task in release_tasks {
                self.maybe_release_worktrees_for_task(&task);
            }
            self.reconcile_reclaimed_worktree_branches();
        }
        // W2/W3: a spawn may have happened before the crash, so every factory
        // gets a chance to reap its orphans (default: nothing).
        let factories: Vec<Arc<dyn AgentFactory>> =
            self.inner.factories.lock().unwrap().values().cloned().collect();
        for factory in factories {
            factory.reap_orphans(&self.inner.dir);
        }
        // Publish the reconcile events.
        let tail = self.with_store(|s| s.events_since(EventCursor(0)));
        for ev in tail {
            self.inner.bus.publish(&ev);
        }
        Ok(())
    }

    // ---------- worker event drive ----------

    fn handle_worker_event(&self, dispatch: &DispatchId, event: WorkerEvent) {
        match event {
            WorkerEvent::Status(text) | WorkerEvent::Delta(text) => {
                self.emit(KernelEvent::WorkerEvent {
                    dispatch: dispatch.clone(),
                    detail: text,
                })
                .ok();
            }
            WorkerEvent::ApprovalRequested { scope, reply, ttl } => {
                self.register_approval(dispatch, scope, reply, ttl);
            }
            WorkerEvent::ApprovalTimeout => {
                self.expire_pending_approvals(dispatch);
            }
            WorkerEvent::Result { outcome } => {
                self.settle_dispatch(dispatch, outcome);
            }
            WorkerEvent::Exited { code } => {
                self.worker_exited(dispatch, code);
            }
            WorkerEvent::CancelAcknowledged => {
                self.emit(KernelEvent::WorkerEvent {
                    dispatch: dispatch.clone(),
                    detail: "cancel acknowledged".into(),
                })
                .ok();
            }
            WorkerEvent::TurnEnded => {
                self.turn_ended(dispatch);
            }
            WorkerEvent::AskQuestion { question, reply, ttl } => {
                self.register_question(dispatch, question, reply, ttl);
            }
            WorkerEvent::QuestionTimeout => {
                self.expire_questions_for(dispatch);
            }
            WorkerEvent::Mailbox { kind, body } => {
                self.record_worker_message(dispatch, kind, body);
            }
            WorkerEvent::MessageHandled { message } => {
                self.worker_handled_message(dispatch, &message);
            }
        }
    }

    fn register_approval(
        &self,
        dispatch: &DispatchId,
        scope: ApprovalScope,
        reply: mpsc::Sender<ApprovalReply>,
        ttl: Duration,
    ) {
        // An attempt that is cancelled, finished or under review cannot be
        // authorized any more: refuse the ask instead of parking a Pending
        // record nobody may answer. This guard runs BEFORE the scope-reuse
        // short-circuit — a grant left over from before the cancel must not
        // keep authorizing a cancelled attempt.
        let executable = self.with_store(|s| {
            s.dispatch(dispatch)
                .map(|d| {
                    matches!(
                        d.status,
                        DispatchStatus::Intent | DispatchStatus::Starting | DispatchStatus::Running
                    )
                })
                .unwrap_or(false)
        });
        if !executable {
            let _ = reply.send(ApprovalReply::Cancelled);
            return;
        }
        // Same-dispatch reuse (§6): a still-valid grant of THIS attempt that
        // covers the requested scope answers without a new Pending record.
        // Never across dispatches, never after revoke/expiry.
        if let Some(granted) = self.granted_scope_covering(dispatch, &scope) {
            let _ = reply.send(ApprovalReply::Granted);
            self.emit(KernelEvent::ApprovalResolved {
                approval: granted,
                decision: "scope_reuse".into(),
            })
            .ok();
            return;
        }
        let approval = ApprovalId::new();
        let (worker_id, run_session) = {
            let store = self.inner.store.lock().unwrap();
            let Some(d) = store.dispatch(dispatch) else { return };
            let session = store
                .task(&d.task)
                .and_then(|t| store.run(&t.run))
                .map(|r| r.control_session.clone());
            (d.worker.clone(), session)
        };
        let now = now_ms();
        // The operator's ceiling wins over a worker asking for a longer window.
        let ttl = ttl.min(self.inner.config.approval_ttl);
        let rec = ApprovalRecord {
            id: approval.clone(),
            dispatch: dispatch.clone(),
            worker: worker_id,
            scope: scope.clone(),
            status: ApprovalStatus::Pending,
            grant_version: 1,
            created_at_ms: now,
            expires_at_ms: now + ttl.as_millis() as u64,
            requester_session: run_session,
        };
        {
            let mut store = self.inner.store.lock().unwrap();
            store.state.approvals.push(rec);
            // The resolver is registered before the record can be observed:
            // an answer that arrives the instant the record is visible must
            // always find a waiting worker to release.
            self.inner
                .approval_replies
                .lock()
                .unwrap()
                .insert(approval.clone(), reply);
            store.persist().ok();
        }
        self.emit(KernelEvent::ApprovalRequested {
            approval,
            dispatch: dispatch.clone(),
            scope_summary: scope_summary(&scope),
        })
        .ok();
    }

    /// A `Granted`, unexpired approval of `dispatch` whose scope covers
    /// `scope`. This is the kernel-side enforcement point for
    /// [`ApprovalScope::matches`].
    fn granted_scope_covering(&self, dispatch: &DispatchId, scope: &ApprovalScope) -> Option<ApprovalId> {
        let now = now_ms();
        self.with_store(|s| {
            s.state
                .approvals
                .iter()
                .find(|a| {
                    &a.dispatch == dispatch
                        && a.status == ApprovalStatus::Granted
                        && now <= a.expires_at_ms
                        && a.scope.matches(&scope.tool_class, scope.path_prefix.as_deref())
                })
                .map(|a| a.id.clone())
        })
    }

    /// Sweep expired pending approvals for one dispatch (called on the drive
    /// thread's tick). Sends Cancelled to the waiting worker.
    fn expire_pending_approvals(&self, dispatch: &DispatchId) {
        let now = now_ms();
        let mut expired = Vec::new();
        {
            let mut store = self.inner.store.lock().unwrap();
            for a in store.state.approvals.iter_mut() {
                if &a.dispatch == dispatch
                    && a.status == ApprovalStatus::Pending
                    && now > a.expires_at_ms
                {
                    a.status = ApprovalStatus::Expired;
                    a.grant_version += 1;
                    expired.push(a.id.clone());
                }
            }
            if !expired.is_empty() {
                store.persist().ok();
            }
        }
        if expired.is_empty() {
            return;
        }
        {
            // Release waiters first, then append events: never hold the reply
            // map while taking the store lock (store → replies is the only
            // lock order in this crate).
            let mut replies = self.inner.approval_replies.lock().unwrap();
            for id in &expired {
                if let Some(tx) = replies.remove(id) {
                    let _ = tx.send(ApprovalReply::Cancelled);
                }
            }
        }
        for id in &expired {
            self.emit(KernelEvent::ApprovalResolved {
                approval: id.clone(),
                decision: "expired".into(),
            })
            .ok();
        }
    }

    /// Settle an attempt. Every status change goes through `transition()`; a
    /// result that cannot legally settle from the current status (cancel
    /// requested, still starting, …) is a LATE event — audited as
    /// `LateEventDropped` and escalated to `NeedsReview`, never settled
    /// (P0.2: a late result of an old attempt must not settle anything).
    fn settle_dispatch(&self, dispatch: &DispatchId, outcome: DispatchOutcome) {
        // Idempotent settle: a repeated outcome returns the recorded one.
        if let Some(recorded) = self.with_store(|s| s.settled_outcome(dispatch)) {
            if recorded == outcome {
                return;
            }
        }
        // The attempt is over one way or the other: its approvals die with it.
        self.invalidate_approvals_for_dispatch(dispatch, "dispatch result arrived");

        let target = match outcome {
            DispatchOutcome::Succeeded { .. } => DispatchStatus::Succeeded,
            DispatchOutcome::Failed { .. } => DispatchStatus::Failed,
        };
        let (from, task_id, plan, result_message) = {
            let mut store = self.inner.store.lock().unwrap();
            let Some(d) = store.dispatch(dispatch) else { return };
            let from = d.status;
            let task_id = d.task.clone();
            if from.is_terminal() {
                (from, task_id, SettlePlan::Dropped, None)
            } else {
                match from.transition(target) {
                    Ok(to) => {
                        {
                            let d = store.dispatch_mut(dispatch).unwrap();
                            d.status = to;
                            d.outcome = Some(outcome.clone());
                            d.settled_at_ms = Some(now_ms());
                        }
                        store.mark_settled(dispatch, &outcome);
                        let mut task_move = None;
                        if let Some(t) = store.task_mut(&task_id) {
                            if t.status.rides_dispatch() {
                                let task_from = t.status;
                                let task_to = match outcome {
                                    DispatchOutcome::Succeeded { .. } => TaskStatus::Settled,
                                    DispatchOutcome::Failed { .. } => TaskStatus::Failed,
                                };
                                if let Ok(to) = task_from.transition(task_to) {
                                    t.status = to;
                                    t.result = Some(outcome.clone());
                                    task_move = Some((task_from, to));
                                }
                            }
                        }
                        // The completion report is written in the SAME
                        // transaction as the settlement it reports.
                        let run = store.task(&task_id).map(|t| t.run.clone());
                        let result_message = run.as_ref().and_then(|run| {
                            Self::record_result_message(&mut store, dispatch, &task_id, run, &outcome)
                        });
                        store.persist().ok();
                        (from, task_id, SettlePlan::Settled { to, task_move }, result_message)
                    }
                    Err(_) => match from.transition(DispatchStatus::NeedsReview) {
                        Ok(_) => {
                            {
                                let d = store.dispatch_mut(dispatch).unwrap();
                                d.status = DispatchStatus::NeedsReview;
                            }
                            let mut task_move = None;
                            if let Some(t) = store.task_mut(&task_id) {
                                if t.status.rides_dispatch() {
                                    let task_from = t.status;
                                    if let Ok(to) = task_from.transition(TaskStatus::NeedsReview) {
                                        t.status = to;
                                        task_move = Some((task_from, to));
                                    }
                                }
                            }
                            store.persist().ok();
                            (from, task_id, SettlePlan::Escalated { task_move }, None)
                        }
                        Err(_) => (from, task_id, SettlePlan::Dropped, None),
                    },
                }
            }
        };

        // NOTE on visibility: the store status transition above becomes
        // visible when this lock releases, while the DispatchSettled (and
        // transition) events below are appended immediately after — a
        // consumer polling status can observe the settle a moment before
        // the event lands. Event append is guaranteed to follow in the
        // same thread, so polling consumers must tolerate that window
        // (see a_batch_persists_every_intent_before_any_worker_settles).
        //
        // Disclosure: this window note and the matching wait-for-settle-event
        // assertion were introduced by PR#61's CI fix (see 273c889) and were
        // accepted by the coordinator as a freeze exception — comment and test
        // only, no behaviour change.
        let run = self.task_run(&task_id);
        let attempt_over = !matches!(&plan, SettlePlan::Dropped);
        match plan {
            SettlePlan::Dropped => {
                self.emit(KernelEvent::LateEventDropped { dispatch: dispatch.clone() }).ok();
            }
            SettlePlan::Escalated { task_move } => {
                self.emit(KernelEvent::LateEventDropped { dispatch: dispatch.clone() }).ok();
                self.emit(KernelEvent::ReviewRequired { dispatch: dispatch.clone() }).ok();
                self.emit_dispatch_transition(dispatch, from, DispatchStatus::NeedsReview).ok();
                if let Some((from, to)) = task_move {
                    self.emit_task_transition(&task_id, from, to).ok();
                }
            }
            SettlePlan::Settled { to, task_move } => {
                self.emit_dispatch_transition(dispatch, from, to).ok();
                if let Some((from, to)) = task_move {
                    self.emit_task_transition(&task_id, from, to).ok();
                }
                self.emit(KernelEvent::DispatchSettled {
                    dispatch: dispatch.clone(),
                    outcome,
                })
                .ok();
                if let (Some(message), Some(run)) = (&result_message, &run) {
                    self.emit(KernelEvent::MessageQueued {
                        message: message.clone(),
                        run: run.clone(),
                        kind: MessageKind::Result,
                        recipient: recipient_label(&Recipient::Coordinator { run: run.clone() }),
                    })
                    .ok();
                }
            }
        }
        if attempt_over {
            // The attempt is over: its questions die, its undelivered mail is
            // invalidated, and whatever it was blocking may now be admitted.
            self.invalidate_questions_for_dispatch(dispatch, "attempt settled");
            self.drop_messages_for_dispatch(dispatch, "attempt settled");
            self.maybe_release_worktrees_for_task(&task_id);
            if let Some(run) = &run {
                self.refresh_blocked(run);
            }
        }
        // The run may now be fully settled; maybe_finish handles Cancelling
        // and Completed.
        if let Some(run) = &run {
            self.maybe_finish_run(run);
        }
    }

    fn task_run(&self, task: &TaskId) -> Option<RunId> {
        self.with_store(|s| s.task(task).map(|t| t.run.clone()))
    }

    fn worker_exited(&self, dispatch: &DispatchId, code: Option<i32>) {
        // Exit proof is applied once: a late `Exited` event or a second liveness
        // probe for an already-exited worker must not re-emit the transition.
        let already_exited = self.with_store(|s| {
            s.dispatch(dispatch)
                .and_then(|d| s.worker(&d.worker))
                .map(|w| w.status == WorkerStatus::Exited)
                .unwrap_or(false)
        });
        if already_exited {
            return;
        }
        // Exit proof ends the attempt: nothing it asked for stays answerable.
        self.invalidate_approvals_for_dispatch(dispatch, "worker exited");
        self.invalidate_questions_for_dispatch(dispatch, "worker exited");
        self.drop_messages_for_dispatch(dispatch, "worker exited");
        let (worker_id, worker_from, dispatch_from, was_cancelling, task_move, task_id) = {
            let mut store = self.inner.store.lock().unwrap();
            let Some(d) = store.dispatch(dispatch) else { return };
            let worker_id = d.worker.clone();
            let task_id = d.task.clone();
            let was_cancelling = d.status == DispatchStatus::CancelRequested
                || d.status == DispatchStatus::CancelUnconfirmed;
            let dispatch_from = d.status;
            let mut worker_from = WorkerStatus::Running;
            if let Some(w) = store.worker_mut(&worker_id) {
                if w.status != WorkerStatus::Exited {
                    worker_from = w.status;
                    w.status = w.status.transition(WorkerStatus::Exited).unwrap_or(w.status);
                }
            }
            // Exit proof while cancel was requested → Cancelled. Exit while
            // Running without a result → the drive thread's channel close or
            // a later Result settles it; mark worker exited only here.
            let mut task_move = None;
            {
                let d2 = store.dispatch_mut(dispatch).unwrap();
                if was_cancelling && !d2.status.is_terminal() {
                    if let Ok(to) = d2.status.transition(DispatchStatus::Cancelled) {
                        d2.status = to;
                    }
                }
            }
            if was_cancelling {
                if let Some(t) = store.task_mut(&task_id) {
                    if t.status.rides_dispatch() {
                        let task_from = t.status;
                        if let Ok(to) = task_from.transition(TaskStatus::Cancelled) {
                            t.status = to;
                            task_move = Some((task_id.clone(), task_from, to));
                        }
                    }
                }
            }
            store.persist().ok();
            (worker_id, worker_from, dispatch_from, was_cancelling, task_move, task_id)
        };
        self.emit_worker_transition(&worker_id, worker_from, WorkerStatus::Exited).ok();
        if was_cancelling {
            self.emit_dispatch_transition(dispatch, dispatch_from, DispatchStatus::Cancelled).ok();
        }
        if let Some((task, from, to)) = task_move {
            self.emit_task_transition(&task, from, to).ok();
        }
        let _ = code;
        // Exit proof is what releases a finished task's worktree.
        self.maybe_release_worktrees_for_task(&task_id);
        if let Some(run) = self.run_of_dispatch(dispatch) {
            // The proven exit releases this worker's directory.
            self.refresh_dir_blocked(&run);
            self.maybe_finish_run(&run);
        }
    }
}

/// Audit-friendly one-line rendering of a scope (never a full tool payload).
fn scope_summary(scope: &ApprovalScope) -> String {
    format!("{} {:?}", scope.tool_class, scope.path_prefix)
}

/// A dispatch whose intent is durable and whose worker has not been started.
/// The two phases exist so a caller can make several intents durable before
/// any backend process exists.
struct PlannedDispatch {
    dispatch: DispatchId,
    worker: WorkerId,
    spec: TaskSpec,
    factory: Arc<dyn AgentFactory>,
}

enum DispatchPlan {
    Start(PlannedDispatch),
    /// The idempotency key already bound this task to a dispatch: no second
    /// side effect, and no second start.
    Replay(DispatchId),
}

/// Why a legacy grant cannot authorize a dispatch right now.
fn legacy_grant_refusal(grant: &LegacyGrantId, status: LegacyGrantStatus) -> KernelError {
    match status {
        LegacyGrantStatus::ScopeUnconfirmed => {
            KernelError::LegacyGrantUnconfirmed { grant: grant.clone() }
        }
        status => KernelError::LegacyGrantState { grant: grant.clone(), status },
    }
}

/// Per-dispatch driver: forwards worker events into the kernel until the
/// sink channel closes, then applies the "channel closed is not exit proof"
/// rule — unconfirmed resources go to review, never assumed dead.
fn drive_worker(inner: Arc<Inner>, dispatch: DispatchId, rx: mpsc::Receiver<WorkerEvent>) {
    let kernel = Kernel { inner: inner.clone() };
    loop {
        match rx.recv_timeout(Duration::from_millis(200)) {
            Ok(event) => kernel.handle_worker_event(&dispatch, event),
            Err(mpsc::RecvTimeoutError::Timeout) => {
                kernel.expire_pending_approvals(&dispatch);
                kernel.expire_questions_for(&dispatch);
                // Done means: dispatch terminal AND worker proven exited. A
                // factory that retains its sink must not pin the driver (and
                // the owner lock) forever.
                let done = kernel.with_store(|s| {
                    let d_terminal = s
                        .dispatch(&dispatch)
                        .map(|d| d.status.is_terminal())
                        .unwrap_or(true);
                    let w_exited = s
                        .dispatch(&dispatch)
                        .and_then(|d| s.worker(&d.worker))
                        .map(|w| w.status == WorkerStatus::Exited)
                        .unwrap_or(true);
                    d_terminal && w_exited
                });
                if done {
                    break;
                }
            }
            Err(mpsc::RecvTimeoutError::Disconnected) => break,
        }
    }
    // Channel closed: all sinks dropped. If the dispatch still holds resources
    // and no Exited was recorded, the exit is UNCONFIRMED — review, not death.
    // A settled dispatch whose worker never proved exit keeps its outcome: the
    // unknown part is the resource release, which is surfaced as
    // `WorkerExitUnconfirmed` instead of an unadjudicable `ReviewRequired`.
    // A liveness probe is the only accepted exit proof besides an Exited event.
    if let Some(handle) = inner.handles.lock().unwrap().get(&dispatch) {
        if let WorkerLiveness::Exited { code } = handle.poll_exit() {
            kernel.worker_exited(&dispatch, code);
        }
    }
    // A dispatch already awaiting a human verdict is NOT reprocessed here:
    // `ReviewRequired` was emitted when it escalated, and its worker keeps the
    // unconfirmed status it already has.
    let needs_attention = kernel.with_store(|s| {
        let d = s.dispatch(&dispatch);
        let w = d.and_then(|d| s.worker(&d.worker));
        match d.map(|d| d.status) {
            None | Some(DispatchStatus::NeedsReview) => false,
            Some(status) => {
                status.holds_resources() || w.map(|w| w.status != WorkerStatus::Exited).unwrap_or(false)
            }
        }
    });
    if needs_attention {
        kernel.invalidate_approvals_for_dispatch(&dispatch, "worker exit unconfirmed");
        let (from, worker_id, worker_move, task_move, settled, worker_unexited) = {
            let mut store = inner.store.lock().unwrap();
            let Some(d) = store.dispatch(&dispatch) else { return };
            let from = d.status;
            let worker_id = d.worker.clone();
            let task_id = d.task.clone();
            if from == DispatchStatus::NeedsReview {
                return;
            }
            // Every worker move goes through `transition()`: an illegal edge
            // leaves the record untouched instead of rewriting it, and only a
            // status that actually changed is announced.
            let mut worker_move = None;
            let mut worker_unexited = false;
            if let Some(w) = store.worker_mut(&worker_id) {
                let worker_from = w.status;
                if worker_from != WorkerStatus::Exited {
                    worker_unexited = true;
                    if let Ok(to) = worker_from.transition(WorkerStatus::ExitUnconfirmed) {
                        w.status = to;
                        if to != worker_from {
                            worker_move = Some((worker_from, to));
                        }
                    }
                }
            }
            // A settled attempt has nothing left to adjudicate; anything else
            // still occupying resources escalates to review.
            let settled = from.is_terminal();
            let mut task_move = None;
            if !settled {
                let Ok(to) = from.transition(DispatchStatus::NeedsReview) else { return };
                store.dispatch_mut(&dispatch).unwrap().status = to;
                if let Some(t) = store.task_mut(&task_id) {
                    if t.status == TaskStatus::InProgress {
                        if let Ok(task_to) = t.status.transition(TaskStatus::NeedsReview) {
                            t.status = task_to;
                            task_move = Some((task_id, task_to));
                        }
                    }
                }
            }
            store.persist().ok();
            (from, worker_id, worker_move, task_move, settled, worker_unexited)
        };
        if let Some((worker_from, worker_to)) = worker_move {
            kernel.emit_worker_transition(&worker_id, worker_from, worker_to).ok();
        }
        if settled {
            if worker_unexited {
                kernel
                    .emit(KernelEvent::WorkerExitUnconfirmed {
                        dispatch: dispatch.clone(),
                        worker: worker_id,
                    })
                    .ok();
            }
        } else {
            kernel.emit(KernelEvent::ReviewRequired { dispatch: dispatch.clone() }).ok();
            kernel.emit_dispatch_transition(&dispatch, from, DispatchStatus::NeedsReview).ok();
            if let Some((task, to)) = task_move {
                kernel.emit_task_transition(&task, TaskStatus::InProgress, to).ok();
            }
            if let Some(run) = kernel.run_of_dispatch(&dispatch) {
                kernel.maybe_finish_run(&run);
            }
        }
    }
    inner.handles.lock().unwrap().remove(&dispatch);
}

/// Handle returned to callers; close/drop ends the session's ownership.
pub struct SessionHandle {
    inner: Arc<Inner>,
    pub id: SessionId,
    pub kind: SessionKind,
    open: AtomicBool,
}

impl SessionHandle {
    pub fn session_id(&self) -> SessionId {
        self.id.clone()
    }
    pub fn is_open(&self) -> bool {
        self.open.load(Ordering::SeqCst)
    }
    /// Explicit close: control sessions cancel their runs now.
    pub fn close(mut self) {
        self.shutdown_inner();
    }
    fn shutdown_inner(&mut self) {
        if self.open.swap(false, Ordering::SeqCst) {
            let kernel = Kernel { inner: self.inner.clone() };
            kernel.session_closed(&self.id);
        }
    }
}

impl Drop for SessionHandle {
    fn drop(&mut self) {
        self.shutdown_inner();
    }
}
