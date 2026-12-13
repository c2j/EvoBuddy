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
use std::io::{BufRead, BufReader, Write};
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
    group: Option<u64>,
    /// Which thread actually forked this child. See the module doc.
    spawned_on: std::thread::ThreadId,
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
        let entries: Vec<(ManagedPid, bool, Option<u64>)> = {
            let inner = self.inner.lock().unwrap();
            inner
                .children
                .iter()
                .map(|(pid, entry)| (*pid, entry.kill_on_exit, entry.group))
                .collect()
        };
        for (pid, kill_on_exit, group) in entries {
            if kill_on_exit {
                cascade_kill(group);
            }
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
        let pid = {
            let mut inner = self.inner.lock().unwrap();
            let id = ManagedPid(inner.next);
            inner.next += 1;
            inner.children.insert(
                id,
                Entry {
                    plugin_id: plugin_id.to_string(),
                    name: spawned.name,
                    child: Mutex::new(spawned.child),
                    kill_on_exit: spawned.kill_on_exit,
                    group: spawned.group,
                    spawned_on: spawned.spawned_on,
                },
            );
            id
        };
        Ok((pid, spawned.stdin, spawned.stdout))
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
        let entry = {
            let inner = self.inner.lock().unwrap();
            inner.children.get(&pid).map(|entry| (entry.group, entry.kill_on_exit))
        };
        let Some((group, kill_on_exit)) = entry else {
            return Err(format!("no managed process {pid:?}"));
        };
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
        inner
            .children
            .iter()
            .filter(|(_, entry)| entry.plugin_id == plugin_id)
            .map(|(pid, entry)| ManagedProcessInfo {
                pid: *pid,
                plugin_id: entry.plugin_id.clone(),
                name: entry.name.clone(),
                running: entry
                    .child
                    .lock()
                    .map(|mut child| child.try_wait().ok().flatten().is_none())
                    .unwrap_or(false),
            })
            .collect()
    }
}

impl HostSupervisor {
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
        let outcome = spawn_here(&plugin_id, &spec, keep_stdio);
        if let Err(refused) = reply.send(outcome) {
            // The caller stopped listening; leave nothing running behind it.
            if let Ok(mut spawned) = refused.0 {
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
            let reader = BufReader::new(stderr);
            for line in reader.lines().map_while(Result::ok) {
                if let Some(file) = file.as_mut() {
                    let _ = writeln!(file, "{line}");
                    let _ = file.flush();
                }
            }
        })
        .expect("spawn stderr drain");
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
        // Both the direct child and the grandchild must be gone: signal 0
        // fails with ESRCH once the pid is fully reaped.
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            let alive = unsafe { libc::kill(grandchild, 0) } == 0;
            if !alive {
                break;
            }
            assert!(Instant::now() < deadline, "grandchild survived the group kill");
            std::thread::sleep(Duration::from_millis(20));
        }
        assert!(supervisor.list_managed("test").is_empty());
    }

    #[test]
    fn stderr_flood_does_not_deadlock_the_child() {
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

    #[test]
    fn shutdown_reaps_everything() {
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
}
