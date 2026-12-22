//! Best-effort cleanup for the whole process tree of an ACP agent or terminal.
//!
//! Unix children start in their own process group (`setpgid`) so the group can
//! be signalled at once. Descendants that escape the group with `setsid` are
//! discovered through `/proc` (Linux) or `proc_listchildpids` (macOS) and
//! remembered while the tree is alive, so they can still be found after their
//! parent exits and is reparented.
//!
//! Windows assigns each child to a Job Object with
//! `JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE`. That path compiles here, but this
//! repository currently has no Windows test runner: it is pending a Windows
//! smoke verification.

use std::process::Command;

/// Verified stop report for one process tree, mapped by the host into
/// transfer quiescence evidence.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ProcessStopReport {
    pub root_pid: u32,
    pub group_id: Option<u32>,
    pub observed_pids: Vec<u32>,
    pub root_stopped: bool,
    pub in_group_pids: Vec<u32>,
    pub escaped_pids: Vec<u32>,
    pub alive_pids: Vec<u32>,
    pub verified_stopped: bool,
    pub detail: String,
}

#[cfg(unix)]
mod imp {
    use super::*;
    use std::collections::{HashMap, HashSet, VecDeque};
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::mpsc::{self, RecvTimeoutError, Sender};
    use std::sync::{Arc, Mutex};
    use std::thread::JoinHandle;
    use std::time::Duration;

    const SIGTERM: i32 = 15;
    const SIGKILL: i32 = 9;
    const TRACK_INTERVAL: Duration = Duration::from_millis(50);
    const MAX_NODES: usize = 4096;

    extern "C" {
        fn setpgid(pid: i32, pgid: i32) -> i32;
        fn kill(pid: i32, sig: i32) -> i32;
        fn killpg(pgrp: i32, sig: i32) -> i32;
    }

    #[cfg(not(target_os = "linux"))]
    extern "C" {
        fn getpgid(pid: i32) -> i32;
    }

    #[cfg(target_os = "macos")]
    #[link(name = "proc")]
    extern "C" {
        fn proc_listchildpids(ppid: i32, buffer: *mut i32, buffersize: i32) -> i32;
    }

    #[derive(Clone)]
    pub struct ProcessTree {
        inner: Arc<Inner>,
    }

    struct Inner {
        root_pid: i32,
        root_start: Option<u64>,
        pgid: i32,
        known: Mutex<HashMap<i32, Option<u64>>>,
        observed: Mutex<Vec<i32>>,
        in_group: Mutex<HashSet<i32>>,
        escaped: Mutex<HashSet<i32>>,
        stop_tx: Mutex<Option<Sender<()>>>,
        tracker: Mutex<Option<JoinHandle<()>>>,
        terminated: AtomicBool,
    }

    impl ProcessTree {
        /// Put the child in its own process group before exec.
        pub fn prepare_command(command: &mut Command) {
            use std::os::unix::process::CommandExt;
            unsafe {
                command.pre_exec(|| {
                    if setpgid(0, 0) != 0 {
                        return Err(std::io::Error::last_os_error());
                    }
                    Ok(())
                });
            }
        }

        pub fn attach(pid: u32) -> Self {
            let root_pid = pid as i32;
            if root_pid > 1 {
                // The pre_exec hook already did this; repeating it here closes
                // the race where the parent signals before the child ran it.
                unsafe {
                    setpgid(root_pid, root_pid);
                }
            }
            let inner = Arc::new(Inner {
                root_pid,
                root_start: process_start(root_pid),
                pgid: root_pid,
                known: Mutex::new(HashMap::new()),
                observed: Mutex::new(if root_pid > 1 { vec![root_pid] } else { Vec::new() }),
                in_group: Mutex::new(HashSet::new()),
                escaped: Mutex::new(HashSet::new()),
                stop_tx: Mutex::new(None),
                tracker: Mutex::new(None),
                terminated: AtomicBool::new(false),
            });
            inner.start_tracker();
            Self { inner }
        }

        pub fn send_term(&self) {
            self.inner.signal(SIGTERM);
        }

        pub fn send_kill(&self) {
            self.inner.signal(SIGKILL);
        }

        /// Kill the group and every tracked descendant, then stop tracking.
        /// Idempotent: later calls are no-ops.
        pub fn terminate(&self) {
            if self.inner.terminated.swap(true, Ordering::SeqCst) {
                return;
            }
            self.inner.signal(SIGKILL);
            // A second pass catches a descendant forked between the snapshot
            // and the first signal (the process group kill already catches
            // anything that stayed in the group).
            std::thread::sleep(Duration::from_millis(5));
            self.inner.signal(SIGKILL);
            self.inner.stop_tracking();
        }

        /// Stop tracking without signalling anything. Used once the host has
        /// confirmed the root was reaped on its own, so its process-group id
        /// may already have been recycled by the kernel and must not be
        /// signalled again on drop.
        pub fn detach(&self) {
            self.inner.terminated.store(true, Ordering::SeqCst);
            self.inner.stop_tracking();
        }

        pub fn root_pid(&self) -> u32 {
            self.inner.root_pid.max(0) as u32
        }

        pub fn group_id(&self) -> u32 {
            self.inner.pgid.max(0) as u32
        }

        /// Force-kill the tree and verify every observed pid and the process
        /// group are gone. The caller must reap the root child first: an
        /// unreaped zombie still answers `kill(pid, 0)` until waited.
        pub fn stop_and_verify(&self, timeout: Duration) -> ProcessStopReport {
            self.inner.stop_and_verify(timeout)
        }
    }

    impl Inner {
        fn start_tracker(self: &Arc<Self>) {
            let (tx, rx) = mpsc::channel::<()>();
            let weak = Arc::downgrade(self);
            let handle = std::thread::Builder::new()
                .name("evobuddy-acp-tree".to_string())
                .spawn(move || loop {
                    match rx.recv_timeout(TRACK_INTERVAL) {
                        Ok(()) | Err(RecvTimeoutError::Disconnected) => return,
                        Err(RecvTimeoutError::Timeout) => {
                            let Some(inner) = weak.upgrade() else {
                                return;
                            };
                            let _ = inner.refresh_known();
                        }
                    }
                })
                .ok();
            *self.stop_tx.lock().unwrap() = Some(tx);
            *self.tracker.lock().unwrap() = handle;
        }

        fn stop_tracking(&self) {
            if let Some(tx) = self.stop_tx.lock().unwrap().take() {
                let _ = tx.send(());
            }
            let handle = self.tracker.lock().unwrap().take();
            if let Some(handle) = handle {
                if handle.thread().id() != std::thread::current().id() {
                    let _ = handle.join();
                }
            }
        }

        fn signal(&self, sig: i32) {
            let targets = self.refresh_known();
            if self.pgid > 1 {
                unsafe {
                    killpg(self.pgid, sig);
                }
            }
            if self.root_pid > 1 && alive_same(self.root_pid, self.root_start) {
                unsafe {
                    kill(self.root_pid, sig);
                }
            }
            for (pid, start) in targets {
                if pid != self.root_pid && alive_same(pid, start) {
                    unsafe {
                        kill(pid, sig);
                    }
                }
            }
        }

        /// Scan descendants of the root and of every known escaped descendant,
        /// merge new findings into `known`, prune dead/reused entries, and
        /// return the live known targets with their identities.
        fn refresh_known(&self) -> Vec<(i32, Option<u64>)> {
            let snapshot: Vec<(i32, Option<u64>)> = {
                let known = self.known.lock().unwrap();
                known.iter().map(|(&pid, &start)| (pid, start)).collect()
            };
            let mut queue = VecDeque::new();
            let mut visited = HashSet::new();
            if alive_same(self.root_pid, self.root_start) {
                queue.push_back(self.root_pid);
                visited.insert(self.root_pid);
            }
            for (pid, start) in snapshot {
                if alive_same(pid, start) && visited.insert(pid) {
                    queue.push_back(pid);
                }
            }
            let mut found: HashMap<i32, Option<u64>> = HashMap::new();
            let mut expanded = 0usize;
            while let Some(parent) = queue.pop_front() {
                if expanded >= MAX_NODES {
                    break;
                }
                expanded += 1;
                for child in direct_children(parent) {
                    if child <= 1 || !visited.insert(child) {
                        continue;
                    }
                    found.insert(child, process_start(child));
                    if visited.len() < MAX_NODES {
                        queue.push_back(child);
                    }
                }
            }
            let mut known = self.known.lock().unwrap();
            known.retain(|pid, start| alive_same(*pid, *start));
            for (pid, start) in found {
                known.insert(pid, start);
            }
            for &pid in known.keys() {
                self.classify(pid);
            }
            {
                let mut observed = self.observed.lock().unwrap();
                for &pid in known.keys() {
                    if pid > 1 && !observed.contains(&pid) && observed.len() < MAX_NODES {
                        observed.push(pid);
                    }
                }
            }
            known
                .iter()
                .filter(|(pid, start)| alive_same(**pid, **start))
                .map(|(&pid, &start)| (pid, start))
                .collect()
        }

        /// Record a descendant as either still inside the tree's process group
        /// or escaped from it. A descendant whose group cannot be read is
        /// treated as escaped (fail closed) so it remains an explicit stop
        /// target instead of disappearing into the group.
        fn classify(&self, pid: i32) {
            if pid <= 1 || pid == self.root_pid {
                return;
            }
            let in_group = self.pgid > 1 && process_group_of(pid) == Some(self.pgid);
            let mut group = self.in_group.lock().unwrap();
            let mut escaped = self.escaped.lock().unwrap();
            if in_group {
                escaped.remove(&pid);
                if group.len() < MAX_NODES {
                    group.insert(pid);
                }
            } else {
                group.remove(&pid);
                if escaped.len() < MAX_NODES {
                    escaped.insert(pid);
                }
            }
        }

        fn category_pids(&self, set: &Mutex<HashSet<i32>>) -> Vec<u32> {
            let mut pids: Vec<u32> = set
                .lock()
                .unwrap()
                .iter()
                .copied()
                .filter(|pid| *pid > 1)
                .map(|pid| pid as u32)
                .collect();
            pids.sort_unstable();
            pids
        }
    }

    impl Inner {
        fn stop_and_verify(&self, timeout: Duration) -> ProcessStopReport {
            self.signal(SIGKILL);
            std::thread::sleep(Duration::from_millis(5));
            self.signal(SIGKILL);
            let mut targets: Vec<(i32, Option<u64>)> = Vec::new();
            if self.root_pid > 1 {
                targets.push((self.root_pid, self.root_start));
            }
            {
                let known = self.known.lock().unwrap();
                for (&pid, &start) in known.iter() {
                    if pid > 1 && !targets.iter().any(|(known_pid, _)| *known_pid == pid) {
                        targets.push((pid, start));
                    }
                }
            }
            let in_group_pids = self.category_pids(&self.in_group);
            let escaped_pids = self.category_pids(&self.escaped);
            let observed: Vec<u32> = {
                let mut observed = self.observed.lock().unwrap().clone();
                if self.root_pid > 1 {
                    observed.push(self.root_pid);
                }
                for (pid, _) in &targets {
                    observed.push(*pid);
                }
                for pid in &in_group_pids {
                    observed.push(*pid as i32);
                }
                for pid in &escaped_pids {
                    observed.push(*pid as i32);
                }
                observed.retain(|pid| *pid > 1);
                observed.sort_unstable();
                observed.dedup();
                observed.into_iter().map(|pid| pid as u32).collect()
            };
            let deadline = std::time::Instant::now() + timeout;
            loop {
                let mut alive: Vec<u32> = Vec::new();
                for (pid, start) in &targets {
                    if alive_same(*pid, *start) {
                        let pid = *pid as u32;
                        if !alive.contains(&pid) {
                            alive.push(pid);
                        }
                    }
                }
                alive.sort_unstable();
                let group_live = self.pgid > 1 && process_group_exists(self.pgid);
                if alive.is_empty() && !group_live {
                    let observed_count = observed.len();
                    let root_stopped = !alive_same(self.root_pid, self.root_start);
                    return ProcessStopReport {
                        root_pid: self.root_pid.max(0) as u32,
                        group_id: if self.pgid > 1 { Some(self.pgid as u32) } else { None },
                        observed_pids: observed,
                        root_stopped,
                        in_group_pids,
                        escaped_pids,
                        alive_pids: Vec::new(),
                        verified_stopped: root_stopped,
                        detail: format!(
                            "process tree {} (group {}) stopped; root_stopped={} verified {} observed pid(s) ({} in-group, {} escaped) and group empty",
                            self.root_pid,
                            self.pgid,
                            root_stopped,
                            observed_count,
                            self.in_group.lock().unwrap().len(),
                            self.escaped.lock().unwrap().len()
                        ),
                    };
                }
                if std::time::Instant::now() >= deadline {
                    let detail = if group_live {
                        format!(
                            "process group {} still has live members after {:?}; alive pids {:?}",
                            self.pgid, timeout, alive
                        )
                    } else {
                        format!(
                            "alive pids {:?} survived {:?} after SIGKILL",
                            alive, timeout
                        )
                    };
                    return ProcessStopReport {
                        root_pid: self.root_pid.max(0) as u32,
                        group_id: if self.pgid > 1 { Some(self.pgid as u32) } else { None },
                        observed_pids: observed,
                        root_stopped: !alive_same(self.root_pid, self.root_start),
                        in_group_pids,
                        escaped_pids,
                        alive_pids: alive,
                        verified_stopped: false,
                        detail,
                    };
                }
                std::thread::sleep(Duration::from_millis(20));
            }
        }
    }

    impl Drop for Inner {
        fn drop(&mut self) {
            if !self.terminated.load(Ordering::SeqCst) {
                self.signal(SIGKILL);
            }
            if let Ok(slot) = self.stop_tx.get_mut() {
                if let Some(tx) = slot.take() {
                    let _ = tx.send(());
                }
            }
            if let Ok(slot) = self.tracker.get_mut() {
                if let Some(handle) = slot.take() {
                    if handle.thread().id() != std::thread::current().id() {
                        let _ = handle.join();
                    }
                }
            }
        }
    }

    fn alive_same(pid: i32, start: Option<u64>) -> bool {
        if pid <= 1 {
            return false;
        }
        #[cfg(target_os = "linux")]
        {
            // Containers whose PID 1 does not reap leave killed descendants as
            // zombies that still answer `kill(pid, 0)`; a zombie is stopped.
            let Ok(stat) = std::fs::read_to_string(format!("/proc/{pid}/stat")) else {
                return false;
            };
            let Some((_, rest)) = stat.rsplit_once(')') else {
                return false;
            };
            let mut fields = rest.split_whitespace();
            let Some(state) = fields.next() else {
                return false;
            };
            if matches!(state, "Z" | "X" | "x") {
                return false;
            }
            let Some(actual_start) = fields.nth(18).and_then(|value| value.parse::<u64>().ok())
            else {
                return false;
            };
            start.is_none_or(|expected| actual_start == expected)
        }
        #[cfg(not(target_os = "linux"))]
        {
            if unsafe { kill(pid, 0) } != 0 {
                return false;
            }
            match start {
                Some(expected) => process_start(pid) == Some(expected),
                None => true,
            }
        }
    }

    fn process_group_exists(pgid: i32) -> bool {
        if unsafe { killpg(pgid, 0) } != 0 {
            // EPERM means the group exists but belongs to another user: fail
            // closed. ESRCH is the only proof of absence.
            return std::io::Error::last_os_error().raw_os_error() == Some(1);
        }
        // Containers whose PID 1 does not reap can keep zombies in the group;
        // a zombie is stopped, so on Linux look for non-zombie members.
        #[cfg(target_os = "linux")]
        {
            if let Ok(entries) = std::fs::read_dir("/proc") {
                for entry in entries.flatten() {
                    let name = entry.file_name();
                    let Some(pid) = name.to_str().and_then(|value| value.parse::<i32>().ok())
                    else {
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
                    let Some(pgrp) = fields.next().and_then(|value| value.parse::<i32>().ok())
                    else {
                        continue;
                    };
                    if pgrp == pgid && state != "Z" {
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

    #[cfg(target_os = "linux")]
    fn process_group_of(pid: i32) -> Option<i32> {
        let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
        let rest = stat.rsplit_once(')')?.1;
        rest.split_whitespace().nth(2)?.parse::<i32>().ok()
    }

    #[cfg(not(target_os = "linux"))]
    fn process_group_of(pid: i32) -> Option<i32> {
        if pid <= 1 {
            return None;
        }
        let pgid = unsafe { getpgid(pid) };
        (pgid > 0).then_some(pgid)
    }

    #[cfg(target_os = "linux")]
    fn process_start(pid: i32) -> Option<u64> {
        let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
        let rest = stat.rsplit_once(')')?.1;
        rest.split_whitespace().nth(19)?.parse::<u64>().ok()
    }

    #[cfg(not(target_os = "linux"))]
    fn process_start(_pid: i32) -> Option<u64> {
        None
    }

    #[cfg(target_os = "linux")]
    fn direct_children(pid: i32) -> Vec<i32> {
        let mut children = Vec::new();
        let Ok(tasks) = std::fs::read_dir(format!("/proc/{pid}/task")) else {
            return children;
        };
        for task in tasks.flatten() {
            let Ok(text) = std::fs::read_to_string(task.path().join("children")) else {
                continue;
            };
            for token in text.split_whitespace() {
                if let Ok(child) = token.parse::<i32>() {
                    if child > 1 {
                        children.push(child);
                    }
                }
            }
        }
        children.sort_unstable();
        children.dedup();
        children
    }

    #[cfg(target_os = "macos")]
    fn direct_children(pid: i32) -> Vec<i32> {
        let mut buffer = [0i32; 256];
        let count = unsafe {
            proc_listchildpids(
                pid,
                buffer.as_mut_ptr(),
                std::mem::size_of_val(&buffer) as i32,
            )
        };
        if count <= 0 {
            return Vec::new();
        }
        let count = (count as usize).min(buffer.len());
        buffer[..count]
            .iter()
            .copied()
            .filter(|child| *child > 1)
            .collect()
    }

    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    fn direct_children(_pid: i32) -> Vec<i32> {
        Vec::new()
    }

    #[cfg(all(test, target_os = "linux"))]
    pub(super) fn alive_same_for_test(pid: i32, start: Option<u64>) -> bool {
        alive_same(pid, start)
    }

    #[cfg(all(test, target_os = "linux"))]
    pub(super) fn process_start_for_test(pid: i32) -> Option<u64> {
        process_start(pid)
    }
}

#[cfg(windows)]
mod imp {
    use super::*;
    use std::sync::{Arc, Mutex};

    type Handle = *mut core::ffi::c_void;

    const JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE: u32 = 0x0000_2000;
    const JOB_OBJECT_EXTENDED_LIMIT_INFORMATION_CLASS: i32 = 9;
    const PROCESS_SET_QUOTA: u32 = 0x0100;
    const PROCESS_TERMINATE: u32 = 0x0001;

    #[repr(C)]
    struct BasicLimitInformation {
        per_process_user_time_limit: i64,
        per_job_user_time_limit: i64,
        limit_flags: u32,
        minimum_working_set_size: usize,
        maximum_working_set_size: usize,
        active_process_limit: u32,
        affinity: usize,
        priority_class: u32,
        scheduling_class: u32,
    }

    #[repr(C)]
    struct IoCounters {
        read_operation_count: u64,
        write_operation_count: u64,
        other_operation_count: u64,
        read_transfer_count: u64,
        write_transfer_count: u64,
        other_transfer_count: u64,
    }

    #[repr(C)]
    struct ExtendedLimitInformation {
        basic_limit_information: BasicLimitInformation,
        io_info: IoCounters,
        process_memory_limit: usize,
        job_memory_limit: usize,
        peak_process_memory_used: usize,
        peak_job_memory_used: usize,
    }

    #[link(name = "kernel32")]
    extern "system" {
        fn CreateJobObjectW(attributes: *const core::ffi::c_void, name: *const u16) -> Handle;
        fn SetInformationJobObject(
            job: Handle,
            info_class: i32,
            info: *const core::ffi::c_void,
            len: u32,
        ) -> i32;
        fn OpenProcess(access: u32, inherit: i32, pid: u32) -> Handle;
        fn AssignProcessToJobObject(job: Handle, process: Handle) -> i32;
        fn TerminateJobObject(job: Handle, exit_code: u32) -> i32;
        fn CloseHandle(handle: Handle) -> i32;
    }

    #[derive(Clone)]
    pub struct ProcessTree {
        inner: Arc<Inner>,
    }

    struct Inner {
        job: Mutex<Option<usize>>,
    }

    impl Drop for Inner {
        fn drop(&mut self) {
            let job = self.job.lock().ok().and_then(|mut slot| slot.take());
            if let Some(job) = job {
                unsafe {
                    CloseHandle(job as Handle);
                }
            }
        }
    }

    impl ProcessTree {
        pub fn prepare_command(_command: &mut Command) {}

        pub fn attach(pid: u32) -> Self {
            let job = unsafe { attach_job(pid) };
            Self {
                inner: Arc::new(Inner {
                    job: Mutex::new(job),
                }),
            }
        }

        pub fn send_term(&self) {
            let job = self.inner.job.lock().ok().and_then(|slot| *slot);
            if let Some(job) = job {
                unsafe {
                    TerminateJobObject(job as Handle, 1);
                }
            }
        }

        pub fn send_kill(&self) {
            self.terminate();
        }

        pub fn terminate(&self) {
            let job = self.inner.job.lock().ok().and_then(|mut slot| slot.take());
            if let Some(job) = job {
                unsafe {
                    TerminateJobObject(job as Handle, 1);
                    CloseHandle(job as Handle);
                }
            }
        }

        pub fn detach(&self) {
            let job = self.inner.job.lock().ok().and_then(|mut slot| slot.take());
            if let Some(job) = job {
                unsafe {
                    CloseHandle(job as Handle);
                }
            }
        }

        pub fn root_pid(&self) -> u32 {
            0
        }

        pub fn group_id(&self) -> u32 {
            0
        }

        /// Windows has no verified stop-evidence path yet; fail closed rather
        /// than claiming the job is gone without checking.
        pub fn stop_and_verify(&self, _timeout: std::time::Duration) -> ProcessStopReport {
            self.terminate();
            ProcessStopReport {
                root_pid: 0,
                group_id: None,
                observed_pids: Vec::new(),
                root_stopped: false,
                in_group_pids: Vec::new(),
                escaped_pids: Vec::new(),
                alive_pids: Vec::new(),
                verified_stopped: false,
                detail: "verified process-tree stop evidence is not implemented on Windows"
                    .to_string(),
            }
        }
    }

    unsafe fn attach_job(pid: u32) -> Option<usize> {
        let job = CreateJobObjectW(std::ptr::null(), std::ptr::null());
        if job.is_null() {
            return None;
        }
        let mut info: ExtendedLimitInformation = std::mem::zeroed();
        info.basic_limit_information.limit_flags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
        let ok = SetInformationJobObject(
            job,
            JOB_OBJECT_EXTENDED_LIMIT_INFORMATION_CLASS,
            (&info as *const ExtendedLimitInformation).cast(),
            std::mem::size_of::<ExtendedLimitInformation>() as u32,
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
        Some(job as usize)
    }
}

#[cfg(not(any(unix, windows)))]
mod imp {
    use super::*;

    #[derive(Clone)]
    pub struct ProcessTree;

    impl ProcessTree {
        pub fn prepare_command(_command: &mut Command) {}

        pub fn attach(_pid: u32) -> Self {
            Self
        }

        pub fn send_term(&self) {}

        pub fn send_kill(&self) {}

        pub fn terminate(&self) {}

        pub fn detach(&self) {}

        pub fn root_pid(&self) -> u32 {
            0
        }

        pub fn group_id(&self) -> u32 {
            0
        }

        pub fn stop_and_verify(&self, _timeout: std::time::Duration) -> ProcessStopReport {
            ProcessStopReport {
                root_pid: 0,
                group_id: None,
                observed_pids: Vec::new(),
                root_stopped: false,
                in_group_pids: Vec::new(),
                escaped_pids: Vec::new(),
                alive_pids: Vec::new(),
                verified_stopped: false,
                detail: "verified process-tree stop evidence is unavailable on this platform"
                    .to_string(),
            }
        }
    }
}

pub use imp::ProcessTree;

#[cfg(all(test, target_os = "linux"))]
mod linux_zombie_tests {
    use super::*;

    #[test]
    fn unreaped_zombie_is_not_alive_and_does_not_keep_the_tree_running() {
        let mut child = Command::new("/bin/sh")
            .args(["-c", "exit 0"])
            .spawn()
            .expect("spawn short-lived child");
        let pid = child.id() as i32;
        let start = imp::process_start_for_test(pid);
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
        loop {
            let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).unwrap_or_default();
            let is_zombie = stat
                .rsplit_once(')')
                .and_then(|(_, rest)| rest.split_whitespace().next())
                .is_some_and(|state| state == "Z");
            if is_zombie {
                break;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "child did not become a zombie: {stat:?}"
            );
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        assert!(!imp::alive_same_for_test(pid, start));
        let status = child.wait().expect("reap zombie child");
        assert!(status.success());
    }
}
