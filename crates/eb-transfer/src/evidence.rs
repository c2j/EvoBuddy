//! Source quiescence evidence: in-flight turns, host state flush, kernel event
//! cursor, verified process-tree stops, and a fail-closed external-writer probe.

use crate::{is_valid_sha256, is_valid_wire_id, now_unix_ms, sha256_bytes, sha256_file, Result, TransferError};
use serde::{Deserialize, Serialize};
use std::path::Path;

pub const EVIDENCE_SCHEMA_VERSION: u32 = 1;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct QuiescenceEvidence {
    pub schema_version: u32,
    pub task_id: String,
    pub migration_id: String,
    pub execution_id: String,
    pub workspace_root: String,
    pub captured_at_unix_ms: u64,
    pub in_flight_turns: u64,
    pub flush: FlushEvidence,
    pub acp_processes: Vec<ProcessStopEvidence>,
    pub managed_processes: Vec<ProcessStopEvidence>,
    pub all_processes_stopped: bool,
    pub external_writers: ExternalWriterProbeEvidence,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FlushEvidence {
    pub state_saved: bool,
    pub state_path: String,
    pub state_sha256: String,
    pub kernel_cursor: u64,
    pub kernel_events_flushed: bool,
    pub pending_host_requests: usize,
    pub detail: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProcessStopEvidence {
    pub root_pid: u32,
    pub group_id: Option<u32>,
    pub observed_pids: Vec<u32>,
    pub alive_pids: Vec<u32>,
    pub verified_stopped: bool,
    pub detail: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ExternalWriter {
    pub pid: u32,
    pub command: String,
    pub path: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ExternalWriterProbeEvidence {
    pub platform: String,
    pub supported: bool,
    pub checked: bool,
    pub active_writers: Vec<ExternalWriter>,
    pub detail: String,
}

impl QuiescenceEvidence {
    /// Full shape gate plus the v1 invariants: no in-flight turns, flushed
    /// persisted state, every process tree verified stopped, and a successful
    /// fail-closed external writer probe with zero active writers.
    pub fn validate(&self) -> Result<()> {
        if self.schema_version != EVIDENCE_SCHEMA_VERSION {
            return Err(TransferError::Evidence(format!(
                "unsupported quiescence evidence schema {}",
                self.schema_version
            )));
        }
        for (name, value) in [
            ("task_id", self.task_id.as_str()),
            ("migration_id", self.migration_id.as_str()),
            ("execution_id", self.execution_id.as_str()),
        ] {
            if !is_valid_wire_id(value) {
                return Err(TransferError::Evidence(format!(
                    "{name} is not a valid wire id"
                )));
            }
        }
        if self.workspace_root.trim().is_empty() {
            return Err(TransferError::Evidence(
                "workspace_root must be non-empty".into(),
            ));
        }
        if self.in_flight_turns != 0 {
            return Err(TransferError::Evidence(format!(
                "{} turn(s) still in flight; source is not quiescent",
                self.in_flight_turns
            )));
        }
        if !self.flush.state_saved {
            return Err(TransferError::Evidence(
                "host state flush is not complete".into(),
            ));
        }
        if self.flush.state_path.trim().is_empty() || !is_valid_sha256(&self.flush.state_sha256) {
            return Err(TransferError::Evidence(
                "flush evidence lacks a state path or valid sha256".into(),
            ));
        }
        if !self.flush.kernel_events_flushed {
            return Err(TransferError::Evidence(
                "kernel event stream is not flushed".into(),
            ));
        }
        if self.flush.pending_host_requests != 0 {
            return Err(TransferError::Evidence(format!(
                "{} host request(s) are still pending during quiescence",
                self.flush.pending_host_requests
            )));
        }
        if self.flush.detail.trim().is_empty() {
            return Err(TransferError::Evidence(
                "flush evidence detail must be non-empty".into(),
            ));
        }
        for (label, processes) in [
            ("acp", &self.acp_processes),
            ("managed", &self.managed_processes),
        ] {
            for process in processes {
                process.validate(label)?;
            }
        }
        if !self.all_processes_stopped {
            return Err(TransferError::Evidence(
                "process tree stop is not verified for all source processes".into(),
            ));
        }
        self.external_writers.validate()
    }

    /// Validate shape and re-hash the flushed state file on disk, so a report
    /// cannot claim a flush whose bytes never landed.
    pub fn validate_against_disk(&self) -> Result<()> {
        self.validate()?;
        let path = Path::new(&self.flush.state_path);
        if path.symlink_metadata().is_ok_and(|metadata| metadata.file_type().is_symlink()) {
            return Err(TransferError::Evidence(
                "flushed state path must not be a symlink".into(),
            ));
        }
        let (_, actual) = sha256_file(path)?;
        if actual != self.flush.state_sha256 {
            return Err(TransferError::Evidence(format!(
                "flushed state digest mismatch: evidence {} does not match disk {}",
                self.flush.state_sha256, actual
            )));
        }
        let root = Path::new(&self.workspace_root);
        let metadata = std::fs::symlink_metadata(root).map_err(|error| {
            TransferError::Evidence(format!(
                "workspace root {} is not accessible: {error}",
                root.display()
            ))
        })?;
        if !metadata.is_dir() {
            return Err(TransferError::Evidence(format!(
                "workspace root {} is not a directory",
                root.display()
            )));
        }
        Ok(())
    }

    /// Stable stop-proof digest accepted by the E2 source-release gate.
    pub fn stop_proof_digest(&self) -> Result<String> {
        self.validate()?;
        let bytes = serde_json::to_vec(self)
            .map_err(|error| TransferError::Evidence(format!("serialize evidence: {error}")))?;
        Ok(sha256_bytes(&bytes))
    }
}

impl ProcessStopEvidence {
    pub fn validate(&self, label: &str) -> Result<()> {
        if self.root_pid == 0 {
            return Err(TransferError::Evidence(format!(
                "{label} process evidence has root_pid 0"
            )));
        }
        if !self.alive_pids.is_empty() {
            return Err(TransferError::Evidence(format!(
                "{label} process tree {} still has alive pids {:?}",
                self.root_pid, self.alive_pids
            )));
        }
        if !self.verified_stopped {
            return Err(TransferError::Evidence(format!(
                "{label} process tree {} stop is not verified: {}",
                self.root_pid, self.detail
            )));
        }
        if self.detail.trim().is_empty() {
            return Err(TransferError::Evidence(format!(
                "{label} process evidence detail must be non-empty"
            )));
        }
        Ok(())
    }
}

impl ExternalWriterProbeEvidence {
    pub fn validate(&self) -> Result<()> {
        if !self.supported {
            return Err(TransferError::Evidence(format!(
                "external writer probe is unsupported on this platform (fail-closed): {}",
                self.detail
            )));
        }
        if !self.checked {
            return Err(TransferError::Evidence(format!(
                "external writer probe could not complete (fail-closed): {}",
                self.detail
            )));
        }
        if !self.active_writers.is_empty() {
            let summary = self
                .active_writers
                .iter()
                .map(|writer| format!("pid {} ({}) -> {}", writer.pid, writer.command, writer.path))
                .collect::<Vec<_>>()
                .join("; ");
            return Err(TransferError::Evidence(format!(
                "external writer(s) hold writable handles under the workspace: {summary}"
            )));
        }
        if self.detail.trim().is_empty() {
            return Err(TransferError::Evidence(
                "external writer probe detail must be non-empty".into(),
            ));
        }
        Ok(())
    }
}

/// Fail-closed probe for non-cooperating processes holding writable handles
/// under `root`. Linux scans `/proc/<pid>/fd` + `fdinfo` write bits; macOS
/// parses `lsof -F pcfan +D <root>`. Unsupported/unavailable means `checked =
/// false`, which validation rejects.
pub fn probe_external_writers(root: &Path) -> ExternalWriterProbeEvidence {
    let platform = std::env::consts::OS.to_string();
    let canonical = match std::fs::canonicalize(root) {
        Ok(path) => path,
        Err(error) => {
            return ExternalWriterProbeEvidence {
                platform,
                supported: cfg!(any(target_os = "linux", target_os = "macos")),
                checked: false,
                active_writers: Vec::new(),
                detail: format!("cannot resolve workspace root {}: {error}", root.display()),
            };
        }
    };
    #[cfg(target_os = "linux")]
    {
        linux_probe(platform, &canonical)
    }
    #[cfg(target_os = "macos")]
    {
        macos_probe(platform, &canonical)
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    {
        ExternalWriterProbeEvidence {
            platform,
            supported: false,
            checked: false,
            active_writers: Vec::new(),
            detail: "no external writer probe on this platform; failing closed".into(),
        }
    }
}

#[cfg(target_os = "linux")]
fn linux_probe(platform: String, canonical: &Path) -> ExternalWriterProbeEvidence {
    use std::os::unix::fs::MetadataExt;
    let euid = unsafe { libc::geteuid() };
    let mut active = Vec::new();
    let mut unchecked: Vec<String> = Vec::new();
    let Ok(proc_dir) = std::fs::read_dir("/proc") else {
        return ExternalWriterProbeEvidence {
            platform,
            supported: true,
            checked: false,
            active_writers: active,
            detail: "cannot read /proc".into(),
        };
    };
    for entry in proc_dir.flatten() {
        let name = entry.file_name();
        let Some(pid) = name.to_str().and_then(|text| text.parse::<u32>().ok()) else {
            continue;
        };
        if pid == 0 {
            continue;
        }
        let proc_path = entry.path();
        let owner_uid = std::fs::metadata(&proc_path).map(|meta| meta.uid()).ok();
        let fds_path = proc_path.join("fd");
        let fds = match std::fs::read_dir(&fds_path) {
            Ok(fds) => fds,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
            Err(error) => {
                if owner_uid == Some(euid) || owner_uid.is_none() {
                    unchecked.push(format!("pid {pid} fd dir: {error}"));
                }
                continue;
            }
        };
        let command = std::fs::read_to_string(proc_path.join("comm"))
            .map(|text| text.trim().to_string())
            .unwrap_or_else(|_| format!("pid-{pid}"));
        for fd_entry in fds.flatten() {
            let fd_name = fd_entry.file_name();
            let Ok(target) = std::fs::read_link(fd_entry.path()) else {
                continue;
            };
            let target_text = target.to_string_lossy();
            let trimmed = target_text.trim_end_matches(" (deleted)");
            let target_path = Path::new(trimmed);
            if !target_path.starts_with(canonical) {
                continue;
            }
            let fdinfo = proc_path.join("fdinfo").join(&fd_name);
            let Ok(info) = std::fs::read_to_string(&fdinfo) else {
                if owner_uid == Some(euid) || owner_uid.is_none() {
                    unchecked.push(format!("pid {pid} fdinfo {fd_name:?}: unreadable"));
                }
                continue;
            };
            let Some(flags_text) = info
                .lines()
                .find_map(|line| line.strip_prefix("flags:").map(str::trim))
            else {
                unchecked.push(format!("pid {pid} fdinfo {fd_name:?}: missing flags"));
                continue;
            };
            let Ok(flags) = u32::from_str_radix(flags_text, 8) else {
                unchecked.push(format!("pid {pid} fdinfo {fd_name:?}: bad flags {flags_text}"));
                continue;
            };
            // O_ACCMODE is 3: 1 = write-only, 2 = read-write.
            if flags & libc::O_ACCMODE as u32 != libc::O_RDONLY as u32 {
                active.push(ExternalWriter {
                    pid,
                    command: command.clone(),
                    path: trimmed.to_string(),
                });
            }
        }
    }
    active.sort_by(|a, b| (a.pid, &a.path).cmp(&(b.pid, &b.path)));
    active.dedup();
    if !unchecked.is_empty() {
        return ExternalWriterProbeEvidence {
            platform,
            supported: true,
            checked: false,
            active_writers: active,
            detail: format!(
                "could not inspect some same-user process handles (fail-closed): {}",
                unchecked.join("; ")
            ),
        };
    }
    ExternalWriterProbeEvidence {
        platform,
        supported: true,
        checked: true,
        active_writers: active,
        detail: format!(
            "scanned /proc/*/fd write bits for processes sharing the workspace uid at {}",
            canonical.display()
        ),
    }
}

#[cfg(target_os = "macos")]
fn macos_probe(platform: String, canonical: &Path) -> ExternalWriterProbeEvidence {
    let lsof = if Path::new("/usr/sbin/lsof").exists() {
        "/usr/sbin/lsof"
    } else {
        "lsof"
    };
    let output = match std::process::Command::new(lsof)
        .args(["-nP", "-F", "pcfan", "+D"])
        .arg(canonical)
        .output()
    {
        Ok(output) => output,
        Err(error) => {
            return ExternalWriterProbeEvidence {
                platform,
                supported: true,
                checked: false,
                active_writers: Vec::new(),
                detail: format!("cannot run lsof ({lsof}): {error}"),
            };
        }
    };
    // lsof exits 1 when no matching open files exist; only stdout with an error
    // marker or an unexpected nonzero status is a failed probe.
    let stdout = String::from_utf8_lossy(&output.stdout);
    if !output.status.success() && output.status.code() != Some(1) {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return ExternalWriterProbeEvidence {
            platform,
            supported: true,
            checked: false,
            active_writers: Vec::new(),
            detail: format!(
                "lsof failed (status {:?}): {}",
                output.status.code(),
                stderr.trim()
            ),
        };
    }
    let mut active = Vec::new();
    let mut pid: Option<u32> = None;
    let mut command = String::new();
    let mut fd: Option<String> = None;
    let mut access = String::new();
    let mut name: Option<String> = None;

    let flush = |pid: Option<u32>,
                     command: &str,
                     fd: &Option<String>,
                     access: &str,
                     name: &Option<String>,
                     active: &mut Vec<ExternalWriter>| {
        let (Some(pid), Some(_fd), Some(name)) = (pid, fd, name) else {
            return;
        };
        if !(access.contains('w') || access.contains('u')) {
            return;
        }
        let path = Path::new(name.as_str());
        if path.starts_with(canonical) {
            active.push(ExternalWriter {
                pid,
                command: command.to_string(),
                path: name.clone(),
            });
        }
    };

    for line in stdout.lines() {
        let Some((tag, value)) = line.split_at_checked(1) else {
            continue;
        };
        match tag {
            "p" => {
                flush(pid, &command, &fd, &access, &name, &mut active);
                pid = value.parse::<u32>().ok();
                command.clear();
                fd = None;
                access.clear();
                name = None;
            }
            "c" => command = value.to_string(),
            "f" => {
                flush(pid, &command, &fd, &access, &name, &mut active);
                fd = Some(value.to_string());
                access.clear();
                name = None;
            }
            "a" => access = value.to_string(),
            "n" => name = Some(value.to_string()),
            _ => {}
        }
    }
    flush(pid, &command, &fd, &access, &name, &mut active);
    active.sort_by(|a, b| (a.pid, &a.path).cmp(&(b.pid, &b.path)));
    active.dedup();
    ExternalWriterProbeEvidence {
        platform,
        supported: true,
        checked: true,
        active_writers: active,
        detail: format!(
            "lsof -nP -F pcfan +D {} completed (write/update handles checked)",
            canonical.display()
        ),
    }
}

#[allow(dead_code)]
pub(crate) fn empty_evidence(
    task_id: &str,
    migration_id: &str,
    execution_id: &str,
    workspace_root: &str,
    state_path: &str,
) -> QuiescenceEvidence {
    QuiescenceEvidence {
        schema_version: EVIDENCE_SCHEMA_VERSION,
        task_id: task_id.into(),
        migration_id: migration_id.into(),
        execution_id: execution_id.into(),
        workspace_root: workspace_root.into(),
        captured_at_unix_ms: now_unix_ms(),
        in_flight_turns: 1,
        flush: FlushEvidence {
            state_saved: false,
            state_path: state_path.into(),
            state_sha256: String::new(),
            kernel_cursor: 0,
            kernel_events_flushed: false,
            pending_host_requests: 0,
            detail: String::new(),
        },
        acp_processes: Vec::new(),
        managed_processes: Vec::new(),
        all_processes_stopped: false,
        external_writers: ExternalWriterProbeEvidence {
            platform: std::env::consts::OS.into(),
            supported: false,
            checked: false,
            active_writers: Vec::new(),
            detail: String::new(),
        },
    }
}
