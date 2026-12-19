//! Persistent event log + live fan-out with cursors (FEAT#55 §8).
//!
//! The append-only `events.jsonl` is the single source of truth: cursor reads
//! always come from it, so a slow or disconnected consumer loses nothing.
//! `subscribe()` is a best-effort accelerator — a bounded per-subscriber queue
//! that drops with a visible `LiveItem::Gap` marker rather than ever blocking
//! a worker thread. A gap marker is never persisted: a hole in the durable log
//! itself is corruption and fails `Store::open`.

use crate::id::*;
use crate::mailbox::MessageKind;
use crate::states::*;
use serde::{Deserialize, Serialize};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{mpsc, Arc, Mutex};
use std::time::Duration;

/// One durable log record. `seq` is assigned by the store, starts at 1 and is
/// gap-free; a gap in a cursor read means corruption, not missing events.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct PersistedEvent {
    pub seq: u64,
    pub ts_ms: u64,
    #[serde(flatten)]
    pub event: KernelEvent,
}

impl PersistedEvent {
    /// Cursor positioned *after* this event.
    pub fn next_cursor(&self) -> EventCursor {
        EventCursor(self.seq)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub struct EventCursor(pub u64);

/// Everything the kernel persists or broadcasts. Variants are data-only: no
/// secrets, no full tool payloads — audit metadata only (P0 contract §5).
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum KernelEvent {
    RunCreated { run: RunId },
    RunTransition { run: RunId, from: RunStatus, to: RunStatus },
    TaskAdded { task: TaskId, run: RunId },
    TaskTransition { task: TaskId, from: TaskStatus, to: TaskStatus },
    DispatchIntent { dispatch: DispatchId, task: TaskId, worker: WorkerId },
    DispatchTransition {
        dispatch: DispatchId,
        from: DispatchStatus,
        to: DispatchStatus,
    },
    DispatchSettled {
        dispatch: DispatchId,
        outcome: DispatchOutcome,
    },
    WorkerTransition {
        worker: WorkerId,
        from: WorkerStatus,
        to: WorkerStatus,
    },
    WorkerEvent { dispatch: DispatchId, detail: String },
    ApprovalRequested {
        approval: ApprovalId,
        dispatch: DispatchId,
        scope_summary: String,
    },
    ApprovalResolved {
        approval: ApprovalId,
        decision: String,
    },
    ApprovalInvalidated { approval: ApprovalId, reason: String },
    /// A legacy `AllowPlan` approval was migrated into a re-confirmation
    /// question. It authorizes nothing until the user answers it (P0.3).
    LegacyGrantMigrated {
        grant: LegacyGrantId,
        plan_id: String,
        scope_summary: String,
    },
    LegacyGrantConfirmed { grant: LegacyGrantId, scope_summary: String },
    LegacyGrantRejected { grant: LegacyGrantId, reason: String },
    /// The one-shot re-confirmation was spent by exactly one attempt.
    LegacyGrantConsumed { grant: LegacyGrantId, dispatch: DispatchId },
    CancelRequested { target: String },
    SessionClosed { session: SessionId, kind: String },
    /// Manual review of an unknown-execution dispatch.
    ReviewRequired { dispatch: DispatchId },
    ReviewResolved { dispatch: DispatchId, verdict: ReviewVerdict },
    /// The attempt is settled but its worker could not be proven exited. This
    /// is NOT a reviewable dispatch: the outcome stands, only the resource
    /// release stays unknown (FEAT#55 §4.4).
    WorkerExitUnconfirmed { dispatch: DispatchId, worker: WorkerId },
    /// An event arrived for a dispatch already superseded/settled.
    LateEventDropped { dispatch: DispatchId },
    /// New owner finished reconciling leftover state after a crash.
    OwnerReconciled { reviews: usize, frozen_runs: usize },
    AdmissionConflict { task: TaskId, holders: Vec<String> },
    /// The kernel bound an isolated worktree to a task (§6 phase 3).
    WorktreeAllocated {
        worktree: WorktreeId,
        task: TaskId,
        run: RunId,
        path: String,
        branch: String,
    },
    /// Automatic worktree allocation failed and the task fell back to the
    /// existing conflict handling (e.g. parking Blocked under Queue).
    WorktreeAllocationFailed {
        task: TaskId,
        run: RunId,
        reason: String,
    },
    /// A worktree was released with the task; `reclaimed` is false when
    /// uncommitted or unmerged work forced it to be retained.
    WorktreeReleased {
        worktree: WorktreeId,
        task: TaskId,
        reclaimed: bool,
        #[serde(default)]
        reason: Option<String>,
    },
    StoreError { message: String },
    // ---------- phase 2: mailbox, questions, queue, audit ----------
    /// A message became durable. Delivery, read, handling and settlement are
    /// separate events on purpose (issue §4).
    MessageQueued {
        message: MessageId,
        run: RunId,
        kind: MessageKind,
        recipient: String,
    },
    MessageDelivered { message: MessageId, attempts: u32 },
    MessageRead { message: MessageId },
    MessageHandled { message: MessageId },
    MessageSettled { message: MessageId },
    MessageDropped { message: MessageId, reason: String },
    QuestionAsked { question: QuestionId, dispatch: Option<DispatchId> },
    QuestionAnswered { question: QuestionId, dispatch: Option<DispatchId> },
    QuestionInvalidated { question: QuestionId, reason: String },
    QuestionExpired { question: QuestionId },
    /// An answer arrived for a question whose attempt can no longer act on it.
    /// It is audited and dropped — it never resumes execution.
    LateAnswerDropped { question: QuestionId, reason: String },
    /// The coordinator was told there is unprocessed mail. A wake never
    /// dispatches anything by itself.
    CoordinatorWoken { run: RunId, message: Option<MessageId> },
    /// Turn boundary: the attempt stays open and waits for more input.
    TurnEnded { dispatch: DispatchId },
    TurnResumed { dispatch: DispatchId },
    QuotaRefused { task: TaskId, scope: String, limit: usize },
    /// An operator/coordinator reopened a failed task for another attempt.
    TaskRetryRequested { task: TaskId, attempt: u32 },
    /// A task was parked because a dependency did not settle.
    DependencyBlocked { task: TaskId, reason: String },
    /// One entry-point call, allowed or refused. Every entry (kernel API, CLI,
    /// MCP) records the same identity binding, so no entry can act unaudited.
    EntryAudited {
        op: String,
        target: String,
        session: SessionId,
        kind: String,
        allowed: bool,
        #[serde(default)]
        reason: Option<String>,
    },
}

/// Live delivery item. `Gap` is synthesized for a lagging subscriber only; the
/// durable log never has holes — a real seq gap fails `Store::open`.
#[derive(Clone, Debug)]
pub enum LiveItem {
    Event(PersistedEvent),
    Gap { dropped: u64 },
}

/// Best-effort live stream. Slow consumers see `LiveItem::Gap`, never block
/// the producer.
pub struct EventReader {
    rx: mpsc::Receiver<LiveItem>,
    dropped: Arc<AtomicU64>,
}

impl EventReader {
    pub fn try_recv(&self) -> Result<LiveItem, mpsc::TryRecvError> {
        self.rx.try_recv()
    }
    pub fn recv_timeout(&self, timeout: Duration) -> Result<LiveItem, mpsc::RecvTimeoutError> {
        self.rx.recv_timeout(timeout)
    }
    /// Events lost by THIS subscriber since subscribe (visible drop policy).
    pub fn dropped(&self) -> u64 {
        self.dropped.load(Ordering::SeqCst)
    }
}

/// Fan-out half owned by `Inner`. Publishing never blocks: `try_send` only.
pub(crate) struct EventBus {
    subs: Mutex<Vec<Arc<SubscriberShared>>>,
}

struct SubscriberShared {
    tx: mpsc::SyncSender<LiveItem>,
    dropped: Arc<AtomicU64>,
    lagging: Arc<AtomicBool>,
}

impl EventBus {
    pub fn new() -> Self {
        Self { subs: Mutex::new(Vec::new()) }
    }

    pub fn subscribe(&self, capacity: usize) -> EventReader {
        let (tx, rx) = mpsc::sync_channel(capacity.max(1));
        let shared = Arc::new(SubscriberShared {
            tx,
            dropped: Arc::new(AtomicU64::new(0)),
            lagging: Arc::new(AtomicBool::new(false)),
        });
        self.subs.lock().unwrap().push(shared.clone());
        EventReader {
            rx,
            dropped: shared.dropped.clone(),
        }
    }

    /// Publish one persisted event to every live subscriber.
    pub fn publish(&self, event: &PersistedEvent) {
        let item = LiveItem::Event(event.clone());
        let mut subs = self.subs.lock().unwrap();
        subs.retain(|shared| {
            // If the subscriber lagged, announce the gap before the new event.
            // A full queue keeps `lagging` set so the gap is retried on the
            // next publish; a disconnected reader is pruned.
            if shared.lagging.load(Ordering::SeqCst) {
                let dropped = shared.dropped.load(Ordering::SeqCst);
                match shared.tx.try_send(LiveItem::Gap { dropped }) {
                    Ok(()) => {
                        shared.dropped.store(0, Ordering::SeqCst);
                        shared.lagging.store(false, Ordering::SeqCst);
                    }
                    Err(mpsc::TrySendError::Full(_)) => {}
                    Err(mpsc::TrySendError::Disconnected(_)) => return false,
                }
            }
            match shared.tx.try_send(item.clone()) {
                Ok(()) => true,
                Err(mpsc::TrySendError::Full(_)) => {
                    shared.dropped.fetch_add(1, Ordering::SeqCst);
                    shared.lagging.store(true, Ordering::SeqCst);
                    true
                }
                Err(mpsc::TrySendError::Disconnected(_)) => false,
            }
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ev(seq: u64) -> PersistedEvent {
        PersistedEvent {
            seq,
            ts_ms: seq,
            event: KernelEvent::StoreError { message: format!("e{seq}") },
        }
    }

    #[test]
    fn slow_subscriber_sees_gap_and_never_blocks_publisher() {
        let bus = EventBus::new();
        let reader = bus.subscribe(2);
        for seq in 1..=10u64 {
            bus.publish(&ev(seq)); // must not block even though capacity is 2
        }
        // Drain what fit, then publish once more: the lagging flag delivers a
        // visible Gap marker before the new event.
        while reader.try_recv().is_ok() {}
        bus.publish(&ev(11));
        match reader.recv_timeout(Duration::from_secs(1)).unwrap() {
            LiveItem::Gap { dropped } => assert!(dropped > 0),
            LiveItem::Event(e) => panic!("expected gap first, got event {}", e.seq),
        }
        // Whatever else arrives, the publisher never blocked and drops are counted.
        assert!(reader.dropped() <= 10);
    }

    #[test]
    fn fast_subscriber_gets_everything_in_order() {
        let bus = EventBus::new();
        let reader = bus.subscribe(64);
        for seq in 1..=5u64 {
            bus.publish(&ev(seq));
        }
        for seq in 1..=5u64 {
            match reader.recv_timeout(Duration::from_secs(1)).unwrap() {
                LiveItem::Event(e) => assert_eq!(e.seq, seq),
                LiveItem::Gap { .. } => panic!("unexpected gap"),
            }
        }
    }
}
