//! Phase-1 state machines for Run / Task / Dispatch / Worker (FEAT#55 §4).
//!
//! Every transition goes through `transition()`; illegal moves are rejected
//! with [`TransitionError`] and never mutate state. Phase 2 extends the tables
//! (dependencies, retries, fairness); the event coverage required by P0.2 —
//! request-cancel / confirmed-cancel / exit / unconfirmed-exit / unknown —
//! is already here.

use serde::{Deserialize, Serialize};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum RunStatus {
    Created,
    Active,
    Cancelling,
    Cancelled,
    Completed,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum TaskStatus {
    Pending,
    /// Waiting on unmet dependencies or a shared-directory admission queue.
    Blocked,
    Ready,
    InProgress,
    /// The attempt's turn ended but the task needs a further conversation:
    /// it is alive, holds its resources, and resumes on the next instruction
    /// or answer (FEAT#55 phase 2 §2).
    AwaitingInput,
    Settled,
    Failed,
    Cancelled,
    /// Unknown execution state after owner crash or unconfirmed exit.
    /// Resolved only by `resolve_review`.
    NeedsReview,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum DispatchStatus {
    /// Intent persisted; spawn not yet confirmed. Crash here is indistinguishable
    /// from "spawn happened but the record did not" → NeedsReview on recover.
    Intent,
    Starting,
    Running,
    /// Turn boundary: the worker finished a turn and waits for a follow-up
    /// instruction or answer. Still an open attempt — it holds quota and
    /// directory admission, and a result from it still settles.
    AwaitingInput,
    Succeeded,
    Failed,
    CancelRequested,
    /// Cancel requested, grace elapsed, exit still unconfirmed.
    CancelUnconfirmed,
    /// Agent confirmed cancel AND resources exited.
    Cancelled,
    NeedsReview,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum WorkerStatus {
    Registered,
    Running,
    Exited,
    /// Exit could not be confirmed (pipe closed is not proof of death).
    ExitUnconfirmed,
    /// Cancel requested but no confirmation within grace.
    CancelUnconfirmed,
    NeedsReview,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TransitionError {
    pub object: &'static str,
    pub from: String,
    pub to: String,
}

impl std::fmt::Display for TransitionError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "illegal {} transition {} -> {}", self.object, self.from, self.to)
    }
}
impl std::error::Error for TransitionError {}

fn err(object: &'static str, from: impl std::fmt::Debug, to: impl std::fmt::Debug) -> TransitionError {
    TransitionError {
        object,
        from: format!("{from:?}"),
        to: format!("{to:?}"),
    }
}

fn allowed<T: PartialEq>(from: T, to: T, table: &[(T, T)]) -> bool {
    table.iter().any(|(a, b)| *a == from && *b == to)
}

const RUN_TABLE: &[(RunStatus, RunStatus)] = &[
    (RunStatus::Created, RunStatus::Active),
    (RunStatus::Created, RunStatus::Cancelled),
    (RunStatus::Active, RunStatus::Cancelling),
    (RunStatus::Active, RunStatus::Completed),
    (RunStatus::Active, RunStatus::Cancelled),
    (RunStatus::Cancelling, RunStatus::Cancelled),
    (RunStatus::Cancelling, RunStatus::Completed),
];

const TASK_TABLE: &[(TaskStatus, TaskStatus)] = &[
    (TaskStatus::Pending, TaskStatus::Ready),
    (TaskStatus::Pending, TaskStatus::Blocked),
    (TaskStatus::Pending, TaskStatus::Cancelled),
    (TaskStatus::Blocked, TaskStatus::Ready),
    (TaskStatus::Blocked, TaskStatus::Cancelled),
    (TaskStatus::Ready, TaskStatus::InProgress),
    (TaskStatus::Ready, TaskStatus::Blocked),   // DirPolicy::Queue park
    (TaskStatus::Ready, TaskStatus::Cancelled),
    (TaskStatus::InProgress, TaskStatus::Settled),
    (TaskStatus::InProgress, TaskStatus::Failed),
    (TaskStatus::InProgress, TaskStatus::Cancelled),
    (TaskStatus::InProgress, TaskStatus::NeedsReview),
    // Turn boundary: the task stays open while it waits for more input.
    (TaskStatus::InProgress, TaskStatus::AwaitingInput),
    (TaskStatus::AwaitingInput, TaskStatus::InProgress),
    (TaskStatus::AwaitingInput, TaskStatus::Settled),
    (TaskStatus::AwaitingInput, TaskStatus::Failed),
    (TaskStatus::AwaitingInput, TaskStatus::Cancelled),
    (TaskStatus::AwaitingInput, TaskStatus::NeedsReview),
    // Explicit retry: an operator/coordinator decision re-opens a failed task
    // under a NEW DispatchId (never a resurrection of the old attempt).
    (TaskStatus::Failed, TaskStatus::Ready),
    (TaskStatus::NeedsReview, TaskStatus::Ready),  // ConfirmedExited → retry allowed
    (TaskStatus::NeedsReview, TaskStatus::Failed), // Abandon
    // ConfirmedExited while the run can no longer dispatch (Cancelling /
    // terminal): a `Ready` task there could never start nor be cancelled.
    (TaskStatus::NeedsReview, TaskStatus::Cancelled),
    (TaskStatus::NeedsReview, TaskStatus::InProgress), // StillRunning adopted
];

const DISPATCH_TABLE: &[(DispatchStatus, DispatchStatus)] = &[
    (DispatchStatus::Intent, DispatchStatus::Starting),
    (DispatchStatus::Intent, DispatchStatus::Failed),       // spawn refused
    // Cancel recorded while `spawn()` is still in flight: `dispatch()` sees
    // it when the handle comes back and never takes the Running path.
    (DispatchStatus::Intent, DispatchStatus::CancelRequested),
    (DispatchStatus::Intent, DispatchStatus::NeedsReview),  // reconcile
    (DispatchStatus::Starting, DispatchStatus::Running),
    (DispatchStatus::Starting, DispatchStatus::Failed),
    (DispatchStatus::Starting, DispatchStatus::CancelRequested),
    (DispatchStatus::Starting, DispatchStatus::NeedsReview),
    (DispatchStatus::Running, DispatchStatus::Succeeded),
    (DispatchStatus::Running, DispatchStatus::Failed),
    (DispatchStatus::Running, DispatchStatus::CancelRequested),
    (DispatchStatus::Running, DispatchStatus::NeedsReview),  // reconcile / late unknown
    // Turn boundary: an ended turn is not an ended attempt.
    (DispatchStatus::Running, DispatchStatus::AwaitingInput),
    (DispatchStatus::AwaitingInput, DispatchStatus::Running),  // instruction/answer delivered
    (DispatchStatus::AwaitingInput, DispatchStatus::Succeeded),
    (DispatchStatus::AwaitingInput, DispatchStatus::Failed),
    (DispatchStatus::AwaitingInput, DispatchStatus::CancelRequested),
    (DispatchStatus::AwaitingInput, DispatchStatus::NeedsReview),
    (DispatchStatus::CancelRequested, DispatchStatus::Cancelled),
    (DispatchStatus::CancelRequested, DispatchStatus::CancelUnconfirmed),
    (DispatchStatus::CancelRequested, DispatchStatus::NeedsReview),
    (DispatchStatus::CancelUnconfirmed, DispatchStatus::NeedsReview),
    (DispatchStatus::CancelUnconfirmed, DispatchStatus::Cancelled), // late exit proof
    // Manual review resolution.
    (DispatchStatus::NeedsReview, DispatchStatus::Cancelled),   // ConfirmedExited→Abandon? see verdicts
    (DispatchStatus::NeedsReview, DispatchStatus::Running),     // StillRunning adopted
    (DispatchStatus::NeedsReview, DispatchStatus::Failed),      // Abandon
];

const WORKER_TABLE: &[(WorkerStatus, WorkerStatus)] = &[
    (WorkerStatus::Registered, WorkerStatus::Running),
    (WorkerStatus::Registered, WorkerStatus::Exited),
    // Cancel recorded while spawn was in flight and never confirmed in grace.
    (WorkerStatus::Registered, WorkerStatus::CancelUnconfirmed),
    (WorkerStatus::Registered, WorkerStatus::NeedsReview),
    (WorkerStatus::Running, WorkerStatus::Exited),
    (WorkerStatus::Running, WorkerStatus::ExitUnconfirmed),
    (WorkerStatus::Running, WorkerStatus::CancelUnconfirmed),
    (WorkerStatus::Running, WorkerStatus::NeedsReview),
    (WorkerStatus::ExitUnconfirmed, WorkerStatus::Exited),     // late proof
    (WorkerStatus::ExitUnconfirmed, WorkerStatus::NeedsReview),
    (WorkerStatus::CancelUnconfirmed, WorkerStatus::Exited),
    (WorkerStatus::CancelUnconfirmed, WorkerStatus::NeedsReview),
    (WorkerStatus::NeedsReview, WorkerStatus::Exited),
    (WorkerStatus::NeedsReview, WorkerStatus::Running),        // adopted
];

impl RunStatus {
    pub fn is_terminal(self) -> bool {
        matches!(self, RunStatus::Cancelled | RunStatus::Completed)
    }
    pub fn transition(self, to: RunStatus) -> Result<RunStatus, TransitionError> {
        if self == to {
            return Ok(self); // idempotent re-assert
        }
        if allowed(self, to, &RUN_TABLE) {
            Ok(to)
        } else {
            Err(err("run", self, to))
        }
    }
}

impl TaskStatus {
    pub fn is_terminal(self) -> bool {
        matches!(
            self,
            TaskStatus::Settled | TaskStatus::Failed | TaskStatus::Cancelled | TaskStatus::NeedsReview
        )
    }
    /// A task that follows the fate of its live dispatch attempt.
    pub fn rides_dispatch(self) -> bool {
        matches!(self, TaskStatus::InProgress | TaskStatus::AwaitingInput)
    }
    pub fn transition(self, to: TaskStatus) -> Result<TaskStatus, TransitionError> {
        if self == to {
            return Ok(self);
        }
        if allowed(self, to, &TASK_TABLE) {
            Ok(to)
        } else {
            Err(err("task", self, to))
        }
    }
}

impl DispatchStatus {
    pub fn is_terminal(self) -> bool {
        matches!(
            self,
            DispatchStatus::Succeeded
                | DispatchStatus::Failed
                | DispatchStatus::Cancelled
                | DispatchStatus::NeedsReview
        )
    }
    /// An attempt that may still be given work: an instruction or an answer is
    /// only deliverable while this holds (issue §4: a late answer must never
    /// resume an execution that can no longer run).
    pub fn is_executable(self) -> bool {
        matches!(
            self,
            DispatchStatus::Intent
                | DispatchStatus::Starting
                | DispatchStatus::Running
                | DispatchStatus::AwaitingInput
        )
    }
    /// Statuses that still occupy concurrency quota and directory admission.
    pub fn holds_resources(self) -> bool {
        matches!(
            self,
            DispatchStatus::Intent
                | DispatchStatus::Starting
                | DispatchStatus::Running
                | DispatchStatus::AwaitingInput
                | DispatchStatus::CancelRequested
                | DispatchStatus::CancelUnconfirmed
                | DispatchStatus::NeedsReview
        )
    }
    pub fn transition(self, to: DispatchStatus) -> Result<DispatchStatus, TransitionError> {
        if self == to {
            return Ok(self);
        }
        if allowed(self, to, &DISPATCH_TABLE) {
            Ok(to)
        } else {
            Err(err("dispatch", self, to))
        }
    }
}

impl WorkerStatus {
    pub fn is_terminal(self) -> bool {
        matches!(self, WorkerStatus::Exited | WorkerStatus::NeedsReview)
    }
    /// Only `Exited` releases quota and directory admission — an unconfirmed
    /// exit still occupies resources (P0.2).
    pub fn releases_resources(self) -> bool {
        self == WorkerStatus::Exited
    }
    pub fn transition(self, to: WorkerStatus) -> Result<WorkerStatus, TransitionError> {
        if self == to {
            return Ok(self);
        }
        if allowed(self, to, &WORKER_TABLE) {
            Ok(to)
        } else {
            Err(err("worker", self, to))
        }
    }
}

/// Result a worker reports for its dispatch attempt.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "outcome", rename_all = "snake_case")]
pub enum DispatchOutcome {
    Succeeded { output: String },
    Failed { reason: String },
}

/// Manual verdict for a `NeedsReview` dispatch (P0.2: unknown execution is
/// never auto-redispatched or auto-settled).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "verdict", rename_all = "snake_case")]
pub enum ReviewVerdict {
    /// Proven the original execution exited → task may be retried under a NEW
    /// DispatchId; the old attempt's late events are dropped by id.
    ConfirmedExited,
    /// Execution is verifiably still running → adopt and keep supervising.
    StillRunning,
    /// Give up on this attempt → task Failed.
    Abandon { reason: String },
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn illegal_transitions_are_rejected() {
        assert!(RunStatus::Cancelled.transition(RunStatus::Active).is_err());
        assert!(TaskStatus::Settled.transition(TaskStatus::Ready).is_err());
        assert!(DispatchStatus::Succeeded
            .transition(DispatchStatus::Running)
            .is_err());
        assert!(WorkerStatus::Exited.transition(WorkerStatus::Running).is_err());
    }

    #[test]
    fn dispatch_lifecycle_accepts_the_phase1_path() {
        let mut s = DispatchStatus::Intent;
        for to in [
            DispatchStatus::Starting,
            DispatchStatus::Running,
            DispatchStatus::CancelRequested,
            DispatchStatus::Cancelled,
        ] {
            s = s.transition(to).unwrap();
        }
        assert!(s.is_terminal());
    }

    #[test]
    fn unknown_states_hold_resources_until_proven_exited() {
        assert!(DispatchStatus::NeedsReview.holds_resources());
        assert!(DispatchStatus::CancelUnconfirmed.holds_resources());
        assert!(WorkerStatus::ExitUnconfirmed.releases_resources() == false);
        assert!(WorkerStatus::Exited.releases_resources());
    }

    #[test]
    fn cancel_recorded_while_spawn_is_in_flight_is_legal() {
        assert_eq!(
            DispatchStatus::Intent.transition(DispatchStatus::CancelRequested).unwrap(),
            DispatchStatus::CancelRequested
        );
        assert_eq!(
            WorkerStatus::Registered.transition(WorkerStatus::CancelUnconfirmed).unwrap(),
            WorkerStatus::CancelUnconfirmed
        );
    }

    #[test]
    fn an_unconfirmed_cancel_never_becomes_an_unconfirmed_exit() {
        // `CancelUnconfirmed → ExitUnconfirmed` is not an edge: a channel close
        // must not rewrite a worker that is already awaiting a cancel verdict.
        assert!(WorkerStatus::CancelUnconfirmed
            .transition(WorkerStatus::ExitUnconfirmed)
            .is_err());
        // A definite spawn failure still releases the worker record.
        assert_eq!(
            WorkerStatus::CancelUnconfirmed.transition(WorkerStatus::Exited).unwrap(),
            WorkerStatus::Exited
        );
    }

    #[test]
    fn a_reviewed_task_can_be_cancelled_when_its_run_can_no_longer_dispatch() {
        assert_eq!(
            TaskStatus::NeedsReview.transition(TaskStatus::Cancelled).unwrap(),
            TaskStatus::Cancelled
        );
    }
}
