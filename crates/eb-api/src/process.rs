//! Managed child processes (Sidecars) — a host-internal contract.
//!
//! Replaces ad-hoc `std::process::Command` + global `static CHILD` patterns:
//! one [`ProcessSupervisor`] owns every plugin-spawned process, guarantees
//! stderr is drained asynchronously (an undrained pipe fills in a few KB and
//! deadlocks the child), and cascades kills to the whole process group / job
//! object when the host exits.
//!
//! Like the rest of `eb-api` this is **not** an external-plugin contract:
//! out-of-process plugins are themselves managed through the same primitive
//! by the host's ext loader.

use std::path::PathBuf;
use std::sync::Arc;

use rutis::{CordisError, Ctx, TypeKey};

/// How to launch one managed child.
#[derive(Clone, Debug)]
pub struct SidecarSpec {
    /// Diagnostic name, e.g. "evoqa-browser-driver". Used in logs and in
    /// [`ManagedProcessInfo`].
    pub name: String,
    pub program: PathBuf,
    pub args: Vec<String>,
    pub env: Vec<(String, String)>,
    /// Working directory for the child. `None` inherits the host's cwd, which
    /// is unpredictable for a plugin — pass the plugin root instead.
    pub cwd: Option<PathBuf>,
    /// Kill the whole process group / job object when the host exits or
    /// crashes, not just the direct child.
    pub kill_on_host_exit: bool,
}

/// Opaque handle to a running managed process.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct ManagedPid(pub u64);

/// A managed child plus the protocol pipes the caller owns. `stderr` is
/// always drained by the supervisor itself (to the plugin log); it is never
/// handed out, so a chatty child cannot deadlock on a full pipe.
pub struct ManagedChild {
    pub pid: ManagedPid,
    pub stdin: Option<std::process::ChildStdin>,
    pub stdout: Option<std::process::ChildStdout>,
}

/// One row of [`ProcessSupervisor::list_managed`].
#[derive(Clone, Debug)]
pub struct ManagedProcessInfo {
    pub pid: ManagedPid,
    pub plugin_id: String,
    pub name: String,
    /// `true` while the child has not been reaped.
    pub running: bool,
}

/// The single supervisor the host injects at mount. Implementations must:
///
/// * spawn with piped `stdin`/`stdout`/`stderr` and drain `stderr`
///   asynchronously to `~/.evobuddy/logs/<name>.log` — a child whose stderr
///   pipe fills blocks on write and looks like a hang;
/// * place the child in its own process group (Unix `setpgid`) or job object
///   (Windows `JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE`) when
///   `kill_on_host_exit` is set, so `stop`/host-exit reaps the whole tree;
/// * be safe to call from any thread.
pub trait ProcessSupervisor: Send + Sync + 'static {
    /// Spawn and forget the pipes: for children that speak over their own
    /// socket (e.g. the rutis live bridge). `stderr` is still drained.
    fn spawn_managed(&self, plugin_id: &str, spec: SidecarSpec) -> Result<ManagedPid, String>;
    /// Spawn and hand `stdin`/`stdout` to the caller: for stdio-protocol
    /// plugins (the ext loader's NDJSON channel).
    fn spawn_channel(
        &self,
        plugin_id: &str,
        spec: SidecarSpec,
    ) -> Result<ManagedChild, String>;
    fn stop_managed(&self, pid: ManagedPid) -> Result<(), String>;
    fn list_managed(&self, plugin_id: &str) -> Vec<ManagedProcessInfo>;
    /// Ask one child directly whether it is still alive, reaping it if it
    /// exited. This is the only liveness question that does not depend on a
    /// pipe closing: a plugin that leaves its stdout open in a grandchild keeps
    /// an otherwise dead process looking connected.
    ///
    /// `None` means "this supervisor cannot say", which callers must read as
    /// *no evidence* rather than as a death notice. It is also the default, so
    /// an implementation that never learned to poll simply never answers.
    fn poll_managed(&self, _pid: ManagedPid) -> Option<bool> {
        None
    }
}

fn supervisor_key() -> TypeKey {
    TypeKey::of::<dyn ProcessSupervisor>()
}

/// The host provides the one supervisor implementation before plugins mount.
pub fn provide_supervisor(
    ctx: &Ctx,
    supervisor: Arc<dyn ProcessSupervisor>,
) -> Result<rutis::Disposer, CordisError> {
    ctx.provide_as::<dyn ProcessSupervisor>(supervisor_key(), supervisor)
}

/// Read the supervisor, wherever the host provided it.
pub fn supervisor(ctx: &Ctx) -> Option<Arc<dyn ProcessSupervisor>> {
    ctx.get_as::<dyn ProcessSupervisor>(supervisor_key())
}
