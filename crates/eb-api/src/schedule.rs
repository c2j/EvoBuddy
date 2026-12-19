//! Host scheduling capability — a plugin expresses intent, the host executes.
//!
//! Plugins never write `scheduled.json` and never run the schedule ticker.
//! They translate a user's request on a plugin page into a [`ScheduleIntent`]
//! and hand it to the host-provided [`ScheduleService`]. A successful call
//! returns only after the intent is persisted, so callers cannot mistake "no
//! error" for "scheduled".
//!
//! Like [`crate::process`] this is a host-internal contract: out-of-process
//! plugins do not link `eb-api`.

use std::fmt;
use std::sync::Arc;

use rutis::{CordisError, Ctx, TypeKey};

/// Stable identifier of one persisted schedule entry.
#[derive(Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct PlanId(String);

impl PlanId {
    pub fn new(id: impl Into<String>) -> Self {
        Self(id.into())
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for PlanId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// Which conversations a scheduled task may see when it runs.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ScheduleScope {
    Task,
    Cross,
}

impl ScheduleScope {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Task => "task",
            Self::Cross => "cross",
        }
    }
}

/// What a plugin asks the host to schedule. The host owns how, when, and with
/// what retries/approval it runs.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ScheduleIntent {
    /// Register one prompt task to run once after `delay_secs` seconds.
    Once {
        title: String,
        prompt: String,
        delay_secs: u64,
        scope: ScheduleScope,
    },
}

/// Why [`ScheduleService::schedule`] did not persist the intent.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ScheduleError {
    /// Another process currently holds the schedule state lock. Nothing was
    /// written; the caller may retry later.
    LockContention,
    /// The intent was rejected before touching any files.
    InvalidRequest(String),
    /// Locking or writing the schedule state failed. Existing state was left
    /// in place where possible, and nothing was scheduled.
    PersistenceFailed(String),
}

impl fmt::Display for ScheduleError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::LockContention => f.write_str("schedule files are busy"),
            Self::InvalidRequest(reason) => write!(f, "invalid schedule request: {reason}"),
            Self::PersistenceFailed(reason) => write!(f, "could not persist schedule: {reason}"),
        }
    }
}

impl std::error::Error for ScheduleError {}

/// The host-provided scheduler. Implementations must persist before returning
/// `Ok`, and must be safe to call from any thread.
pub trait ScheduleService: Send + Sync + 'static {
    fn schedule(&self, intent: ScheduleIntent) -> Result<PlanId, ScheduleError>;
}

fn schedule_service_key() -> TypeKey {
    TypeKey::of::<dyn ScheduleService>()
}

/// The host provides the one schedule service before plugins mount.
pub fn provide_schedule_service(
    ctx: &Ctx,
    service: Arc<dyn ScheduleService>,
) -> Result<rutis::Disposer, CordisError> {
    ctx.provide_as::<dyn ScheduleService>(schedule_service_key(), service)
}

/// Read the schedule service, wherever the host provided it.
pub fn schedule_service(ctx: &Ctx) -> Option<Arc<dyn ScheduleService>> {
    ctx.get_as::<dyn ScheduleService>(schedule_service_key())
}
