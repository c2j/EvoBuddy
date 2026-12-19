//! Durable state: atomic `state.json` snapshot + append-only `events.jsonl`
//! (FEAT#55 §8). The snapshot holds runs/tasks/dispatches/workers/approvals,
//! the idempotency index and settle dedup records; the log holds every
//! `KernelEvent` with a gap-free sequence.
//!
//! Corruption is loud: a missing-but-expected file pair, bad JSON, or a seq
//! gap fails `Store::open` with [`StoreError::Corrupt`] — never silently
//! re-runs tasks from an empty state.

use crate::events::{EventCursor, KernelEvent, PersistedEvent};
use crate::id::*;
use crate::mailbox::{MessageRecord, MessageState, Recipient};
use crate::questions::{QuestionRecord, QuestionStatus};
use crate::queue::TaskScheduling;
use crate::states::*;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::io::Write;
use std::path::{Path, PathBuf};

pub const SCHEMA_VERSION: u32 = 1;

#[derive(Debug)]
pub enum StoreError {
    Io(std::io::Error),
    Corrupt(String),
    Serialize(String),
}

impl std::fmt::Display for StoreError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            StoreError::Io(e) => write!(f, "store io: {e}"),
            StoreError::Corrupt(m) => write!(f, "store corrupt: {m}"),
            StoreError::Serialize(m) => write!(f, "store serialize: {m}"),
        }
    }
}
impl std::error::Error for StoreError {}
impl From<std::io::Error> for StoreError {
    fn from(e: std::io::Error) -> Self {
        StoreError::Io(e)
    }
}

// ---------- records ----------

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct RunRecord {
    pub id: RunId,
    pub goal: String,
    /// Control session that owns this run; its exit cancels the run.
    pub control_session: SessionId,
    pub status: RunStatus,
    /// Set by owner-crash reconcile: new dispatches refused until a live
    /// control session adopts the run (`resume_control`).
    #[serde(default)]
    pub frozen: bool,
    pub created_at_ms: u64,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct TaskSpec {
    pub prompt: String,
    pub workdir: PathBuf,
    pub agent_factory: String,
    /// Read-only workers may share a directory with other read-only workers.
    #[serde(default)]
    pub read_only: bool,
    /// The worker will ask for permission decisions mid-turn. Dispatching such
    /// a task requires a factory that declares `permission_approval`.
    #[serde(default)]
    pub requires_approval: bool,
    /// A migrated legacy `AllowPlan` approval this task is authorized by.
    /// Dispatch is refused until that grant is re-confirmed, and the
    /// confirmation is spent by exactly one attempt (P0.3).
    #[serde(default)]
    pub legacy_grant: Option<LegacyGrantId>,
    #[serde(default)]
    pub meta: serde_json::Value,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct TaskRecord {
    pub id: TaskId,
    pub run: RunId,
    pub spec: TaskSpec,
    pub status: TaskStatus,
    #[serde(default)]
    pub block_reason: Option<String>,
    #[serde(default)]
    pub result: Option<DispatchOutcome>,
    pub created_at_ms: u64,
    /// Dependencies, queue class, priority and attempt budget (phase 2 §3).
    #[serde(default)]
    pub sched: TaskScheduling,
    /// Attempts started so far. A retry needs a NEW DispatchId and is refused
    /// once `sched.max_attempts` is reached.
    #[serde(default)]
    pub attempts: u32,
    /// Monotonic enqueue order — the only tie-break of the queue rule.
    #[serde(default)]
    pub enqueue_seq: u64,
}

impl TaskRecord {
    /// A failed task that still has attempts left may be retried explicitly.
    pub fn retryable(&self) -> bool {
        self.status == TaskStatus::Failed && self.attempts < self.sched.max_attempts
    }
    /// The task may be handed to the scheduler.
    pub fn dispatchable(&self) -> bool {
        self.status == TaskStatus::Ready
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum IdemTarget {
    Run(RunId),
    Task(TaskId),
    Dispatch(DispatchId),
    Approval(ApprovalId),
    LegacyGrant(LegacyGrantId),
    Message(MessageId),
    Question(QuestionId),
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct DispatchRecord {
    pub id: DispatchId,
    pub task: TaskId,
    pub worker: WorkerId,
    pub status: DispatchStatus,
    pub created_at_ms: u64,
    #[serde(default)]
    pub outcome: Option<DispatchOutcome>,
    #[serde(default)]
    pub settled_at_ms: Option<u64>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct WorkerRecord {
    pub id: WorkerId,
    pub dispatch: DispatchId,
    pub factory: String,
    pub workdir: PathBuf,
    pub read_only: bool,
    pub status: WorkerStatus,
    /// Best-effort pid hint for post-crash orphan checks; never trusted alone.
    #[serde(default)]
    pub pid_hint: Option<u32>,
    pub created_at_ms: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ApprovalStatus {
    Pending,
    Granted,
    Denied,
    Expired,
    Invalidated,
}

impl ApprovalStatus {
    pub fn is_open(self) -> bool {
        self == ApprovalStatus::Pending
    }
}

/// Persisted approval request (P0.3). `grant_version` increments on every
/// revocation/expiry so a late approval carrying an old version is rejected.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ApprovalRecord {
    pub id: ApprovalId,
    pub dispatch: DispatchId,
    pub worker: WorkerId,
    pub scope: crate::approvals::ApprovalScope,
    pub status: ApprovalStatus,
    pub grant_version: u64,
    pub created_at_ms: u64,
    pub expires_at_ms: u64,
    /// Set when the request was issued by a control session that has since
    /// closed — kept for audit, never usable.
    #[serde(default)]
    pub requester_session: Option<SessionId>,
}

/// A migrated legacy `AllowPlan` approval (P0.3). It is a question, not a
/// grant: `ScopeUnconfirmed` until the user re-confirms a scope no wider than
/// `baseline_scope`, and spent by exactly one dispatch afterwards.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct LegacyGrantRecord {
    pub id: LegacyGrantId,
    /// Identity of the legacy plan item this was migrated from.
    pub plan_id: String,
    pub workspace: PathBuf,
    /// When the legacy approval happened. Audit only — it never authorizes.
    pub legacy_approved_at_ms: u64,
    /// The widest scope a re-confirmation may produce.
    pub baseline_scope: crate::approvals::ApprovalScope,
    pub status: crate::approvals::LegacyGrantStatus,
    /// What the user actually re-confirmed; `None` until confirmed.
    #[serde(default)]
    pub confirmed_scope: Option<crate::approvals::ApprovalScope>,
    /// Increments on every revoke, so a late confirmation is stale.
    pub grant_version: u64,
    pub created_at_ms: u64,
    #[serde(default)]
    pub confirmed_at_ms: Option<u64>,
    /// The one attempt this confirmation authorized.
    #[serde(default)]
    pub consumed_by: Option<DispatchId>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct State {
    pub schema_version: u32,
    #[serde(default)]
    pub runs: Vec<RunRecord>,
    #[serde(default)]
    pub tasks: Vec<TaskRecord>,
    #[serde(default)]
    pub dispatches: Vec<DispatchRecord>,
    #[serde(default)]
    pub workers: Vec<WorkerRecord>,
    #[serde(default)]
    pub approvals: Vec<ApprovalRecord>,
    #[serde(default)]
    pub legacy_grants: Vec<LegacyGrantRecord>,
    /// Durable mailbox (phase 2 §4). Unprocessed messages survive a restart.
    #[serde(default)]
    pub messages: Vec<MessageRecord>,
    /// Durable questions and their validity state (phase 2 §4).
    #[serde(default)]
    pub questions: Vec<QuestionRecord>,
    /// Next enqueue sequence number; monotonic across restarts.
    #[serde(default)]
    pub next_enqueue_seq: u64,
    /// idempotency key -> entity, so retried requests replay instead of
    /// duplicating side effects.
    #[serde(default)]
    pub idempotency: HashMap<String, (IdemTarget, String)>,
    /// settle dedup: `settle:{dispatch}` -> outcome already recorded.
    #[serde(default)]
    pub settled: HashMap<String, DispatchOutcome>,
    /// Controlled per-task worktrees (§6 phase 3); records are kept after
    /// release so the path -> task/branch/base mapping survives deletion.
    #[serde(default)]
    pub worktrees: Vec<crate::worktree::WorktreeRecord>,
}

// ---------- store ----------

pub struct Store {
    dir: PathBuf,
    pub state: State,
    events: Vec<PersistedEvent>,
    next_seq: u64,
    events_file: std::fs::File,
}

impl Store {
    /// Open (or create) the store under `dir`. `dir` must already exist.
    pub fn open(dir: &Path) -> Result<Store, StoreError> {
        let state_path = dir.join("state.json");
        let events_path = dir.join("events.jsonl");

        let state = if state_path.exists() {
            let text = std::fs::read_to_string(&state_path)?;
            let state: State = serde_json::from_str(&text)
                .map_err(|e| StoreError::Corrupt(format!("{}: {e}", state_path.display())))?;
            if state.schema_version != SCHEMA_VERSION {
                return Err(StoreError::Corrupt(format!(
                    "schema_version {} != {}",
                    state.schema_version, SCHEMA_VERSION
                )));
            }
            state
        } else {
            // A log without a snapshot means a torn write — refuse rather than
            // replay half a history.
            if events_path.exists() {
                return Err(StoreError::Corrupt(format!(
                    "{} exists without {}",
                    events_path.display(),
                    state_path.display()
                )));
            }
            State { schema_version: SCHEMA_VERSION, ..State::default() }
        };

        // Replay/verify the event log: seqs must be 1..=N contiguous.
        let mut events = Vec::new();
        let mut next_seq = 1u64;
        if events_path.exists() {
            let text = std::fs::read_to_string(&events_path)?;
            for (i, line) in text.lines().enumerate() {
                if line.trim().is_empty() {
                    continue;
                }
                let ev: PersistedEvent = serde_json::from_str(line).map_err(|e| {
                    StoreError::Corrupt(format!("{} line {}: {e}", events_path.display(), i + 1))
                })?;
                if ev.seq != next_seq {
                    return Err(StoreError::Corrupt(format!(
                        "event seq gap: expected {next_seq}, found {}",
                        ev.seq
                    )));
                }
                next_seq += 1;
                events.push(ev);
            }
        }

        let events_file = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&events_path)?;

        Ok(Store { dir: dir.to_path_buf(), state, events, next_seq, events_file })
    }

    /// Atomically persist the snapshot (tmp + rename).
    pub fn persist(&mut self) -> Result<(), StoreError> {
        let tmp = self.dir.join("state.json.tmp");
        let text = serde_json::to_string_pretty(&self.state)
            .map_err(|e| StoreError::Serialize(e.to_string()))?;
        {
            let mut f = std::fs::File::create(&tmp)?;
            f.write_all(text.as_bytes())?;
            f.sync_all()?;
        }
        std::fs::rename(&tmp, self.dir.join("state.json"))?;
        Ok(())
    }

    /// Append one event: durable line first, then in-memory record. The seq is
    /// assigned here so log order == seq order.
    pub fn append_event(&mut self, event: KernelEvent) -> Result<PersistedEvent, StoreError> {
        let ev = PersistedEvent {
            seq: self.next_seq,
            ts_ms: crate::id::now_ms(),
            event,
        };
        let line = serde_json::to_string(&ev).map_err(|e| StoreError::Serialize(e.to_string()))?;
        self.events_file.write_all(line.as_bytes())?;
        self.events_file.write_all(b"\n")?;
        self.events_file.flush()?;
        self.next_seq += 1;
        self.events.push(ev.clone());
        Ok(ev)
    }

    /// Cursor read over the durable log. `cursor.0` is "events with seq <= n
    /// already seen"; returns everything after it, in order.
    pub fn events_since(&self, cursor: EventCursor) -> Vec<PersistedEvent> {
        self.events.iter().filter(|e| e.seq > cursor.0).cloned().collect()
    }

    pub fn latest_cursor(&self) -> EventCursor {
        EventCursor(self.next_seq.saturating_sub(1))
    }

    // ---- idempotency ----

    pub fn idem_lookup(&self, key: &IdempotencyKey) -> Option<(IdemTarget, String)> {
        self.state.idempotency.get(&key.0).cloned()
    }

    pub fn idem_insert(&mut self, key: &IdempotencyKey, target: IdemTarget, id: String) {
        self.state.idempotency.insert(key.0.clone(), (target, id));
    }

    // ---- settle dedup ----

    pub fn settle_key(dispatch: &DispatchId) -> String {
        format!("settle:{dispatch}")
    }

    pub fn settled_outcome(&self, dispatch: &DispatchId) -> Option<DispatchOutcome> {
        self.state.settled.get(&Self::settle_key(dispatch)).cloned()
    }

    pub fn mark_settled(&mut self, dispatch: &DispatchId, outcome: &DispatchOutcome) {
        self.state
            .settled
            .insert(Self::settle_key(dispatch), outcome.clone());
    }

    // ---- entity accessors (linear scans are fine at phase-1 scale) ----

    pub fn run(&self, id: &RunId) -> Option<&RunRecord> {
        self.state.runs.iter().find(|r| &r.id == id)
    }
    pub fn run_mut(&mut self, id: &RunId) -> Option<&mut RunRecord> {
        self.state.runs.iter_mut().find(|r| &r.id == id)
    }
    pub fn task(&self, id: &TaskId) -> Option<&TaskRecord> {
        self.state.tasks.iter().find(|t| &t.id == id)
    }
    pub fn task_mut(&mut self, id: &TaskId) -> Option<&mut TaskRecord> {
        self.state.tasks.iter_mut().find(|t| &t.id == id)
    }
    pub fn dispatch(&self, id: &DispatchId) -> Option<&DispatchRecord> {
        self.state.dispatches.iter().find(|d| &d.id == id)
    }
    pub fn dispatch_mut(&mut self, id: &DispatchId) -> Option<&mut DispatchRecord> {
        self.state.dispatches.iter_mut().find(|d| &d.id == id)
    }
    pub fn worker(&self, id: &WorkerId) -> Option<&WorkerRecord> {
        self.state.workers.iter().find(|w| &w.id == id)
    }
    pub fn worker_mut(&mut self, id: &WorkerId) -> Option<&mut WorkerRecord> {
        self.state.workers.iter_mut().find(|w| &w.id == id)
    }
    pub fn approval(&self, id: &ApprovalId) -> Option<&ApprovalRecord> {
        self.state.approvals.iter().find(|a| &a.id == id)
    }
    pub fn approval_mut(&mut self, id: &ApprovalId) -> Option<&mut ApprovalRecord> {
        self.state.approvals.iter_mut().find(|a| &a.id == id)
    }
    pub fn legacy_grant(&self, id: &LegacyGrantId) -> Option<&LegacyGrantRecord> {
        self.state.legacy_grants.iter().find(|g| &g.id == id)
    }
    pub fn legacy_grant_mut(&mut self, id: &LegacyGrantId) -> Option<&mut LegacyGrantRecord> {
        self.state.legacy_grants.iter_mut().find(|g| &g.id == id)
    }
    pub fn worktree(&self, id: &WorktreeId) -> Option<&crate::worktree::WorktreeRecord> {
        self.state.worktrees.iter().find(|w| &w.id == id)
    }
    pub fn worktree_mut(&mut self, id: &WorktreeId) -> Option<&mut crate::worktree::WorktreeRecord> {
        self.state.worktrees.iter_mut().find(|w| &w.id == id)
    }
    pub fn active_worktree_of_task(&self, task: &TaskId) -> Option<&crate::worktree::WorktreeRecord> {
        self.state.worktrees.iter().find(|w| {
            &w.task == task && w.status == crate::worktree::WorktreeStatus::Active
        })
    }
    pub fn message(&self, id: &MessageId) -> Option<&MessageRecord> {
        self.state.messages.iter().find(|m| &m.id == id)
    }
    pub fn message_mut(&mut self, id: &MessageId) -> Option<&mut MessageRecord> {
        self.state.messages.iter_mut().find(|m| &m.id == id)
    }
    pub fn question(&self, id: &QuestionId) -> Option<&QuestionRecord> {
        self.state.questions.iter().find(|q| &q.id == id)
    }
    pub fn question_mut(&mut self, id: &QuestionId) -> Option<&mut QuestionRecord> {
        self.state.questions.iter_mut().find(|q| &q.id == id)
    }
    pub fn messages_of_run(&self, run: &RunId) -> Vec<MessageRecord> {
        self.state.messages.iter().filter(|m| &m.run == run).cloned().collect()
    }
    pub fn messages_of_dispatch(&self, dispatch: &DispatchId) -> Vec<MessageRecord> {
        self.state
            .messages
            .iter()
            .filter(|m| m.dispatch.as_ref() == Some(dispatch))
            .cloned()
            .collect()
    }
    pub fn messages_for(&self, recipient: &Recipient) -> Vec<MessageRecord> {
        self.state
            .messages
            .iter()
            .filter(|m| &m.recipient == recipient)
            .cloned()
            .collect()
    }
    /// Messages nobody has finished handling yet — what a restarted
    /// coordinator must be able to fetch again.
    pub fn unprocessed_messages(&self, recipient: &Recipient) -> Vec<MessageRecord> {
        self.state
            .messages
            .iter()
            .filter(|m| &m.recipient == recipient && m.state.is_open())
            .cloned()
            .collect()
    }
    pub fn questions_of_dispatch(&self, dispatch: &DispatchId) -> Vec<QuestionRecord> {
        self.state
            .questions
            .iter()
            .filter(|q| q.dispatch.as_ref() == Some(dispatch))
            .cloned()
            .collect()
    }
    pub fn open_questions(&self) -> Vec<QuestionRecord> {
        self.state
            .questions
            .iter()
            .filter(|q| q.status == QuestionStatus::Open)
            .cloned()
            .collect()
    }
    /// Take the next enqueue sequence number (persisted with the snapshot).
    pub fn next_enqueue_seq(&mut self) -> u64 {
        let seq = self.state.next_enqueue_seq;
        self.state.next_enqueue_seq = seq + 1;
        seq
    }
    /// Messages that are still open for one run, oldest first.
    pub fn open_messages_of_run(&self, run: &RunId) -> Vec<MessageRecord> {
        let mut out: Vec<MessageRecord> = self
            .state
            .messages
            .iter()
            .filter(|m| &m.run == run && m.state == MessageState::Queued)
            .cloned()
            .collect();
        out.sort_by_key(|m| m.created_at_ms);
        out
    }

    pub fn tasks_of_run(&self, run: &RunId) -> Vec<TaskRecord> {
        self.state.tasks.iter().filter(|t| &t.run == run).cloned().collect()
    }
    pub fn dispatches_of_task(&self, task: &TaskId) -> Vec<DispatchRecord> {
        self.state.dispatches.iter().filter(|d| &d.task == task).cloned().collect()
    }
    pub fn dispatches_of_run(&self, run: &RunId) -> Vec<DispatchRecord> {
        let tasks: Vec<TaskId> = self
            .state
            .tasks
            .iter()
            .filter(|t| &t.run == run)
            .map(|t| t.id.clone())
            .collect();
        self.state
            .dispatches
            .iter()
            .filter(|d| tasks.contains(&d.task))
            .cloned()
            .collect()
    }
    pub fn workers_of_dispatch(&self, dispatch: &DispatchId) -> Vec<WorkerRecord> {
        self.state.workers.iter().filter(|w| &w.dispatch == dispatch).cloned().collect()
    }
    pub fn approvals_of_dispatch(&self, dispatch: &DispatchId) -> Vec<ApprovalRecord> {
        self.state
            .approvals
            .iter()
            .filter(|a| &a.dispatch == dispatch)
            .cloned()
            .collect()
    }

    /// Live (non-terminal) dispatches — the reconcile scan set.
    pub fn live_dispatches(&self) -> Vec<DispatchRecord> {
        self.state
            .dispatches
            .iter()
            .filter(|d| !d.status.is_terminal())
            .cloned()
            .collect()
    }

    pub fn dir(&self) -> &Path {
        &self.dir
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn snapshot_and_log_round_trip() {
        let dir = tempfile_dir();
        let mut store = Store::open(&dir).unwrap();
        store.state.runs.push(RunRecord {
            id: RunId::new(),
            goal: "g".into(),
            control_session: SessionId::new(),
            status: RunStatus::Active,
            frozen: false,
            created_at_ms: 1,
        });
        store.persist().unwrap();
        store.append_event(KernelEvent::RunCreated { run: RunId::new() }).unwrap();
        drop(store);

        let store = Store::open(&dir).unwrap();
        assert_eq!(store.state.runs.len(), 1);
        assert_eq!(store.events.len(), 1);
        assert_eq!(store.events_since(EventCursor(0)).len(), 1);
        assert!(store.events_since(store.latest_cursor()).is_empty());
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn corrupt_state_is_an_error_not_empty() {
        let dir = tempfile_dir();
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("state.json"), "{not json").unwrap();
        assert!(matches!(Store::open(&dir), Err(StoreError::Corrupt(_))));
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn seq_gap_in_log_is_corrupt() {
        let dir = tempfile_dir();
        let mut store = Store::open(&dir).unwrap();
        store.append_event(KernelEvent::StoreError { message: "a".into() }).unwrap();
        store.append_event(KernelEvent::StoreError { message: "b".into() }).unwrap();
        drop(store);
        // Rewrite the log with a gap.
        let path = dir.join("events.jsonl");
        let text = std::fs::read_to_string(&path).unwrap();
        let mut lines: Vec<&str> = text.lines().collect();
        lines.remove(0);
        std::fs::write(&path, lines.join("\n") + "\n").unwrap();
        assert!(matches!(Store::open(&dir), Err(StoreError::Corrupt(_))));
        std::fs::remove_dir_all(&dir).ok();
    }

    fn tempfile_dir() -> PathBuf {
        use std::sync::atomic::{AtomicU64, Ordering};
        static N: AtomicU64 = AtomicU64::new(0);
        let dir = std::env::temp_dir().join(format!(
            "eb-kernel-test-{}-{}-{}",
            std::process::id(),
            crate::id::now_ms(),
            N.fetch_add(1, Ordering::SeqCst)
        ));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }
}
