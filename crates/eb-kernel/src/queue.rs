//! Concurrency quota, queue order and dependency rules (FEAT#55 phase 2,
//! issue §3).
//!
//! Everything here is a pure function over records so the rules are testable
//! without a kernel: admission counts, the explicit queue order, and the
//! dependency verdict. Queue order is **never** the order tasks happen to sit
//! in a vector — it is computed from persisted fields only.

use crate::id::*;
use crate::states::TaskStatus;
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

/// Entry class. Rank is the primary queue key: an interactive chat turn is
/// admitted before team work, team work before unattended Scheduled runs.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum QueueClass {
    Chat,
    Team,
    Scheduled,
}

impl QueueClass {
    pub fn rank(self) -> u8 {
        match self {
            QueueClass::Chat => 0,
            QueueClass::Team => 1,
            QueueClass::Scheduled => 2,
        }
    }
}

impl Default for QueueClass {
    fn default() -> Self {
        QueueClass::Team
    }
}

/// Scheduling facts a task carries. `add_task` uses the default (no
/// dependencies, team class, one attempt); `add_task_with` sets them.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct TaskScheduling {
    /// Tasks that must reach `Settled` before this one becomes `Ready`.
    #[serde(default)]
    pub deps: Vec<TaskId>,
    #[serde(default)]
    pub class: QueueClass,
    /// Within a class, higher first. Ties fall back to enqueue order.
    #[serde(default)]
    pub priority: u8,
    /// Total attempts allowed, including the first. `1` means "no retry".
    #[serde(default = "one")]
    pub max_attempts: u32,
}

fn one() -> u32 {
    1
}

impl Default for TaskScheduling {
    fn default() -> Self {
        Self {
            deps: Vec::new(),
            class: QueueClass::default(),
            priority: 0,
            max_attempts: 1,
        }
    }
}

impl TaskScheduling {
    pub fn with_deps(deps: Vec<TaskId>) -> Self {
        Self { deps, ..Self::default() }
    }
}

/// Concurrency ceilings. `None` means "no ceiling at this level"; the shared
/// writable-directory rule (P0.4) is enforced separately and always applies.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ConcurrencyLimits {
    /// Dispatches holding resources across the whole data directory.
    #[serde(default)]
    pub global: Option<usize>,
    /// Per agent factory. `None` falls back to the factory's declared
    /// `AgentCapabilities::max_concurrent`.
    #[serde(default)]
    pub per_factory: Option<usize>,
    /// Workers per normalized working directory (any read/write mix).
    #[serde(default)]
    pub per_workdir: Option<usize>,
    /// A queued item waiting at least this long is promoted to the front class
    /// so a busy chat stream cannot starve Scheduled work forever.
    #[serde(default)]
    pub fairness_window_ms: Option<u64>,
}

impl Default for ConcurrencyLimits {
    fn default() -> Self {
        Self {
            global: None,
            per_factory: None,
            per_workdir: None,
            fairness_window_ms: None,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum QuotaScope {
    Global,
    Factory(String),
    Workdir(PathBuf),
}

impl std::fmt::Display for QuotaScope {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            QuotaScope::Global => write!(f, "global"),
            QuotaScope::Factory(id) => write!(f, "factory {id}"),
            QuotaScope::Workdir(dir) => write!(f, "workdir {}", dir.display()),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum QuotaError {
    Exceeded { scope: QuotaScope, limit: usize, holders: Vec<String> },
}

impl std::fmt::Display for QuotaError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            QuotaError::Exceeded { scope, limit, holders } => write!(
                f,
                "{scope} concurrency limit {limit} reached (held by {})",
                holders.join(", ")
            ),
        }
    }
}
impl std::error::Error for QuotaError {}

/// One resource-holding attempt, as far as quota is concerned.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Holding {
    pub dispatch: DispatchId,
    pub factory: String,
    pub workdir: PathBuf,
}

/// Check every quota level for one more attempt. Counting uses records that
/// still hold resources — an attempt whose exit is unconfirmed keeps its slot
/// (P0.2: unknown resources are never released).
pub fn check_quota(
    holdings: &[Holding],
    factory: &str,
    workdir: &Path,
    limits: &ConcurrencyLimits,
    declared_max_concurrent: Option<usize>,
) -> Result<(), QuotaError> {
    if let Some(limit) = limits.global {
        if holdings.len() >= limit {
            return Err(QuotaError::Exceeded {
                scope: QuotaScope::Global,
                limit,
                holders: holdings.iter().map(|h| h.dispatch.to_string()).collect(),
            });
        }
    }
    let factory_limit = limits.per_factory.or(declared_max_concurrent);
    if let Some(limit) = factory_limit {
        let same: Vec<String> = holdings
            .iter()
            .filter(|h| h.factory == factory)
            .map(|h| h.dispatch.to_string())
            .collect();
        if same.len() >= limit {
            return Err(QuotaError::Exceeded {
                scope: QuotaScope::Factory(factory.to_string()),
                limit,
                holders: same,
            });
        }
    }
    if let Some(limit) = limits.per_workdir {
        let dir = crate::approvals::normalize_dir(workdir);
        let same: Vec<String> = holdings
            .iter()
            .filter(|h| crate::approvals::normalize_dir(&h.workdir) == dir)
            .map(|h| h.dispatch.to_string())
            .collect();
        if same.len() >= limit {
            return Err(QuotaError::Exceeded {
                scope: QuotaScope::Workdir(dir),
                limit,
                holders: same,
            });
        }
    }
    Ok(())
}

/// One queue candidate: everything the order rule is allowed to look at.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Candidate {
    pub task: TaskId,
    pub class: QueueClass,
    pub priority: u8,
    /// Monotonic enqueue sequence — the only tie-break, so equal keys are FIFO
    /// across processes and restarts.
    pub enqueue_seq: u64,
    pub enqueued_at_ms: u64,
}

/// The explicit queue rule:
/// 1. an item that waited at least `fairness_window_ms` is promoted to the
///    front class (starvation guard);
/// 2. otherwise class rank — Chat, then Team, then Scheduled;
/// 3. higher `priority` first inside a class;
/// 4. oldest `enqueue_seq` first.
///
/// Returns a new vector; the input order is irrelevant by construction.
pub fn order_candidates(
    candidates: &[Candidate],
    now_ms: u64,
    fairness_window_ms: Option<u64>,
) -> Vec<Candidate> {
    let mut out: Vec<(u8, Candidate)> = candidates
        .iter()
        .map(|c| {
            let promoted = fairness_window_ms
                .map(|window| now_ms.saturating_sub(c.enqueued_at_ms) >= window)
                .unwrap_or(false);
            let class_key = if promoted { 0 } else { c.class.rank() };
            (class_key, c.clone())
        })
        .collect();
    out.sort_by(|(a_class, a), (b_class, b)| {
        a_class
            .cmp(b_class)
            .then(b.priority.cmp(&a.priority))
            .then(a.enqueue_seq.cmp(&b.enqueue_seq))
    });
    out.into_iter().map(|(_, c)| c).collect()
}

/// Dependency verdict for one task.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum DepVerdict {
    /// Every dependency settled: the task may become `Ready`.
    Ready,
    /// At least one dependency is still working.
    Waiting,
    /// A dependency ended without settling; the dependent task is blocked.
    Failed { dep: TaskId, status: TaskStatus },
    /// A dependency id that does not exist can never settle.
    Unknown { dep: TaskId },
}

/// Evaluate dependencies from task statuses. `status_of` returns `None` for an
/// id that is not in the store.
pub fn evaluate_deps(
    deps: &[TaskId],
    status_of: impl Fn(&TaskId) -> Option<TaskStatus>,
) -> DepVerdict {
    let mut waiting = false;
    for dep in deps {
        match status_of(dep) {
            None => return DepVerdict::Unknown { dep: dep.clone() },
            Some(TaskStatus::Settled) => {}
            Some(status) if status.is_terminal() => {
                return DepVerdict::Failed { dep: dep.clone(), status };
            }
            Some(_) => waiting = true,
        }
    }
    if waiting {
        DepVerdict::Waiting
    } else {
        DepVerdict::Ready
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn candidate(seq: u64, class: QueueClass, priority: u8, enqueued_at_ms: u64) -> Candidate {
        Candidate {
            task: TaskId::new(),
            class,
            priority,
            enqueue_seq: seq,
            enqueued_at_ms,
        }
    }

    #[test]
    fn order_is_class_then_priority_then_enqueue_never_input_order() {
        let chat = candidate(30, QueueClass::Chat, 0, 0);
        let team_old = candidate(10, QueueClass::Team, 0, 0);
        let team_high = candidate(20, QueueClass::Team, 5, 0);
        let scheduled = candidate(1, QueueClass::Scheduled, 9, 0);
        // Deliberately shuffled input: the result must not depend on it.
        let ordered = order_candidates(&[scheduled.clone(), team_old.clone(), chat.clone(), team_high.clone()], 100, None);
        assert_eq!(
            ordered.iter().map(|c| c.enqueue_seq).collect::<Vec<_>>(),
            vec![30, 20, 10, 1]
        );
    }

    #[test]
    fn fairness_window_promotes_a_starved_scheduled_item() {
        let chat = candidate(2, QueueClass::Chat, 0, 900);
        let scheduled = candidate(1, QueueClass::Scheduled, 0, 0);
        // Without the window the chat turn wins.
        let strict = order_candidates(&[chat.clone(), scheduled.clone()], 1_000, None);
        assert_eq!(strict[0].enqueue_seq, 2);
        // Once the scheduled item waited a full window it is promoted and,
        // being older, goes first.
        let fair = order_candidates(&[chat, scheduled], 1_000, Some(1_000));
        assert_eq!(fair[0].enqueue_seq, 1);
    }

    #[test]
    fn quota_counts_every_level_and_names_its_holders() {
        let holdings = vec![
            Holding { dispatch: DispatchId::new(), factory: "a".into(), workdir: "/w1".into() },
            Holding { dispatch: DispatchId::new(), factory: "a".into(), workdir: "/w2".into() },
        ];
        let limits = ConcurrencyLimits { global: Some(2), ..Default::default() };
        let err = check_quota(&holdings, "b", Path::new("/w3"), &limits, None).unwrap_err();
        assert!(matches!(err, QuotaError::Exceeded { scope: QuotaScope::Global, limit: 2, .. }));

        // The factory ceiling comes from the declared capability when unset.
        let err = check_quota(&holdings, "a", Path::new("/w3"), &ConcurrencyLimits::default(), Some(2))
            .unwrap_err();
        assert!(matches!(err, QuotaError::Exceeded { scope: QuotaScope::Factory(_), .. }));

        // An unrelated directory is still admitted under a per-workdir ceiling.
        let limits = ConcurrencyLimits { per_workdir: Some(1), ..Default::default() };
        assert!(check_quota(&holdings, "a", Path::new("/w3"), &limits, None).is_ok());
        assert!(check_quota(&holdings, "a", Path::new("/w1"), &limits, None).is_err());
    }

    #[test]
    fn dependency_verdicts_cover_waiting_failure_and_unknown() {
        let settled = TaskId::new();
        let running = TaskId::new();
        let failed = TaskId::new();
        let missing = TaskId::new();
        let status_of = |id: &TaskId| match id {
            id if *id == settled => Some(TaskStatus::Settled),
            id if *id == running => Some(TaskStatus::InProgress),
            id if *id == failed => Some(TaskStatus::Failed),
            _ => None,
        };
        assert_eq!(evaluate_deps(&[settled.clone()], status_of), DepVerdict::Ready);
        assert_eq!(
            evaluate_deps(&[settled.clone(), running.clone()], status_of),
            DepVerdict::Waiting
        );
        assert!(matches!(
            evaluate_deps(&[settled.clone(), failed.clone()], status_of),
            DepVerdict::Failed { .. }
        ));
        assert!(matches!(
            evaluate_deps(&[missing], status_of),
            DepVerdict::Unknown { .. }
        ));
        // No dependencies at all is trivially ready.
        assert_eq!(evaluate_deps(&[], status_of), DepVerdict::Ready);
    }
}
