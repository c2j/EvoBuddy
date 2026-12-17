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
use crate::owner::{self, *};
use crate::sessions::{self, *};
use crate::states::*;
use crate::store::*;
use crate::workdir::*;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc, Mutex};
use std::time::Duration;

#[derive(Clone, Debug)]
pub struct KernelConfig {
    /// How long a `CancelRequested` dispatch may stay unconfirmed before it
    /// escalates to `NeedsReview`.
    pub cancel_grace: Duration,
    /// Shared-directory policy for writable overlap (P0.4).
    pub dir_policy: DirPolicy,
    /// Live subscriber queue bound; overflow drops with a visible EventGap.
    pub subscriber_capacity: usize,
    /// Fallback approval TTL when a worker does not specify one.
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
    /// Factory id is not registered.
    UnknownFactory(String),
    /// Factory lacks a capability the dispatch requires.
    UnsupportedCapability { factory: String, missing: String },
    /// Shared writable directory conflict (Reject policy).
    DirConflict { holders: Vec<String> },
    /// Task parked in Blocked by DirPolicy::Queue.
    Queued { reason: String },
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
            KernelError::UnknownFactory(id) => write!(f, "unknown agent factory {id}"),
            KernelError::UnsupportedCapability { factory, missing } => {
                write!(f, "factory {factory} lacks capability: {missing}")
            }
            KernelError::DirConflict { holders } => {
                write!(f, "shared writable directory held by {holders:?}")
            }
            KernelError::Queued { reason } => write!(f, "queued: {reason}"),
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
    pub config: KernelConfig,
    pub shutdown: AtomicBool,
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
            config,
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

    // ---------- runs & tasks ----------

    /// Create a run owned by a control session. Idempotent on `key`.
    pub fn create_run(
        &self,
        session: &SessionHandle,
        goal: &str,
        key: IdempotencyKey,
    ) -> Result<RunId, KernelError> {
        self.require_control(session, "create_run")?;
        if let Some((IdemTarget::Run(id), _)) = self.with_store(|s| s.idem_lookup(&key)) {
            return Ok(id);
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

    /// Add a task to a run. Phase 1 has no dependencies: tasks start `Ready`.
    pub fn add_task(
        &self,
        session: &SessionHandle,
        run: &RunId,
        spec: TaskSpec,
        key: IdempotencyKey,
    ) -> Result<TaskId, KernelError> {
        self.require_control(session, "add_task")?;
        self.require_run_owner(session, run)?;
        if let Some((IdemTarget::Task(id), _)) = self.with_store(|s| s.idem_lookup(&key)) {
            return Ok(id);
        }
        let task = TaskId::new();
        {
            let mut store = self.inner.store.lock().unwrap();
            store.state.tasks.push(TaskRecord {
                id: task.clone(),
                run: run.clone(),
                spec,
                status: TaskStatus::Ready,
                block_reason: None,
                result: None,
                created_at_ms: now_ms(),
            });
            store.idem_insert(&key, IdemTarget::Task(task.clone()), task.to_string());
            store.persist()?;
        }
        self.emit(KernelEvent::TaskAdded { task: task.clone(), run: run.clone() })?;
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
        self.require_control(session, "dispatch")?;
        if let Some((IdemTarget::Dispatch(id), _)) = self.with_store(|s| s.idem_lookup(&key)) {
            return Ok(id);
        }

        // ---- validation phase: nothing persisted yet ----
        let (_run_id, spec) = {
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
            (run.id.clone(), task.spec.clone())
        };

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

        let active_workers: Vec<WorkerRecord> = self.with_store(|s| {
            s.state
                .workers
                .iter()
                .filter(|w| w.status != WorkerStatus::Exited)
                .filter(|w| s.dispatch(&w.dispatch).map(|d| d.status.holds_resources()).unwrap_or(false))
                .cloned()
                .collect()
        });
        let ro_isolated = caps.workspace_constraint;
        if let Err(AdmissionError::Conflict { holders }) =
            check_admission(&active_workers, &spec.workdir, spec.read_only, ro_isolated, self.inner.config.dir_policy)
        {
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
                    let reason = format!("shared writable dir held by {}", holders.join(", "));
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
        {
            let mut store = self.inner.store.lock().unwrap();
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
                workdir: spec.workdir.clone(),
                read_only: spec.read_only,
                status: WorkerStatus::Registered,
                pid_hint: None,
                created_at_ms: now_ms(),
            });
            {
                let task = store.task_mut(task_id).unwrap();
                task.status = task.status.transition(TaskStatus::InProgress)?;
            }
            store.idem_insert(&key, IdemTarget::Dispatch(dispatch_id.clone()), dispatch_id.to_string());
            store.persist()?;
        }
        self.emit(KernelEvent::DispatchIntent {
            dispatch: dispatch_id.clone(),
            task: task_id.clone(),
            worker: worker_id.clone(),
        })?;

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
                {
                    let mut store = self.inner.store.lock().unwrap();
                    let d = store.dispatch_mut(&dispatch_id).unwrap();
                    d.status = DispatchStatus::Intent.transition(DispatchStatus::Starting)?;
                    d.status = d.status.transition(DispatchStatus::Running)?;
                    let w = store.worker_mut(&worker_id).unwrap();
                    w.status = w.status.transition(WorkerStatus::Running)?;
                    store.persist()?;
                }
                self.inner.handles.lock().unwrap().insert(dispatch_id.clone(), handle);
                self.emit_dispatch_transition(&dispatch_id, DispatchStatus::Intent, DispatchStatus::Running)?;
                self.emit_worker_transition(&worker_id, WorkerStatus::Registered, WorkerStatus::Running)?;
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
        Ok(dispatch_id)
    }

    /// Terminal failure for an attempt that never produced a result (spawn
    /// refused, admission race). Only called while the dispatch is still in a
    /// pre-result status.
    fn fail_dispatch(&self, dispatch: &DispatchId, reason: String) -> Result<(), KernelError> {
        let outcome = DispatchOutcome::Failed { reason };
        let mut store = self.inner.store.lock().unwrap();
        if let Some(d) = store.dispatch_mut(dispatch) {
            if !d.status.is_terminal() {
                d.status = d.status.transition(DispatchStatus::Failed).unwrap_or(DispatchStatus::Failed);
                d.outcome = Some(outcome.clone());
                d.settled_at_ms = Some(now_ms());
                store.mark_settled(dispatch, &outcome);
            }
        }
        let task_id = store
            .state
            .tasks
            .iter()
            .find(|t| store.dispatches_of_task(&t.id).iter().any(|x| &x.id == dispatch))
            .map(|t| t.id.clone());
        if let Some(task_id) = task_id {
            if let Some(t) = store.task_mut(&task_id) {
                if t.status == TaskStatus::InProgress {
                    t.status = TaskStatus::Failed;
                    t.result = Some(outcome.clone());
                }
            }
        }
        store.persist()?;
        drop(store);
        self.emit(KernelEvent::DispatchSettled {
            dispatch: dispatch.clone(),
            outcome,
        })?;
        Ok(())
    }

    // ---------- cancellation ----------

    /// Request cancellation of a whole run (control session that owns it).
    pub fn cancel_run(&self, session: &SessionHandle, run: &RunId) -> Result<(), KernelError> {
        self.require_control(session, "cancel_run")?;
        self.require_run_owner(session, run)?;
        self.cancel_run_id(run)
    }

    fn cancel_run_id(&self, run: &RunId) -> Result<(), KernelError> {
        {
            let mut store = self.inner.store.lock().unwrap();
            let r = store.run_mut(run).ok_or_else(|| KernelError::NotFound(run.to_string()))?;
            if r.status.is_terminal() {
                return Ok(());
            }
            let from = r.status;
            r.status = r.status.transition(if from == RunStatus::Created {
                RunStatus::Cancelled
            } else {
                RunStatus::Cancelling
            })?;
            store.persist()?;
            drop(store);
            self.emit(KernelEvent::RunTransition { run: run.clone(), from, to: RunStatus::Cancelling })?;
        }
        let dispatches = self.with_store(|s| s.dispatches_of_run(run));
        for d in dispatches {
            if d.status.holds_resources() {
                self.request_cancel_dispatch(&d.id);
            }
        }
        self.maybe_finish_run(run);
        Ok(())
    }

    /// Request cancellation of one dispatch (its run's control session).
    pub fn cancel_dispatch(&self, session: &SessionHandle, dispatch: &DispatchId) -> Result<(), KernelError> {
        self.require_control(session, "cancel_dispatch")?;
        let run = {
            let store = self.inner.store.lock().unwrap();
            let d = store.dispatch(dispatch).ok_or_else(|| KernelError::NotFound(dispatch.to_string()))?;
            let t = store.task(&d.task).ok_or_else(|| KernelError::NotFound(d.task.to_string()))?;
            t.run.clone()
        };
        self.require_run_owner(session, &run)?;
        self.request_cancel_dispatch(dispatch);
        self.maybe_finish_run(&run);
        Ok(())
    }

    fn request_cancel_dispatch(&self, dispatch: &DispatchId) {
        let from = {
            let mut store = self.inner.store.lock().unwrap();
            let Some(d) = store.dispatch_mut(dispatch) else { return };
            if !matches!(d.status, DispatchStatus::Running | DispatchStatus::Starting | DispatchStatus::CancelRequested) {
                return;
            }
            let from = d.status;
            d.status = d.status.transition(DispatchStatus::CancelRequested).unwrap_or(from);
            store.persist().ok();
            from
        };
        self.emit(KernelEvent::CancelRequested { target: dispatch.to_string() }).ok();
        self.emit_dispatch_transition(dispatch, from, DispatchStatus::CancelRequested).ok();
        if let Some(handle) = self.inner.handles.lock().unwrap().get(dispatch) {
            handle.cancel();
        }
        // Grace window, then escalate unconfirmed exits to NeedsReview.
        let inner = self.inner.clone();
        let dispatch = dispatch.clone();
        let grace = self.inner.config.cancel_grace;
        std::thread::Builder::new()
            .name(format!("eb-kernel-cancelgrace-{dispatch}"))
            .spawn(move || {
                std::thread::sleep(grace);
                Kernel { inner: inner.clone() }.finalize_cancel(&dispatch);
            })
            .ok();
    }

    /// After the grace window: a proven exit settles as Cancelled; anything
    /// else becomes visibly unconfirmed → NeedsReview (never assumed dead).
    fn finalize_cancel(&self, dispatch: &DispatchId) {
        // Late exit proof still wins.
        if let Some(handle) = self.inner.handles.lock().unwrap().get(dispatch) {
            if let WorkerLiveness::Exited { code } = handle.poll_exit() {
                self.worker_exited(dispatch, code);
                return;
            }
        }
        let mut store = self.inner.store.lock().unwrap();
        let Some(d) = store.dispatch_mut(dispatch) else { return };
        if d.status != DispatchStatus::CancelRequested {
            return;
        }
        let worker_id = d.worker.clone();
        d.status = DispatchStatus::CancelRequested.transition(DispatchStatus::NeedsReview).unwrap();
        if let Some(w) = store.worker_mut(&worker_id) {
            w.status = w.status.transition(WorkerStatus::CancelUnconfirmed).unwrap_or(w.status);
        }
        store.persist().ok();
        drop(store);
        self.emit(KernelEvent::ReviewRequired { dispatch: dispatch.clone() }).ok();
        self.emit_dispatch_transition(dispatch, DispatchStatus::CancelRequested, DispatchStatus::NeedsReview).ok();
        self.emit_worker_transition(&worker_id, WorkerStatus::Running, WorkerStatus::CancelUnconfirmed).ok();
        if let Some(run) = self.run_of_dispatch(dispatch) {
            self.maybe_finish_run(&run);
        }
    }

    // ---------- review resolution ----------

    /// Human verdict on a NeedsReview dispatch (P0.2: the ONLY way unknown
    /// executions leave review — never automatic).
    pub fn resolve_review(
        &self,
        session: &SessionHandle,
        dispatch: &DispatchId,
        verdict: ReviewVerdict,
    ) -> Result<(), KernelError> {
        self.require_control(session, "resolve_review")?;
        let (task_id, worker_id) = {
            let store = self.inner.store.lock().unwrap();
            let d = store.dispatch(dispatch).ok_or_else(|| KernelError::NotFound(dispatch.to_string()))?;
            if d.status != DispatchStatus::NeedsReview {
                return Err(KernelError::BadTaskState {
                    task: d.task.clone(),
                    status: TaskStatus::NeedsReview,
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

        match verdict {
            ReviewVerdict::ConfirmedExited => {
                // Old attempt is provably dead: record it failed-for-review,
                // free the worker, return the task to Ready for a NEW
                // DispatchId. Late events from the old id are dropped.
                let outcome = DispatchOutcome::Failed {
                    reason: "review: confirmed exited".into(),
                };
                let mut store = self.inner.store.lock().unwrap();
                if let Some(d) = store.dispatch_mut(dispatch) {
                    d.status = DispatchStatus::NeedsReview.transition(DispatchStatus::Failed)?;
                    d.outcome = Some(outcome.clone());
                    d.settled_at_ms = Some(now_ms());
                    store.mark_settled(dispatch, &outcome);
                }
                if let Some(w) = store.worker_mut(&worker_id) {
                    w.status = w.status.transition(WorkerStatus::Exited).unwrap_or(w.status);
                }
                if let Some(t) = store.task_mut(&task_id) {
                    t.status = t.status.transition(TaskStatus::Ready)?;
                    t.result = None;
                }
                store.persist()?;
                drop(store);
                self.emit(KernelEvent::ReviewResolved {
                    dispatch: dispatch.clone(),
                    verdict: ReviewVerdict::ConfirmedExited,
                })?;
                self.emit(KernelEvent::DispatchSettled {
                    dispatch: dispatch.clone(),
                    outcome,
                })?;
            }
            ReviewVerdict::StillRunning => {
                // Adopt: back to Running supervision. Phase 1 has no handle
                // (owner crashed), so the worker record stays honest:
                // Running dispatch + Running worker, no live handle — the
                // next reconcile or exit probe will re-review it.
                let mut store = self.inner.store.lock().unwrap();
                if let Some(d) = store.dispatch_mut(dispatch) {
                    d.status = DispatchStatus::NeedsReview.transition(DispatchStatus::Running)?;
                }
                if let Some(w) = store.worker_mut(&worker_id) {
                    w.status = w.status.transition(WorkerStatus::Running).unwrap_or(w.status);
                }
                if let Some(t) = store.task_mut(&task_id) {
                    t.status = t.status.transition(TaskStatus::InProgress)?;
                }
                store.persist()?;
                drop(store);
                self.emit(KernelEvent::ReviewResolved {
                    dispatch: dispatch.clone(),
                    verdict: ReviewVerdict::StillRunning,
                })?;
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
        self.maybe_finish_run(&run);
        Ok(())
    }

    /// Adopt a frozen run under a new live control session.
    pub fn resume_control(&self, session: &SessionHandle, run: &RunId) -> Result<(), KernelError> {
        self.require_control(session, "resume_control")?;
        {
            let mut store = self.inner.store.lock().unwrap();
            let r = store.run_mut(run).ok_or_else(|| KernelError::NotFound(run.to_string()))?;
            if r.status.is_terminal() {
                return Err(KernelError::Forbidden(format!("run {run} is terminal")));
            }
            r.control_session = session.id.clone();
            r.frozen = false;
            store.persist()?;
        }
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
    pub fn respond_approval(
        &self,
        session: &SessionHandle,
        approval: &ApprovalId,
        grant_version: u64,
        allow: bool,
    ) -> Result<(), KernelError> {
        let _ = session; // any live session may answer; the record is the auth
        let now = now_ms();
        let (reply, decision, appended) = {
            let mut store = self.inner.store.lock().unwrap();
            let rec = store.approval(approval).ok_or(ApprovalError::NotFound(approval.clone()))?;
            check_answer(rec, grant_version, now)?;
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
            (sender, reply, appended)
        };
        if let Some(tx) = reply {
            let _ = tx.send(decision);
        }
        self.inner.bus.publish(&appended);
        Ok(())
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

    /// Normal stop: request cancel on every live run, persist, release owner.
    /// Unconfirmed cancels remain visible as NeedsReview for the next owner.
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

    fn require_control(&self, session: &SessionHandle, op: &str) -> Result<(), KernelError> {
        if session.kind != SessionKind::Control {
            return Err(KernelError::NeedsControl(op.to_string()));
        }
        Ok(())
    }

    fn require_run_owner(&self, session: &SessionHandle, run: &RunId) -> Result<(), KernelError> {
        let owner = self.with_store(|s| s.run(run).map(|r| r.control_session.clone()));
        match owner {
            None => Err(KernelError::NotFound(run.to_string())),
            Some(o) if o == session.id => Ok(()),
            Some(_) => Err(KernelError::Forbidden(format!("run {run} owned by another session"))),
        }
    }

    /// A Cancelling run becomes Cancelled only when every dispatch is terminal
    /// AND none is still awaiting review — an unknown execution keeps the
    /// cancellation visibly unfinished (P0.1: never claim all stopped early).
    fn maybe_finish_run(&self, run: &RunId) {
        let mut store = self.inner.store.lock().unwrap();
        let Some(r) = store.run(run) else { return };
        if r.status != RunStatus::Cancelling {
            return;
        }
        let dispatches = store.dispatches_of_run(run);
        let all_clean = !dispatches.is_empty()
            && dispatches.iter().all(|d| d.status.is_terminal())
            && dispatches.iter().all(|d| d.status != DispatchStatus::NeedsReview);
        if all_clean {
            if let Some(r) = store.run_mut(run) {
                r.status = RunStatus::Cancelling.transition(RunStatus::Cancelled).unwrap_or(r.status);
            }
            store.persist().ok();
        }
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
            store.append_event(KernelEvent::OwnerReconciled { reviews, frozen_runs: frozen })?;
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
        }
    }

    fn register_approval(
        &self,
        dispatch: &DispatchId,
        scope: ApprovalScope,
        reply: mpsc::Sender<ApprovalReply>,
        ttl: Duration,
    ) {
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
            store.persist().ok();
        }
        self.inner.approval_replies.lock().unwrap().insert(approval.clone(), reply);
        self.emit(KernelEvent::ApprovalRequested {
            approval,
            dispatch: dispatch.clone(),
            scope_summary: format!("{} {:?}", scope.tool_class, scope.path_prefix),
        })
        .ok();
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
        let mut replies = self.inner.approval_replies.lock().unwrap();
        for id in &expired {
            if let Some(tx) = replies.remove(id) {
                let _ = tx.send(ApprovalReply::Cancelled);
            }
            self.emit(KernelEvent::ApprovalResolved {
                approval: id.clone(),
                decision: "expired".into(),
            })
            .ok();
        }
    }

    fn settle_dispatch(&self, dispatch: &DispatchId, outcome: DispatchOutcome) {
        // Idempotent settle: a repeated outcome returns the recorded one.
        if let Some(recorded) = self.with_store(|s| s.settled_outcome(dispatch)) {
            if recorded == outcome {
                return;
            }
        }
        let (task_id, from) = {
            let mut store = self.inner.store.lock().unwrap();
            let Some(d) = store.dispatch_mut(dispatch) else { return };
            if d.status.is_terminal() {
                // Late result for a settled/cancelled/reviewed dispatch: drop
                // with an audit event rather than double-settling.
                drop(store);
                self.emit(KernelEvent::LateEventDropped { dispatch: dispatch.clone() }).ok();
                return;
            }
            let from = d.status;
            d.status = match outcome {
                DispatchOutcome::Succeeded { .. } => DispatchStatus::Succeeded,
                DispatchOutcome::Failed { .. } => DispatchStatus::Failed,
            };
            d.outcome = Some(outcome.clone());
            d.settled_at_ms = Some(now_ms());
            store.mark_settled(dispatch, &outcome);
            let task_id = store
                .state
                .tasks
                .iter()
                .find(|t| store.dispatches_of_task(&t.id).iter().any(|x| &x.id == dispatch))
                .map(|t| t.id.clone());
            (task_id, from)
        };
        let Some(task_id) = task_id else { return };
        {
            let mut store = self.inner.store.lock().unwrap();
            if let Some(t) = store.task_mut(&task_id) {
                if t.status == TaskStatus::InProgress {
                    t.status = match outcome {
                        DispatchOutcome::Succeeded { .. } => TaskStatus::Settled,
                        DispatchOutcome::Failed { .. } => TaskStatus::Failed,
                    };
                    t.result = Some(outcome.clone());
                }
            }
            store.persist().ok();
        }
        self.emit_dispatch_transition(
            dispatch,
            from,
            match outcome {
                DispatchOutcome::Succeeded { .. } => DispatchStatus::Succeeded,
                DispatchOutcome::Failed { .. } => DispatchStatus::Failed,
            },
        )
        .ok();
        self.emit(KernelEvent::DispatchSettled {
            dispatch: dispatch.clone(),
            outcome,
        })
        .ok();
        // The run may now be fully settled; maybe_finish handles Cancelling.
        if let Some(run) = self.task_run(&task_id) {
            self.maybe_finish_run(&run);
        }
    }

    fn task_run(&self, task: &TaskId) -> Option<RunId> {
        self.with_store(|s| s.task(task).map(|t| t.run.clone()))
    }

    fn worker_exited(&self, dispatch: &DispatchId, code: Option<i32>) {
        let (worker_id, dispatch_from, was_cancelling) = {
            let mut store = self.inner.store.lock().unwrap();
            let Some(d) = store.dispatch(dispatch) else { return };
            let worker_id = d.worker.clone();
            let was_cancelling = d.status == DispatchStatus::CancelRequested
                || d.status == DispatchStatus::CancelUnconfirmed;
            let dispatch_from = d.status;
            if let Some(w) = store.worker_mut(&worker_id) {
                if w.status != WorkerStatus::Exited {
                    w.status = w.status.transition(WorkerStatus::Exited).unwrap_or(w.status);
                }
            }
            // Exit proof while cancel was requested → Cancelled. Exit while
            // Running without a result → the drive thread's channel close or
            // a later Result settles it; mark worker exited only here.
            let d2 = store.dispatch_mut(dispatch).unwrap();
            if was_cancelling && !d2.status.is_terminal() {
                d2.status = d2.status.transition(DispatchStatus::Cancelled).unwrap_or(d2.status);
            }
            store.persist().ok();
            (worker_id, dispatch_from, was_cancelling)
        };
        self.emit_worker_transition(&worker_id, WorkerStatus::Running, WorkerStatus::Exited).ok();
        if was_cancelling {
            self.emit_dispatch_transition(dispatch, dispatch_from, DispatchStatus::Cancelled).ok();
        }
        let _ = code;
        if let Some(run) = self.run_of_dispatch(dispatch) {
            self.maybe_finish_run(&run);
        }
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
    // A settled dispatch with a still-unexited worker also goes to review:
    // "result written" is not "resources released".
    // A liveness probe is the only accepted exit proof besides an Exited event.
    if let Some(handle) = inner.handles.lock().unwrap().get(&dispatch) {
        if let WorkerLiveness::Exited { code } = handle.poll_exit() {
            kernel.worker_exited(&dispatch, code);
        }
    }
    let (dispatch_holds, worker_unexited, worker_id) = kernel.with_store(|s| {
        let d = s.dispatch(&dispatch);
        let w = d.and_then(|d| s.worker(&d.worker));
        (
            d.map(|d| d.status.holds_resources()).unwrap_or(false),
            w.map(|w| w.status != WorkerStatus::Exited).unwrap_or(false),
            d.map(|d| d.worker.clone()),
        )
    });
    if dispatch_holds || worker_unexited {
        let mut store = inner.store.lock().unwrap();
        if let Some(d) = store.dispatch_mut(&dispatch) {
            if d.status.holds_resources() {
                d.status = DispatchStatus::NeedsReview;
            }
        }
        if let Some(wid) = &worker_id {
            if let Some(w) = store.worker_mut(wid) {
                if w.status != WorkerStatus::Exited {
                    w.status = WorkerStatus::ExitUnconfirmed;
                }
            }
        }
        store.persist().ok();
        drop(store);
        kernel.emit(KernelEvent::ReviewRequired { dispatch: dispatch.clone() }).ok();
        if let Some(run) = kernel.run_of_dispatch(&dispatch) {
            kernel.maybe_finish_run(&run);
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
