//! The host's one [`eb_api::process::ProcessSupervisor`].
//!
//! Every managed child is spawned with piped stdio; `stderr` is drained by a
//! dedicated thread into `~/.evobuddy/logs/` so a chatty child can never
//! deadlock on a full pipe buffer. `kill_on_host_exit` children get their own
//! process group (Unix) or job object (Windows) so stopping the host reaps
//! the whole tree, not just the direct child.
//!
//! All `clone()` calls happen on one thread that never exits, because
//! `PR_SET_PDEATHSIG` is armed against the *thread* that spawned the child,
//! not against the process: a spawn from a helper thread that returns right
//! away hands the host's own plugin a SIGKILL seconds after a clean handshake.

use std::collections::HashMap;
use std::io::{BufRead, BufReader, Read, Write};
use std::path::PathBuf;
use std::process::{Child, ChildStderr, ChildStdin, ChildStdout, Command, Stdio};
use std::sync::{mpsc, Arc, Mutex, OnceLock};

use eb_api::process::{
    ManagedChild, ManagedPid, ManagedProcessInfo, ProcessSupervisor, SidecarSpec,
};

struct Entry {
    plugin_id: String,
    name: String,
    child: Mutex<Child>,
    kill_on_exit: bool,
    /// Process-group id (Unix) or job handle (Windows) used for cascade kills.
    /// Taken out exactly once, so a handle is never closed twice.
    group: Mutex<Option<u64>>,
    /// Which thread actually forked this child. See the module doc.
    spawned_on: std::thread::ThreadId,
    /// Descendant tracker for children that lead their own process group.
    tree: Mutex<Option<eb_plugin_acp_agent::ProcessTree>>,
}

pub struct HostSupervisor {
    inner: Mutex<Inner>,
}

struct Inner {
    next: u64,
    children: HashMap<ManagedPid, Entry>,
}

/// A spawn request handed to the dedicated spawner thread.
struct SpawnJob {
    plugin_id: String,
    spec: SidecarSpec,
    keep_stdio: bool,
    reply: mpsc::Sender<Result<Spawned, String>>,
}

struct Spawned {
    child: Child,
    name: String,
    kill_on_exit: bool,
    group: Option<u64>,
    stdin: Option<ChildStdin>,
    stdout: Option<ChildStdout>,
    spawned_on: std::thread::ThreadId,
    tree: Option<eb_plugin_acp_agent::ProcessTree>,
}

/// The one supervisor the host created, for shutdown paths that cannot
/// reach the `Host` struct (the GTK `connect_shutdown` closure).
static ACTIVE: OnceLock<Arc<HostSupervisor>> = OnceLock::new();

/// Kill every managed child of the active supervisor, if one was mounted.
pub fn shutdown_active() {
    if let Some(supervisor) = ACTIVE.get() {
        supervisor.shutdown();
    }
}

/// The supervisor mounted by the running host, for transfer quiescence.
pub fn active() -> Option<Arc<HostSupervisor>> {
    ACTIVE.get().cloned()
}

impl HostSupervisor {
    pub fn new() -> Arc<Self> {
        let supervisor = Arc::new(Self {
            inner: Mutex::new(Inner {
                next: 1,
                children: HashMap::new(),
            }),
        });
        // Started on first use so the thread outlives every supervisor.
        let _ = spawner();
        let _ = ACTIVE.set(supervisor.clone());
        supervisor
    }

    /// Kill every managed child. Called on application shutdown; children
    /// with `kill_on_exit` are also covered by their process group / job
    /// object if the host dies without running this.
    pub fn shutdown(&self) {
        let pids: Vec<ManagedPid> = {
            let inner = self.inner.lock().unwrap();
            inner.children.keys().copied().collect()
        };
        for pid in pids {
            // `stop_managed` owns the cascade kill and takes the group with it,
            // so a job handle is closed exactly once.
            let _ = self.stop_managed(pid);
        }
    }

    /// Forks on the calling thread, so every caller hands its job to
    /// [`spawner_loop`] instead: see the module doc for why the identity of the
    /// forking thread is load-bearing.
    fn spawn(
        &self,
        plugin_id: &str,
        spec: SidecarSpec,
        keep_stdio: bool,
    ) -> Result<(ManagedPid, Option<ChildStdin>, Option<ChildStdout>), String> {
        if crate::state::transfer_freeze_active() {
            return Err(
                "host source is frozen for transfer; managed child spawn refused".to_string(),
            );
        }
        let (reply, replies) = mpsc::channel();
        spawner()
            .send(SpawnJob {
                plugin_id: plugin_id.to_string(),
                spec,
                keep_stdio,
                reply,
            })
            .map_err(|_| "the process spawner thread is gone".to_string())?;
        // No timeout here: a spawn that panics drops its reply sender, and
        // `Disconnected` fails the call the same way.
        let spawned = replies
            .recv()
            .map_err(|_| "the process spawner thread died mid-spawn")??;
        let mut pending = Some(spawned);
        let mut stdio: Option<(Option<ChildStdin>, Option<ChildStdout>)> = None;
        let mut inner = self.inner.lock().unwrap();
        let pid = crate::state::with_unfrozen(|| {
            let spawned = pending
                .take()
                .expect("spawned child is present while inserting");
            stdio = Some((spawned.stdin, spawned.stdout));
            let id = ManagedPid(inner.next);
            inner.next += 1;
            inner.children.insert(
                id,
                Entry {
                    plugin_id: plugin_id.to_string(),
                    name: spawned.name,
                    child: Mutex::new(spawned.child),
                    kill_on_exit: spawned.kill_on_exit,
                    group: Mutex::new(spawned.group),
                    spawned_on: spawned.spawned_on,
                    tree: Mutex::new(spawned.tree),
                },
            );
            id
        });
        drop(inner);
        match pid {
            Ok(pid) => {
                let (stdin, stdout) = stdio.expect("stdio captured during insertion");
                Ok((pid, stdin, stdout))
            }
            Err(error) => {
                if let Some(mut spawned) = pending.take() {
                    if let Some(tree) = spawned.tree.take() {
                        tree.terminate();
                    }
                    let _ = spawned.child.kill();
                    let _ = spawned.child.wait();
                }
                Err(error)
            }
        }
    }
}

impl ProcessSupervisor for HostSupervisor {
    fn spawn_managed(&self, plugin_id: &str, spec: SidecarSpec) -> Result<ManagedPid, String> {
        self.spawn(plugin_id, spec, false).map(|(pid, _, _)| pid)
    }

    fn spawn_channel(
        &self,
        plugin_id: &str,
        spec: SidecarSpec,
    ) -> Result<ManagedChild, String> {
        let (pid, stdin, stdout) = self.spawn(plugin_id, spec, true)?;
        Ok(ManagedChild { pid, stdin, stdout })
    }

    fn stop_managed(&self, pid: ManagedPid) -> Result<(), String> {
        let (group, kill_on_exit, tree) = {
            let inner = self.inner.lock().unwrap();
            let Some(entry) = inner.children.get(&pid) else {
                return Err(format!("no managed process {pid:?}"));
            };
            // Take, never copy: a Windows job handle closed twice can hit an
            // unrelated object once the value is recycled, and a group that was
            // already used must not outlive its process.
            let mut group = entry.group.lock().unwrap();
            let tree = entry.tree.lock().unwrap().clone();
            (group.take(), entry.kill_on_exit, tree)
        };
        if let Some(tree) = &tree {
            // Refresh and signal the tracked descendants while the root is
            // still alive, so escaped children cannot slip out between the
            // killpg and the tracker's next scan.
            tree.terminate();
        }
        if kill_on_exit {
            cascade_kill(group);
        }
        {
            let inner = self.inner.lock().unwrap();
            if let Some(entry) = inner.children.get(&pid) {
                if let Ok(mut child) = entry.child.lock() {
                    let _ = child.kill();
                }
            }
        }
        let _ = self.wait_quiet(pid, std::time::Duration::from_secs(3));
        self.inner.lock().unwrap().children.remove(&pid);
        Ok(())
    }

    fn list_managed(&self, plugin_id: &str) -> Vec<ManagedProcessInfo> {
        let inner = self.inner.lock().unwrap();
        let mut rows = Vec::new();
        for (pid, entry) in inner.children.iter() {
            if entry.plugin_id != plugin_id {
                continue;
            }
            // `try_wait` reaps a finished child, which hands its pid back to the
            // kernel. Drop the recorded group on that same lock so no later
            // cascade can signal a recycled id.
            let exited = entry
                .child
                .lock()
                .map(|mut child| child.try_wait().ok().flatten().is_some())
                .unwrap_or(true);
            if exited {
                if let Ok(mut group) = entry.group.lock() {
                    *group = None;
                }
                if let Ok(mut tree) = entry.tree.lock() {
                    if let Some(tree) = tree.take() {
                        tree.detach();
                    }
                }
            }
            rows.push(ManagedProcessInfo {
                pid: *pid,
                plugin_id: entry.plugin_id.clone(),
                name: entry.name.clone(),
                running: !exited,
            });
        }
        rows
    }

    fn poll_managed(&self, pid: ManagedPid) -> Option<bool> {
        // One hold of `inner` across the poll: `try_wait` is `waitpid` with
        // `WNOHANG`, so the child lock is held for microseconds and the
        // eviction below cannot race a second reporter of the same exit.
        let mut inner = self.inner.lock().unwrap();
        let Some(entry) = inner.children.get(&pid) else {
            // Already stopped, or already reaped by this method. A pid that is
            // not in the table cannot be a live child.
            return Some(false);
        };
        let exited = entry
            .child
            .lock()
            .map(|mut child| child.try_wait().ok().flatten().is_some())
            .unwrap_or(true);
        if exited {
            // Same rule as `list_managed`: the pid is back in the kernel's pool,
            // so its group must not outlive it, and the entry leaves the table
            // so a self-exited plugin stops being counted as managed at all.
            if let Ok(mut group) = entry.group.lock() {
                *group = None;
            }
            if let Ok(mut tree) = entry.tree.lock() {
                if let Some(tree) = tree.take() {
                    tree.detach();
                }
            }
            inner.children.remove(&pid);
        }
        Some(!exited)
    }
}

impl HostSupervisor {
    /// Stop every managed child and return verified stop evidence. Fails
    /// closed if any root pid or process group survives the stop deadline.
    pub fn quiesce_all(&self) -> Result<Vec<eb_transfer::ProcessStopEvidence>, String> {
        let snapshot: Vec<(
            ManagedPid,
            u32,
            Option<u64>,
            String,
            Option<eb_plugin_acp_agent::ProcessTree>,
        )> = {
            let inner = self.inner.lock().unwrap();
            inner
                .children
                .iter()
                .map(|(id, entry)| {
                    let root = entry
                        .child
                        .lock()
                        .map(|child| child.id())
                        .unwrap_or(0);
                    let group = *entry.group.lock().unwrap();
                    let tree = entry.tree.lock().unwrap().clone();
                    (*id, root, group, entry.name.clone(), tree)
                })
                .collect()
        };
        #[cfg(not(unix))]
        if !snapshot.is_empty() {
            return Err(
                "verified managed-process stop evidence is not implemented on this platform"
                    .to_string(),
            );
        }
        #[cfg(unix)]
        if let Some((_, root_pid, group, name, tree)) = snapshot
            .iter()
            .find(|(_, _, group, _, tree)| group.is_none() || tree.is_none())
        {
            return Err(format!(
                "managed process '{name}' pid {root_pid} group {group:?} has no tracked process tree; cannot verify descendant stop"
            ));
        }
        let mut reports: Vec<eb_transfer::ProcessStopEvidence> = Vec::new();
        for (id, root_pid, group, name, tree) in snapshot {
            #[cfg(unix)]
            self.stop_managed(id)?;
            #[cfg(unix)]
            {
                let tree = tree.expect("validated tracked process tree");
                let report = tree.stop_and_verify(std::time::Duration::from_secs(3));
                if !report.verified_stopped
                    || !report.root_stopped
                    || !report.alive_pids.is_empty()
                {
                    return Err(format!(
                        "managed process '{name}' pid {root_pid} group {group:?} did not stop cleanly: {}",
                        report.detail
                    ));
                }
                if report.root_pid != root_pid
                    || report.group_id != group.map(|pgid| pgid as u32)
                {
                    return Err(format!(
                        "managed process '{name}' stop report identity mismatch: pid {root_pid} group {group:?} vs {} {:?}",
                        report.root_pid, report.group_id
                    ));
                }
                reports.push(eb_transfer::ProcessStopEvidence {
                    root_pid: report.root_pid,
                    group_id: report.group_id,
                    observed_pids: report.observed_pids,
                    root_stopped: report.root_stopped,
                    in_group_pids: report.in_group_pids,
                    escaped_pids: report.escaped_pids,
                    alive_pids: report.alive_pids,
                    verified_stopped: report.verified_stopped,
                    detail: format!(
                        "managed process '{name}' pid {root_pid} (group {:?}) stopped and verified gone: {}",
                        group, report.detail
                    ),
                });
            }
            #[cfg(not(unix))]
            let _ = (id, root_pid, group, name, tree);
        }
        reports.sort_by_key(|report| report.root_pid);
        Ok(reports)
    }

    fn wait_quiet(&self, pid: ManagedPid, timeout: std::time::Duration) -> bool {
        let deadline = std::time::Instant::now() + timeout;
        loop {
            let done = {
                let inner = self.inner.lock().unwrap();
                match inner.children.get(&pid) {
                    Some(entry) => entry
                        .child
                        .lock()
                        .map(|mut child| child.try_wait().ok().flatten().is_some())
                        .unwrap_or(true),
                    None => return true,
                }
            };
            if done || std::time::Instant::now() >= deadline {
                return done;
            }
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
    }
}

/// Pre-spawn hooks: own process group + parent-death signal where the OS
/// has one, so `kill_on_host_exit` survives even a SIGKILL of the host.
fn prepare_spawn(command: &mut Command, kill_on_exit: bool) {
    if !kill_on_exit {
        return;
    }
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        let host_pid = std::process::id() as i32;
        unsafe {
            command.pre_exec(move || {
                // New process group: the host can killpg the whole tree.
                libc::setpgid(0, 0);
                // Linux: die with the parent even on SIGKILL. macOS has no
                // PR_SET_PDEATHSIG; there the Job-Object equivalent is the
                // caller's responsibility (graceful shutdown still kills).
                #[cfg(target_os = "linux")]
                if libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGKILL) != 0 {
                    // A seccomp filter that drops prctl would otherwise remove
                    // the guarantee in silence. stderr is already piped to the
                    // plugin's log file, so that is where this belongs.
                    warn_before_exec(
                        b"evobuddy-host: PR_SET_PDEATHSIG failed, this child will not die with the host\n",
                    );
                }
                // Window between fork and here: if the host process died in it,
                // the death signal was never armed and we have been reparented.
                // (A spawning *thread* exiting does not reparent, which is why
                // the fix for that lives in `spawner_loop` instead.)
                if libc::getppid() != host_pid {
                    libc::_exit(127);
                }
                Ok(())
            });
        }
    }
    #[cfg(windows)]
    {
        // Job objects are attached after spawn (see register_group); nothing
        // to prepare here.
    }
}

/// Only async-signal-safe calls belong in `pre_exec`; `write` to the inherited
/// stderr is one, and the host is already draining that pipe into a log.
#[cfg(target_os = "linux")]
unsafe fn warn_before_exec(message: &[u8]) {
    libc::write(2, message.as_ptr() as *const libc::c_void, message.len());
}

/// Process-wide because the thread it owns must never exit while any child it
/// forked is still alive.
fn spawner() -> &'static mpsc::Sender<SpawnJob> {
    static SPAWNER: OnceLock<mpsc::Sender<SpawnJob>> = OnceLock::new();
    SPAWNER.get_or_init(|| {
        let (tx, rx) = mpsc::channel::<SpawnJob>();
        // A leaked thread on purpose: it is the parent the plugins'
        // `PR_SET_PDEATHSIG` points at, so it lives as long as the host.
        std::thread::Builder::new()
            .name("evobuddy-spawner".to_string())
            .spawn(move || spawner_loop(&rx))
            .expect("spawn the process spawner thread");
        tx
    })
}

/// The only thread that forks managed children, and it never returns. The
/// plugin children are armed to die with the thread that created them, so that
/// thread has to outlive all of them.
fn spawner_loop(rx: &mpsc::Receiver<SpawnJob>) {
    while let Ok(job) = rx.recv() {
        let SpawnJob {
            plugin_id,
            spec,
            keep_stdio,
            reply,
        } = job;
        let outcome = match crate::state::with_unfrozen(|| spawn_here(&plugin_id, &spec, keep_stdio))
        {
            Ok(outcome) => outcome,
            Err(refusal) => Err(refusal),
        };
        if let Err(refused) = reply.send(outcome) {
            // The caller stopped listening; leave nothing running behind it.
            if let Ok(mut spawned) = refused.0 {
                if let Some(tree) = spawned.tree.take() {
                    tree.terminate();
                }
                let _ = spawned.child.kill();
                let _ = spawned.child.wait();
            }
        }
    }
}

fn spawn_here(plugin_id: &str, spec: &SidecarSpec, keep_stdio: bool) -> Result<Spawned, String> {
    let mut command = Command::new(&spec.program);
    command
        .args(&spec.args)
        .envs(spec.env.iter().map(|(key, value)| (key, value)))
        .stdin(if keep_stdio {
            Stdio::piped()
        } else {
            Stdio::null()
        })
        .stdout(if keep_stdio {
            Stdio::piped()
        } else {
            Stdio::null()
        })
        .stderr(Stdio::piped());
    if let Some(dir) = &spec.cwd {
        command.current_dir(dir);
    }
    prepare_spawn(&mut command, spec.kill_on_host_exit);
    let mut child = command
        .spawn()
        .map_err(|error| format!("cannot spawn '{}': {error}", spec.program.display()))?;
    let group = register_group(&child, spec.kill_on_host_exit);
    #[cfg(unix)]
    let tree = group.map(|_| eb_plugin_acp_agent::ProcessTree::attach(child.id()));
    #[cfg(not(unix))]
    let tree = {
        let _ = group;
        None
    };
    if let Some(stderr) = child.stderr.take() {
        spawn_stderr_drain(plugin_id, &spec.name, stderr);
    }
    let stdin = if keep_stdio { child.stdin.take() } else { None };
    let stdout = if keep_stdio { child.stdout.take() } else { None };
    Ok(Spawned {
        name: spec.name.clone(),
        kill_on_exit: spec.kill_on_host_exit,
        spawned_on: std::thread::current().id(),
        child,
        group,
        stdin,
        stdout,
        tree,
    })
}

/// After spawn, make sure the child really leads its own group (the
/// pre_exec setpgid can race the parent's first killpg) and — on Windows —
/// attach it to a kill-on-close job object.
fn register_group(child: &Child, kill_on_exit: bool) -> Option<u64> {
    if !kill_on_exit {
        return None;
    }
    #[cfg(unix)]
    {
        let pid = child.id() as i32;
        unsafe {
            libc::setpgid(pid, pid);
        }
        return Some(pid as u64);
    }
    #[cfg(windows)]
    {
        return windows_job::attach(child.id());
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = child;
        None
    }
}

/// Kill the whole group/job. Falls back to nothing when no group was
/// registered; `stop_managed` still kills the direct child.
#[cfg(unix)]
fn pid_exists(pid: i32) -> bool {
    if pid <= 1 {
        return false;
    }
    if unsafe { libc::kill(pid, 0) } == 0 {
        return true;
    }
    // ESRCH is the only proof of absence; EPERM still means it exists.
    std::io::Error::last_os_error().raw_os_error() != Some(libc::ESRCH)
}

#[cfg(unix)]
fn process_group_alive(pgid: u64) -> bool {
    if unsafe { libc::killpg(pgid as i32, 0) } != 0 {
        return std::io::Error::last_os_error().raw_os_error() != Some(libc::ESRCH);
    }
    // Containers whose PID 1 does not reap leave zombies; a zombie is stopped
    // and not a running writer, so on Linux look past them.
    #[cfg(target_os = "linux")]
    {
        if let Ok(entries) = std::fs::read_dir("/proc") {
            for entry in entries.flatten() {
                let name = entry.file_name();
                let Some(pid) = name.to_str().and_then(|value| value.parse::<i32>().ok()) else {
                    continue;
                };
                let Ok(stat) = std::fs::read_to_string(format!("/proc/{pid}/stat")) else {
                    continue;
                };
                let Some(close) = stat.rfind(')') else {
                    continue;
                };
                let mut fields = stat[close + 1..].split_whitespace();
                let Some(state) = fields.next() else {
                    continue;
                };
                let Some(_ppid) = fields.next() else {
                    continue;
                };
                let Some(pgrp) = fields.next().and_then(|value| value.parse::<i32>().ok()) else {
                    continue;
                };
                if pgrp == pgid as i32 && state != "Z" {
                    return true;
                }
            }
        }
        return false;
    }
    #[cfg(not(target_os = "linux"))]
    {
        true
    }
}

fn cascade_kill(group: Option<u64>) {
    #[cfg(unix)]
    if let Some(pgid) = group {
        unsafe {
            libc::killpg(pgid as i32, libc::SIGKILL);
        }
    }
    #[cfg(windows)]
    if let Some(handle) = group {
        windows_job::terminate(handle);
    }
    #[cfg(not(any(unix, windows)))]
    let _ = group;
}

/// stderr -> `~/.evobuddy/logs/plugin-<plugin_id>.log`, appended. A missing
/// HOME or unwritable dir degrades to draining-and-discarding rather than
/// blocking the child.
fn spawn_stderr_drain(plugin_id: &str, name: &str, stderr: ChildStderr) {
    let path = log_path(plugin_id, name);
    std::thread::Builder::new()
        .name(format!("evobuddy-stderr-{plugin_id}"))
        .spawn(move || {
            let mut file = path.and_then(|path| {
                std::fs::OpenOptions::new()
                    .create(true)
                    .append(true)
                    .open(path)
                    .ok()
            });
            drain_stderr(stderr, &mut file);
        })
        .expect("spawn stderr drain");
}

/// Drains by *bytes*, never by `lines()`. A decoded line is a `String`, so
/// `lines()` errors on the first non-UTF-8 byte — and an error ends the
/// iteration, closes the pipe, and leaves the child blocked on a full 64 KiB
/// stderr buffer forever. That is the deadlock this module exists to prevent,
/// so undecodable bytes are logged lossily and the drain keeps going.
fn drain_stderr<R: Read>(stderr: R, file: &mut Option<std::fs::File>) {
    let mut reader = BufReader::new(stderr);
    let mut buf: Vec<u8> = Vec::new();
    loop {
        buf.clear();
        match reader.read_until(b'\n', &mut buf) {
            Ok(0) => break,
            Ok(_) => {}
            // Any real read error means the pipe is finished; the child is gone
            // or stderr was closed. Nothing decoded, so nothing can fail here.
            Err(_) => break,
        }
        if let Some(file) = file.as_mut() {
            let text = String::from_utf8_lossy(&buf);
            let _ = file.write_all(text.as_bytes());
            if !text.ends_with('\n') {
                let _ = file.write_all(b"\n");
            }
            let _ = file.flush();
        }
    }
}

fn log_path(plugin_id: &str, name: &str) -> Option<PathBuf> {
    let home = std::env::var_os("HOME").map(PathBuf::from)?;
    let dir = home.join(".evobuddy").join("logs");
    std::fs::create_dir_all(&dir).ok()?;
    let file = if plugin_id.is_empty() {
        sanitize(name)
    } else {
        format!("plugin-{}", sanitize(plugin_id))
    };
    Some(dir.join(format!("{file}.log")))
}

fn sanitize(value: &str) -> String {
    value
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                c
            } else {
                '_'
            }
        })
        .collect()
}

#[cfg(windows)]
mod windows_job {
    use windows_sys::Win32::Foundation::{CloseHandle, HANDLE};
    use windows_sys::Win32::System::JobObjects::{
        AssignProcessToJobObject, CreateJobObjectW, JobObjectExtendedLimitInformation,
        SetInformationJobObject, JOBOBJECT_EXTENDED_LIMIT_INFORMATION,
        JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
    };
    use windows_sys::Win32::System::Threading::{
        OpenProcess, PROCESS_SET_QUOTA, PROCESS_TERMINATE,
    };

    /// Attach `pid` to a fresh kill-on-close job object. Returns the job
    /// handle (as u64) kept for `terminate`, or None on any failure — the
    /// child still runs, just without cascade guarantees.
    pub fn attach(pid: u32) -> Option<u64> {
        unsafe {
            let job = CreateJobObjectW(std::ptr::null(), std::ptr::null());
            if job.is_null() {
                return None;
            }
            let mut info: JOBOBJECT_EXTENDED_LIMIT_INFORMATION = std::mem::zeroed();
            info.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
            let ok = SetInformationJobObject(
                job,
                JobObjectExtendedLimitInformation,
                &info as *const _ as *const _,
                std::mem::size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
            );
            if ok == 0 {
                CloseHandle(job);
                return None;
            }
            let process = OpenProcess(PROCESS_SET_QUOTA | PROCESS_TERMINATE, 0, pid);
            if process.is_null() {
                CloseHandle(job);
                return None;
            }
            if AssignProcessToJobObject(job, process) == 0 {
                CloseHandle(process);
                CloseHandle(job);
                return None;
            }
            CloseHandle(process);
            // Keep the job handle alive for the process lifetime; closing it
            // would release the kill-on-close guarantee.
            Some(job as u64)
        }
    }

    /// Close the job handle: with KILL_ON_JOB_CLOSE every assigned process
    /// dies with it.
    pub fn terminate(handle: u64) {
        unsafe {
            CloseHandle(handle as HANDLE);
        }
    }
}

// The tests exercise the Unix process-group path with real `/bin` tools;
// the Windows job-object path is verified by the same contract on that
// platform, not here.
#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::time::{Duration, Instant};

    fn spec(program: &str, args: Vec<String>) -> SidecarSpec {
        SidecarSpec {
            name: "test-sidecar".into(),
            program: PathBuf::from(program),
            args,
            env: Vec::new(),
            cwd: None,
            kill_on_host_exit: true,
        }
    }

    fn spawned_on(supervisor: &HostSupervisor, pid: ManagedPid) -> std::thread::ThreadId {
        supervisor
            .inner
            .lock()
            .unwrap()
            .children
            .get(&pid)
            .map(|entry| entry.spawned_on)
            .expect("the child is registered")
    }

    /// Which thread forked a managed child is a guarantee, not trivia: Linux
    /// aims `PR_SET_PDEATHSIG` at the thread that called `clone`, so a child
    /// forked by a helper thread takes a SIGKILL the moment that helper returns.
    /// The asking thread has already been joined here, which makes this a real
    /// regression test on Linux; on macOS, which has no such signal, it can only
    /// assert the invariant the fix rests on.
    #[test]
    fn a_child_outlives_the_thread_that_asked_for_it() {
        let _freeze_serial = crate::state::test_freeze_serial();
        let supervisor = HostSupervisor::new();
        let asking = supervisor.clone();
        let pid = std::thread::spawn(move || {
            asking
                .spawn_managed("c1", spec("/bin/sleep", vec!["30".into()]))
                .unwrap()
        })
        .join()
        .unwrap();
        let recorded = spawned_on(&supervisor, pid);
        assert_ne!(
            recorded,
            std::thread::current().id(),
            "the requesting thread must not be the one that forks"
        );
        std::thread::sleep(std::time::Duration::from_millis(400));
        let running = supervisor
            .inner
            .lock()
            .unwrap()
            .children
            .get(&pid)
            .and_then(|entry| entry.child.lock().ok())
            .map(|mut child| child.try_wait().ok().flatten().is_none())
            .unwrap_or(false);
        assert!(
            running,
            "the child died when the thread that asked for it returned"
        );
        let _ = supervisor.stop_managed(pid);
    }

    /// One forking thread for the whole application, whatever the calling
    /// thread and whatever the supervisor instance.
    #[test]
    fn every_child_shares_one_forking_thread() {
        let _freeze_serial = crate::state::test_freeze_serial();
        let supervisor = HostSupervisor::new();
        let mut ids = Vec::new();
        for _ in 0..3 {
            let asking = supervisor.clone();
            let pid = std::thread::spawn(move || {
                asking
                    .spawn_managed("c1", spec("/bin/sleep", vec!["30".into()]))
                    .unwrap()
            })
            .join()
            .unwrap();
            ids.push(spawned_on(&supervisor, pid));
        }
        let another = HostSupervisor::new();
        let pid = another
            .spawn_managed("c1", spec("/bin/sleep", vec!["30".into()]))
            .unwrap();
        ids.push(spawned_on(&another, pid));
        let all_same = ids.windows(2).all(|pair| pair[0] == pair[1]);
        assert!(all_same, "every fork must happen on the one spawner: {ids:?}");
        let _ = supervisor.stop_managed(pid);
    }

    #[test]
    fn spawn_channel_runs_in_the_requested_cwd() {
        let _freeze_serial = crate::state::test_freeze_serial();
        use std::io::Read;
        let supervisor = HostSupervisor::new();
        let dir = std::env::temp_dir().join(format!("eb-supervisor-cwd-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let mut wanted = spec("/bin/sh", vec!["-c".into(), "pwd".into()]);
        wanted.cwd = Some(dir.clone());
        let child = supervisor.spawn_channel("cwd-test", wanted).unwrap();
        let mut printed = String::new();
        child.stdout.unwrap().read_to_string(&mut printed).unwrap();
        assert_eq!(
            std::fs::canonicalize(printed.trim()).unwrap(),
            std::fs::canonicalize(&dir).unwrap()
        );
        let _ = supervisor.stop_managed(child.pid);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn stop_managed_reaps_child_and_process_group() {
        let _freeze_serial = crate::state::test_freeze_serial();
        let supervisor = HostSupervisor::new();
        // The shell forks a `sleep` grandchild into the same process group,
        // records its pid, then waits. Only a group kill reaps both.
        let marker = std::env::temp_dir().join(format!(
            "eb-supervisor-test-{}-{}.pid",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let script = format!(
            "sleep 300 & echo $! > {} ; wait",
            marker.display()
        );
        let pid = supervisor
            .spawn_managed("test", spec("/bin/sh", vec!["-c".into(), script]))
            .unwrap();
        // Wait for the grandchild pid to appear.
        let deadline = Instant::now() + Duration::from_secs(5);
        let grandchild: i32 = loop {
            if let Ok(text) = std::fs::read_to_string(&marker) {
                if let Ok(pid) = text.trim().parse() {
                    break pid;
                }
            }
            assert!(Instant::now() < deadline, "grandchild never started");
            std::thread::sleep(Duration::from_millis(20));
        };
        supervisor.stop_managed(pid).unwrap();
        let _ = std::fs::remove_file(&marker);
        // Both the direct child and the grandchild must be dead. The whole
        // group is SIGKILLed together, so the shell is never around to reap
        // its own child, and signal 0 keeps succeeding while the kernel holds
        // that zombie; only its exit state proves the kill landed.
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            if !grandchild_running(grandchild) {
                break;
            }
            assert!(Instant::now() < deadline, "grandchild survived the group kill");
            std::thread::sleep(Duration::from_millis(20));
        }
        assert!(supervisor.list_managed("test").is_empty());
    }

    /// The ext loader's liveness poller is only as good as this answer: a child
    /// that exited on its own must be reported gone, *reaped* rather than left as
    /// a zombie, and forgotten, so a self-exited plugin stops counting as managed
    /// without anyone having to stop it or rescan.
    #[test]
    fn poll_managed_reaps_a_self_exited_child_and_forgets_it() {
        let _freeze_serial = crate::state::test_freeze_serial();
        let supervisor = HostSupervisor::new();
        let live = supervisor
            .spawn_managed("test", spec("/bin/sh", vec!["-c".into(), "sleep 30".into()]))
            .unwrap();
        assert_eq!(
            supervisor.poll_managed(live),
            Some(true),
            "a child that just spawned is alive"
        );
        let gone = supervisor
            .spawn_managed("test", spec("/bin/sh", vec!["-c".into(), "exit 0".into()]))
            .unwrap();
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            match supervisor.poll_managed(gone) {
                Some(false) => break,
                Some(true) => {}
                None => panic!("the host supervisor can always answer"),
            }
            assert!(Instant::now() < deadline, "poll never saw the exit");
            std::thread::sleep(Duration::from_millis(20));
        }
        assert_eq!(supervisor.poll_managed(gone), Some(false));
        assert!(
            supervisor
                .list_managed("test")
                .iter()
                .all(|row| row.pid != gone),
            "a reaped child must leave the table"
        );
        // The reaper already took it, so a later stop has nothing to do; callers
        // in this codebase ignore that answer.
        assert!(supervisor.stop_managed(gone).is_err());
        supervisor.stop_managed(live).unwrap();
    }

    #[test]
    fn stderr_flood_does_not_deadlock_the_child() {
        let _freeze_serial = crate::state::test_freeze_serial();
        let supervisor = HostSupervisor::new();
        // `yes` writes to stderr faster than any pipe drains; without the
        // drain thread the child blocks on write almost immediately.
        let pid = supervisor
            .spawn_managed(
                "test",
                spec("/usr/bin/yes", vec!["flood".into()]),
            )
            .unwrap();
        std::thread::sleep(Duration::from_millis(300));
        let start = Instant::now();
        supervisor.stop_managed(pid).unwrap();
        assert!(
            start.elapsed() < Duration::from_secs(5),
            "stop took too long — the child may have been pipe-blocked"
        );
    }

    /// Whether a pid is still executing. Signal 0 fails once the pid is fully
    /// gone, but a killed process that nobody has reaped yet still answers
    /// signal 0, so `Z` in its task state counts as dead. Containers whose PID
    /// 1 is not an init (the kit build image runs `sleep`) never reap orphans,
    /// and a group-killed descendant stays a zombie there indefinitely.
    fn grandchild_running(pid: i32) -> bool {
        if unsafe { libc::kill(pid, 0) } != 0 {
            return false;
        }
        #[cfg(target_os = "linux")]
        {
            if let Ok(status) = std::fs::read_to_string(format!("/proc/{pid}/status")) {
                if let Some(line) = status.lines().find(|line| line.starts_with("State:")) {
                    return !line.contains('Z');
                }
            }
        }
        true
    }

    fn recorded_group(supervisor: &HostSupervisor, pid: ManagedPid) -> Option<u64> {
        supervisor
            .inner
            .lock()
            .unwrap()
            .children
            .get(&pid)
            .and_then(|entry| *entry.group.lock().unwrap())
    }

    /// On Windows the group is a job handle, and `CloseHandle` on a value that
    /// has already been closed can hit whatever object recycles that value. So
    /// a group is handed over once, by whoever cascade-kills it.
    #[test]
    fn the_first_stop_consumes_the_group() {
        let _freeze_serial = crate::state::test_freeze_serial();
        let supervisor = HostSupervisor::new();
        let pid = supervisor
            .spawn_managed("test", spec("/bin/sleep", vec!["30".into()]))
            .unwrap();
        let child_pid = supervisor
            .inner
            .lock()
            .unwrap()
            .children
            .get(&pid)
            .and_then(|entry| entry.child.lock().ok().map(|child| child.id()))
            .expect("registered");
        assert_eq!(
            recorded_group(&supervisor, pid),
            Some(child_pid as u64),
            "the group is the child's own id on Unix"
        );
        supervisor.stop_managed(pid).unwrap();
        assert_eq!(recorded_group(&supervisor, pid), None, "consumed");
        assert!(
            supervisor.stop_managed(pid).is_err(),
            "a stopped child must not be killable a second time"
        );
    }

    /// `try_wait` inside `list_managed` reaps, which returns the pid to the
    /// kernel. The recorded group has to go in the same critical section, or a
    /// later `killpg` could signal an unrelated recycled process group.
    #[test]
    fn observing_an_exit_clears_its_group() {
        let _freeze_serial = crate::state::test_freeze_serial();
        let supervisor = HostSupervisor::new();
        let pid = supervisor
            .spawn_managed("test", spec("/bin/sh", vec!["-c".into(), "exit 0".into()]))
            .unwrap();
        std::thread::sleep(Duration::from_millis(300));
        let rows = supervisor.list_managed("test");
        assert_eq!(rows.len(), 1);
        assert!(!rows[0].running, "the child exited");
        assert_eq!(
            recorded_group(&supervisor, pid),
            None,
            "a reaped child must not leave a pgid behind"
        );
        let _ = supervisor.stop_managed(pid);
    }

    /// A single undecodable line must not end the drain: the thread owns the
    /// only reader of the child's stderr, so quitting mid-stream lets the pipe
    /// fill and blocks the child forever — the deadlock this module exists to
    /// prevent, and the reason the drain reads bytes instead of `lines()`.
    #[test]
    fn undecodable_stderr_bytes_keep_draining() {
        let _freeze_serial = crate::state::test_freeze_serial();
        let mut source: Vec<u8> = Vec::new();
        source.extend_from_slice(&[0xff, 0xfe, 0x80, b'\n']);
        source.extend_from_slice(b"after the garbage\n");
        source.extend_from_slice(&[0xc3, 0x28, b'x']);
        let dir = std::env::temp_dir().join(format!(
            "eb-stderr-lossy-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.subsec_nanos())
                .unwrap_or(0)
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("plugin-binary.log");
        let file = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&path)
            .unwrap();
        let mut file = Some(file);
        drain_stderr(std::io::Cursor::new(source), &mut file);
        drop(file);
        let logged = std::fs::read_to_string(&path).unwrap();
        assert!(
            logged.contains("after the garbage"),
            "the drain stopped at the first undecodable byte: {logged:?}"
        );
        assert!(
            logged.chars().any(|c| c == '\u{fffd}'),
            "the garbage should still reach the log, lossily: {logged:?}"
        );
        assert!(
            logged.contains('x'),
            "the trailing partial line must be flushed too: {logged:?}"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn shutdown_reaps_everything() {
        let _freeze_serial = crate::state::test_freeze_serial();
        let supervisor = HostSupervisor::new();
        for _ in 0..3 {
            supervisor
                .spawn_managed("test", spec("/bin/sleep", vec!["300".into()]))
                .unwrap();
        }
        assert_eq!(supervisor.list_managed("test").len(), 3);
        supervisor.shutdown();
        assert!(supervisor.list_managed("test").is_empty());
    }

    #[test]
    fn quiesce_all_stops_child_and_grandchild_group_and_verifies_gone() {
        let _freeze_serial = crate::state::test_freeze_serial();
        let supervisor = HostSupervisor::new();
        assert!(supervisor.quiesce_all().unwrap().is_empty());
        let pid = supervisor
            .spawn_managed(
                "test",
                spec(
                    "/bin/sh",
                    vec!["-c".into(), "sleep 300 & sleep 300 & wait".into()],
                ),
            )
            .unwrap();
        let root_pid = supervisor
            .inner
            .lock()
            .unwrap()
            .children
            .get(&pid)
            .and_then(|entry| entry.child.lock().ok().map(|child| child.id()))
            .expect("registered");
        let reports = supervisor.quiesce_all().unwrap();
        assert_eq!(reports.len(), 1);
        let report = &reports[0];
        assert_eq!(report.root_pid, root_pid);
        assert_eq!(report.group_id, Some(root_pid));
        assert!(report.root_stopped);
        assert!(report.observed_pids.contains(&root_pid));
        assert!(report.in_group_pids.iter().all(|pid| *pid != root_pid));
        assert!(report.escaped_pids.iter().all(|pid| *pid != root_pid));
        assert_eq!(report.alive_pids, Vec::<u32>::new());
        assert!(report.verified_stopped);
        assert!(report.detail.contains("stopped and verified gone"));
        assert!(supervisor.list_managed("test").is_empty());
        assert!(!pid_exists(root_pid as i32));
        assert!(!process_group_alive(root_pid as u64));
    }

    fn python3_available() -> bool {
        Command::new("python3")
            .arg("--version")
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .map(|status| status.success())
            .unwrap_or(false)
    }

    /// A managed child whose descendant calls `setsid` leaves the process
    /// group. Stop evidence must classify and stop it as `escaped`, not report
    /// only the root and rely on killpg.
    #[test]
    fn quiesce_all_enumerates_and_stops_escaped_descendants() {
        let _freeze_serial = crate::state::test_freeze_serial();
        if !python3_available() {
            eprintln!("skipping supervisor escaped-descendant test: python3 not available");
            return;
        }
        let dir = std::env::temp_dir().join(format!(
            "eb-supervisor-tree-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let marker = dir.join("tree-pids.txt");
        let script = r#"import os, subprocess, sys, time
marker = sys.argv[1]
in_group = subprocess.Popen(
    ["sleep", "300"],
    stdin=subprocess.DEVNULL,
    stdout=subprocess.DEVNULL,
    stderr=subprocess.DEVNULL,
    close_fds=True,
)
escaped = subprocess.Popen(
    ["sleep", "300"],
    stdin=subprocess.DEVNULL,
    stdout=subprocess.DEVNULL,
    stderr=subprocess.DEVNULL,
    close_fds=True,
    preexec_fn=os.setsid,
)
with open(marker, "w", encoding="utf-8") as handle:
    print("root=%d" % os.getpid(), file=handle)
    print("in_group=%d" % in_group.pid, file=handle)
    print("escaped=%d" % escaped.pid, file=handle, flush=True)
time.sleep(300)
"#;
        let supervisor = HostSupervisor::new();
        let pid = supervisor
            .spawn_managed(
                "test",
                spec(
                    "python3",
                    vec!["-c".into(), script.into(), marker.to_string_lossy().into_owned()],
                ),
            )
            .unwrap();
        let root_pid = supervisor
            .inner
            .lock()
            .unwrap()
            .children
            .get(&pid)
            .and_then(|entry| entry.child.lock().ok().map(|child| child.id()))
            .expect("registered");
        let deadline = Instant::now() + Duration::from_secs(5);
        let mut pids = std::collections::HashMap::new();
        loop {
            if let Ok(text) = std::fs::read_to_string(&marker) {
                pids.clear();
                for line in text.lines() {
                    if let Some((name, value)) = line.split_once('=') {
                        if let Ok(value) = value.trim().parse::<u32>() {
                            pids.insert(name.to_string(), value);
                        }
                    }
                }
                if pids.len() == 3 {
                    break;
                }
            }
            assert!(Instant::now() < deadline, "tree marker never appeared: {pids:?}");
            std::thread::sleep(Duration::from_millis(20));
        }
        assert_eq!(pids.get("root"), Some(&root_pid));
        let in_group = pids["in_group"];
        let escaped = pids["escaped"];
        assert!(grandchild_running(in_group as i32));
        assert!(grandchild_running(escaped as i32));
        // Let the tracker classify both children while the tree is alive.
        std::thread::sleep(Duration::from_millis(250));
        let reports = supervisor.quiesce_all().unwrap();
        assert_eq!(reports.len(), 1);
        let report = &reports[0];
        assert_eq!(report.root_pid, root_pid);
        assert_eq!(report.group_id, Some(root_pid));
        assert!(report.root_stopped, "{}", report.detail);
        assert!(report.verified_stopped, "{}", report.detail);
        assert!(report.alive_pids.is_empty(), "{:?}", report.alive_pids);
        assert!(report.observed_pids.contains(&root_pid));
        assert!(
            report.in_group_pids.contains(&in_group),
            "in-group child {in_group} missing from {:?}",
            report.in_group_pids
        );
        assert!(
            report.escaped_pids.contains(&escaped),
            "escaped child {escaped} missing from {:?}",
            report.escaped_pids
        );
        assert!(report.observed_pids.contains(&in_group));
        assert!(report.observed_pids.contains(&escaped));
        assert!(report.in_group_pids.iter().all(|pid| !report.escaped_pids.contains(pid)));
        let deadline = Instant::now() + Duration::from_secs(5);
        while grandchild_running(in_group as i32) || grandchild_running(escaped as i32) {
            assert!(
                Instant::now() < deadline,
                "descendant survived quiesce: in_group={in_group} escaped={escaped}"
            );
            std::thread::sleep(Duration::from_millis(20));
        }
        assert!(supervisor.list_managed("test").is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn transfer_freeze_refuses_new_managed_child_spawn_and_releases() {
        let _freeze_serial = crate::state::test_freeze_serial();
        let dir = std::env::temp_dir().join(format!(
            "evobuddy-supervisor-freeze-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|time| time.as_nanos())
                .unwrap_or(0)
        ));
        std::fs::create_dir_all(&dir).unwrap();
        crate::state::begin_transfer_freeze_paths(
            dir.join("task.json"),
            dir.join("workspaces.json"),
        )
        .unwrap();
        let supervisor = HostSupervisor::new();
        let refused = supervisor.spawn_managed(
            "frozen",
            spec("/bin/sleep", vec!["30".into()]),
        );
        assert!(refused.is_err(), "spawn must be refused while freeze is active");
        assert!(supervisor.list_managed("frozen").is_empty());
        crate::state::end_transfer_freeze();
        let pid = supervisor
            .spawn_managed("thawed", spec("/bin/sleep", vec!["30".into()]))
            .unwrap();
        assert_eq!(supervisor.list_managed("thawed").len(), 1);
        supervisor.stop_managed(pid).unwrap();
        assert!(supervisor.list_managed("thawed").is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
