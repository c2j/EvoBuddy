//! Source quiescence evidence: in-flight turns, host state flush, kernel event
//! cursor, verified process-tree stops, and a fail-closed external-writer probe.

use crate::secure_fs::{sha256_regular_nofollow, verify_directory_nofollow};
use crate::{is_valid_sha256, is_valid_wire_id, now_unix_ms, sha256_bytes, Result, TransferError};
use serde::{Deserialize, Serialize};
use std::path::Path;

pub const EVIDENCE_SCHEMA_VERSION: u32 = 3;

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
    pub freeze_window: FreezeWindowEvidence,
    pub external_writers: ExternalWriterProbeEvidence,
}

/// Evidence that the source stayed under a held freeze for the transfer
/// window: new turns, child spawns and host state writes were blocked from
/// quiescence until packaging/fencing (and through commit), and the workspace
/// tree digest did not change after the flush.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FreezeWindowEvidence {
    pub held: bool,
    pub new_turns_blocked: bool,
    pub child_spawns_blocked: bool,
    pub state_writes_blocked: bool,
    pub workspace_tree_digest: String,
    pub detail: String,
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
    pub root_stopped: bool,
    pub in_group_pids: Vec<u32>,
    pub escaped_pids: Vec<u32>,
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
    /// Full shape gate plus the v2 invariants: no in-flight turns, flushed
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
        self.freeze_window.validate()?;
        self.external_writers.validate()
    }

    /// Validate shape and re-hash the flushed state file on disk, so a report
    /// cannot claim a flush whose bytes never landed.
    pub fn validate_against_disk(&self) -> Result<()> {
        self.validate()?;
        let path = Path::new(&self.flush.state_path);
        let (_, actual) = sha256_regular_nofollow(path, "flushed state").map_err(|error| {
            TransferError::Evidence(format!(
                "flushed state path {} cannot be verified: {error}",
                path.display()
            ))
        })?;
        if actual != self.flush.state_sha256 {
            return Err(TransferError::Evidence(format!(
                "flushed state digest mismatch: evidence {} does not match disk {}",
                self.flush.state_sha256, actual
            )));
        }
        let root = Path::new(&self.workspace_root);
        verify_directory_nofollow(root, "workspace root").map_err(|error| {
            TransferError::Evidence(format!(
                "workspace root {} is not a real directory: {error}",
                root.display()
            ))
        })?;
        let actual_tree = workspace_tree_digest(root)?;
        if actual_tree != self.freeze_window.workspace_tree_digest {
            return Err(TransferError::Evidence(format!(
                "workspace tree changed after the held-freeze flush: expected {}, disk {}",
                self.freeze_window.workspace_tree_digest, actual_tree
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
        if self.root_pid <= 1 {
            return Err(TransferError::Evidence(format!(
                "{label} process evidence has invalid root_pid {}",
                self.root_pid
            )));
        }
        if self.group_id == Some(0) || self.group_id == Some(1) {
            return Err(TransferError::Evidence(format!(
                "{label} process evidence has invalid group_id {:?}",
                self.group_id
            )));
        }
        if !self.observed_pids.contains(&self.root_pid) {
            return Err(TransferError::Evidence(format!(
                "{label} process evidence must observe its root pid {}",
                self.root_pid
            )));
        }
        if !self.root_stopped {
            return Err(TransferError::Evidence(format!(
                "{label} process tree {} root stop is not verified: {}",
                self.root_pid, self.detail
            )));
        }
        let observed: std::collections::HashSet<u32> =
            self.observed_pids.iter().copied().collect();
        let mut classified = std::collections::HashSet::new();
        for (category, pids) in [
            ("in_group", &self.in_group_pids),
            ("escaped", &self.escaped_pids),
        ] {
            for pid in pids {
                if *pid <= 1 || *pid == self.root_pid {
                    return Err(TransferError::Evidence(format!(
                        "{label} process tree {} has invalid {category} pid {pid}",
                        self.root_pid
                    )));
                }
                if !observed.contains(pid) {
                    return Err(TransferError::Evidence(format!(
                        "{label} process tree {} has unobserved {category} pid {pid}",
                        self.root_pid
                    )));
                }
                if !classified.insert(*pid) {
                    return Err(TransferError::Evidence(format!(
                        "{label} process tree {} lists pid {pid} more than once across categories",
                        self.root_pid
                    )));
                }
            }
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

impl FreezeWindowEvidence {
    pub fn validate(&self) -> Result<()> {
        if !self.held
            || !self.new_turns_blocked
            || !self.child_spawns_blocked
            || !self.state_writes_blocked
        {
            return Err(TransferError::Evidence(
                "held source freeze is not in effect for the transfer window".into(),
            ));
        }
        if !is_valid_sha256(&self.workspace_tree_digest) {
            return Err(TransferError::Evidence(
                "held source freeze lacks a valid workspace tree digest".into(),
            ));
        }
        if self.detail.trim().is_empty() {
            return Err(TransferError::Evidence(
                "held source freeze detail must be non-empty".into(),
            ));
        }
        Ok(())
    }
}

/// Deterministic streaming digest of a workspace tree. Paths are NFC-normalised
/// and sorted; file bytes and symlink targets are streamed without loading whole
/// files into memory, and symlinks are recorded rather than followed.
pub fn workspace_tree_digest(root: &Path) -> Result<String> {
    use sha2::{Digest, Sha256};
    use std::io::Read;
    let metadata = std::fs::symlink_metadata(root).map_err(|error| {
        TransferError::Evidence(format!(
            "cannot inspect workspace root {}: {error}",
            root.display()
        ))
    })?;
    if metadata.file_type().is_symlink() || !metadata.is_dir() {
        return Err(TransferError::Evidence(format!(
            "workspace root {} must be a real directory",
            root.display()
        )));
    }
    let mut hasher = Sha256::new();
    hasher.update(b"eb-workspace-tree-v1\0");
    fn path_bytes(path: &Path) -> Vec<u8> {
        use unicode_normalization::UnicodeNormalization;
        if let Some(text) = path.to_str() {
            return text.nfc().collect::<String>().into_bytes();
        }
        #[cfg(unix)]
        {
            use std::os::unix::ffi::OsStrExt;
            path.as_os_str().as_bytes().to_vec()
        }
        #[cfg(not(unix))]
        {
            path.to_string_lossy().as_bytes().to_vec()
        }
    }
    fn push_len(hasher: &mut Sha256, bytes: &[u8]) {
        hasher.update((bytes.len() as u64).to_be_bytes());
        hasher.update(bytes);
    }
    fn walk(dir: &Path, rel: &Path, hasher: &mut Sha256) -> Result<()> {
        use sha2::Digest;
        let mut entries = Vec::new();
        let reader = std::fs::read_dir(dir).map_err(|error| {
            TransferError::Evidence(format!("cannot read workspace directory {}: {error}", dir.display()))
        })?;
        for entry in reader {
            let entry = entry.map_err(|error| {
                TransferError::Evidence(format!("cannot read workspace entry in {}: {error}", dir.display()))
            })?;
            entries.push(entry.file_name());
        }
        entries.sort_by(|a, b| {
            path_bytes(Path::new(a.as_os_str())).cmp(&path_bytes(Path::new(b.as_os_str())))
        });
        for name in entries {
            let child_rel = rel.join(&name);
            let child = dir.join(&name);
            let meta = std::fs::symlink_metadata(&child).map_err(|error| {
                TransferError::Evidence(format!("cannot inspect workspace entry {}: {error}", child.display()))
            })?;
            hasher.update([b'E']);
            push_len(hasher, &path_bytes(&child_rel));
            let file_type = meta.file_type();
            if file_type.is_symlink() {
                hasher.update([b'L']);
                let target = std::fs::read_link(&child).map_err(|error| {
                    TransferError::Evidence(format!("cannot read symlink {}: {error}", child.display()))
                })?;
                push_len(hasher, &path_bytes(&target));
            } else if file_type.is_dir() {
                hasher.update([b'D']);
                walk(&child, &child_rel, hasher)?;
            } else if file_type.is_file() {
                hasher.update([b'F']);
                let mut options = std::fs::OpenOptions::new();
                options.read(true);
                #[cfg(unix)]
                {
                    use std::os::unix::fs::OpenOptionsExt;
                    options.custom_flags(libc::O_NOFOLLOW);
                }
                let mut file = options.open(&child).map_err(|error| {
                    TransferError::Evidence(format!("cannot open workspace file {}: {error}", child.display()))
                })?;
                hasher.update((meta.len()).to_be_bytes());
                let mut buffer = [0u8; 64 * 1024];
                let mut total = 0u64;
                loop {
                    let read = file.read(&mut buffer).map_err(|error| {
                        TransferError::Evidence(format!("cannot read workspace file {}: {error}", child.display()))
                    })?;
                    if read == 0 {
                        break;
                    }
                    total += read as u64;
                    hasher.update(&buffer[..read]);
                }
                if total != meta.len() {
                    return Err(TransferError::Evidence(format!(
                        "workspace file {} changed while hashing",
                        child.display()
                    )));
                }
            } else {
                return Err(TransferError::Evidence(format!(
                    "workspace entry {} has an unsupported file type",
                    child.display()
                )));
            }
        }
        Ok(())
    }
    walk(root, Path::new(""), &mut hasher)?;
    Ok(format!("sha256:{:x}", hasher.finalize()))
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
    linux_probe_at(platform, canonical, Path::new("/proc"))
}

/// True when another unprivileged UID cannot reach `canonical`: some directory
/// on the canonical path is owned by the current UID and grants no group/other
/// permission. Verified against the live filesystem, not a caller-supplied flag.
#[cfg(target_os = "linux")]
fn workspace_private_to_other_uids(canonical: &Path) -> bool {
    use std::os::unix::fs::MetadataExt as _;
    let euid = unsafe { libc::geteuid() };
    if euid == 0 {
        return false;
    }
    let mut current = Some(canonical);
    while let Some(path) = current {
        let Ok(metadata) = std::fs::symlink_metadata(path) else {
            return false;
        };
        if metadata.is_dir() && metadata.uid() == euid && metadata.mode() & 0o077 == 0 {
            return true;
        }
        current = path.parent();
    }
    false
}

/// Scan a Linux-style procfs tree. Unreadable entries fail closed (`checked =
/// false`) unless the entry belongs to another UID and the workspace path is
/// private to the current UID, in which case other UIDs/groups cannot reach the
/// workspace and the unreadable entry is irrelevant. Root-owned entries use the
/// same rule because a non-root probe cannot inspect them and root already
/// bypasses DAC. Same-UID or unidentifiable entries, and unreadable metadata
/// for a handle that points into the workspace, always fail closed.
#[cfg(target_os = "linux")]
fn linux_probe_at(platform: String, canonical: &Path, proc_root: &Path) -> ExternalWriterProbeEvidence {
    let owner_uid = |path: &Path| {
        use std::os::unix::fs::MetadataExt as _;
        std::fs::metadata(path).ok().map(|metadata| metadata.uid())
    };
    let workspace_private = workspace_private_to_other_uids(canonical);
    linux_probe_at_with_owner(platform, canonical, proc_root, &owner_uid, workspace_private)
}

#[cfg(target_os = "linux")]
fn linux_probe_at_with_owner(
    platform: String,
    canonical: &Path,
    proc_root: &Path,
    owner_uid: &dyn Fn(&Path) -> Option<u32>,
    workspace_private: bool,
) -> ExternalWriterProbeEvidence {
    let euid = unsafe { libc::geteuid() };
    let mut active = Vec::new();
    let mut unchecked: Vec<String> = Vec::new();
    let mut ignored_other_uid = 0usize;
    let proc_dir = match std::fs::read_dir(proc_root) {
        Ok(proc_dir) => proc_dir,
        Err(error) => {
            return ExternalWriterProbeEvidence {
                platform,
                supported: true,
                checked: false,
                active_writers: active,
                detail: format!("cannot read {}: {error}", proc_root.display()),
            };
        }
    };
    for entry in proc_dir {
        let entry = match entry {
            Ok(entry) => entry,
            Err(error) => {
                unchecked.push(format!("proc entry unreadable: {error}"));
                continue;
            }
        };
        let name = entry.file_name();
        let Some(pid) = name.to_str().and_then(|text| text.parse::<u32>().ok()) else {
            continue;
        };
        if pid == 0 {
            continue;
        }
        let proc_path = entry.path();
        let other_uid_unreadable = workspace_private
            && owner_uid(&proc_path).is_some_and(|uid| uid != euid);
        let fds_path = proc_path.join("fd");
        let fds = match std::fs::read_dir(&fds_path) {
            Ok(fds) => fds,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
            Err(_) if other_uid_unreadable => {
                ignored_other_uid += 1;
                continue;
            }
            Err(error) => {
                unchecked.push(format!("pid {pid} fd dir: {error}"));
                continue;
            }
        };
        let command = match std::fs::read_to_string(proc_path.join("comm")) {
            Ok(text) => text.trim().to_string(),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
            Err(_) if other_uid_unreadable => {
                ignored_other_uid += 1;
                format!("pid-{pid}")
            }
            Err(error) => {
                unchecked.push(format!("pid {pid} comm: {error}"));
                format!("pid-{pid}")
            }
        };
        for fd_entry in fds {
            let fd_entry = match fd_entry {
                Ok(fd_entry) => fd_entry,
                Err(_) if other_uid_unreadable => {
                    ignored_other_uid += 1;
                    continue;
                }
                Err(error) => {
                    unchecked.push(format!("pid {pid} fd entry: {error}"));
                    continue;
                }
            };
            let fd_name = fd_entry.file_name();
            let target = match std::fs::read_link(fd_entry.path()) {
                Ok(target) => target,
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
                Err(_) if other_uid_unreadable => {
                    ignored_other_uid += 1;
                    continue;
                }
                Err(error) => {
                    unchecked.push(format!("pid {pid} fd {fd_name:?}: {error}"));
                    continue;
                }
            };
            let target_text = target.to_string_lossy();
            let trimmed = target_text.trim_end_matches(" (deleted)");
            let target_path = Path::new(trimmed);
            if !target_path.starts_with(canonical) {
                continue;
            }
            let fdinfo = proc_path.join("fdinfo").join(&fd_name);
            let info = match std::fs::read_to_string(&fdinfo) {
                Ok(info) => info,
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                    unchecked.push(format!("pid {pid} fdinfo {fd_name:?}: disappeared"));
                    continue;
                }
                Err(error) => {
                    unchecked.push(format!("pid {pid} fdinfo {fd_name:?}: {error}"));
                    continue;
                }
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
                "could not inspect some process handles (fail-closed): {}",
                unchecked.join("; ")
            ),
        };
    }
    let detail = if ignored_other_uid == 0 {
        format!(
            "scanned /proc/*/fd write bits for all visible processes at {}",
            canonical.display()
        )
    } else {
        format!(
            "scanned readable /proc/*/fd write bits at {}; ignored {} unreadable other-UID proc metadata item(s) because the workspace is inaccessible to other UIDs/groups (a current-UID-owned path component denies group/other access)",
            canonical.display(),
            ignored_other_uid
        )
    };
    ExternalWriterProbeEvidence {
        platform,
        supported: true,
        checked: true,
        active_writers: active,
        detail,
    }
}

#[cfg(all(test, target_os = "linux"))]
mod linux_probe_tests {
    use super::*;
    use std::os::unix::fs::symlink;

    fn temp_root(label: &str) -> std::path::PathBuf {
        let path = std::env::temp_dir().join(format!(
            "eb-probe-{label}-{}-{}",
            std::process::id(),
            crate::random_hex(8).unwrap()
        ));
        std::fs::create_dir(&path).unwrap();
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o700)).unwrap();
        path
    }

    #[test]
    fn unreadable_fd_directory_fails_closed_as_unchecked() {
        let root = temp_root("unreadable");
        let proc_root = root.join("proc");
        let workspace = root.join("workspace");
        std::fs::create_dir_all(proc_root.join("4242")).unwrap();
        std::fs::create_dir(&workspace).unwrap();
        // A non-directory `fd` entry makes fd enumeration fail regardless of uid.
        std::fs::write(proc_root.join("4242/fd"), b"not a directory").unwrap();
        std::fs::write(proc_root.join("4242/comm"), b"other-user
").unwrap();
        let evidence = linux_probe_at("linux".into(), &workspace, &proc_root);
        assert!(!evidence.checked, "{evidence:?}");
        assert!(evidence.detail.contains("fail-closed"), "{}", evidence.detail);
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn unreadable_comm_fd_link_and_fdinfo_fail_closed_as_unchecked() {
        let root = temp_root("metadata");
        let proc_root = root.join("proc");
        let workspace = root.join("workspace");
        std::fs::create_dir_all(&workspace).unwrap();
        // Unreadable comm on an otherwise empty process.
        std::fs::create_dir_all(proc_root.join("10/fd")).unwrap();
        std::fs::create_dir(proc_root.join("10/comm")).unwrap();
        let comm = linux_probe_at("linux".into(), &workspace, &proc_root);
        assert!(!comm.checked, "{comm:?}");
        assert!(comm.detail.contains("comm"), "{}", comm.detail);
        assert!(comm.detail.contains("fail-closed"), "{}", comm.detail);

        // A non-symlink fd entry makes read_link fail when the process has fds.
        std::fs::create_dir_all(proc_root.join("11/fd")).unwrap();
        std::fs::write(proc_root.join("11/comm"), b"writer\n").unwrap();
        std::fs::write(proc_root.join("11/fd/3"), b"not a link").unwrap();
        let link = linux_probe_at("linux".into(), &workspace, &proc_root);
        assert!(!link.checked, "{link:?}");
        assert!(link.detail.contains("fail-closed"), "{}", link.detail);

        // An unreadable fdinfo entry for a workspace handle is unchecked.
        let file = workspace.join("data.txt");
        std::fs::write(&file, b"x").unwrap();
        std::fs::create_dir_all(proc_root.join("12/fd")).unwrap();
        std::fs::create_dir_all(proc_root.join("12/fdinfo")).unwrap();
        std::fs::write(proc_root.join("12/comm"), b"writer\n").unwrap();
        symlink(&file, proc_root.join("12/fd/3")).unwrap();
        std::fs::create_dir(proc_root.join("12/fdinfo/3")).unwrap();
        let info = linux_probe_at("linux".into(), &workspace, &proc_root);
        assert!(!info.checked, "{info:?}");
        assert!(info.detail.contains("fdinfo"), "{}", info.detail);
        assert!(info.detail.contains("fail-closed"), "{}", info.detail);
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn writable_fd_is_active_and_read_only_fd_is_clean() {
        let root = temp_root("active");
        let proc_root = root.join("proc");
        let workspace = root.join("workspace");
        std::fs::create_dir_all(proc_root.join("100/fd")).unwrap();
        std::fs::create_dir_all(proc_root.join("100/fdinfo")).unwrap();
        std::fs::create_dir_all(&workspace).unwrap();
        let file = workspace.join("data.txt");
        std::fs::write(&file, b"x").unwrap();
        symlink(&file, proc_root.join("100/fd/3")).unwrap();
        std::fs::write(proc_root.join("100/fdinfo/3"), b"flags:	0100001
").unwrap();
        std::fs::write(proc_root.join("100/comm"), b"writer
").unwrap();
        let active = linux_probe_at("linux".into(), &workspace, &proc_root);
        assert!(active.checked, "{active:?}");
        assert_eq!(active.active_writers.len(), 1, "{active:?}");
        std::fs::write(proc_root.join("100/fdinfo/3"), b"flags:	0100000
").unwrap();
        let clean = linux_probe_at("linux".into(), &workspace, &proc_root);
        assert!(clean.checked, "{clean:?}");
        assert!(clean.active_writers.is_empty(), "{clean:?}");
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn unreadable_other_uid_entry_requires_private_workspace() {
        let root = temp_root("other-uid");
        let proc_root = root.join("proc");
        let workspace = root.join("workspace");
        std::fs::create_dir_all(proc_root.join("777")).unwrap();
        std::fs::write(proc_root.join("777/fd"), b"not a directory").unwrap();
        std::fs::write(proc_root.join("777/comm"), b"other-user\n").unwrap();
        std::fs::create_dir(&workspace).unwrap();
        let foreign_uid = |path: &Path| {
            if path.starts_with(&proc_root) {
                Some(65_534)
            } else {
                None
            }
        };

        // Private workspace: other UIDs/groups cannot reach it, so unreadable
        // foreign-UID proc metadata does not make the probe unchecked.
        let private = linux_probe_at_with_owner(
            "linux".into(),
            &workspace,
            &proc_root,
            &foreign_uid,
            true,
        );
        assert!(private.checked, "{private:?}");
        assert!(private.active_writers.is_empty(), "{private:?}");
        assert!(
            private.detail.contains("inaccessible to other UIDs/groups"),
            "{}",
            private.detail
        );

        // Exposed workspace: the same unreadable foreign-UID entry must fail closed.
        let exposed = linux_probe_at_with_owner(
            "linux".into(),
            &workspace,
            &proc_root,
            &foreign_uid,
            false,
        );
        assert!(!exposed.checked, "{exposed:?}");
        assert!(exposed.detail.contains("fail-closed"), "{}", exposed.detail);

        // Same-UID unreadable entries always fail closed, even for a private workspace.
        let same_uid = |path: &Path| {
            if path.starts_with(&proc_root) {
                Some(unsafe { libc::geteuid() })
            } else {
                None
            }
        };
        let own = linux_probe_at_with_owner(
            "linux".into(),
            &workspace,
            &proc_root,
            &same_uid,
            true,
        );
        assert!(!own.checked, "{own:?}");
        assert!(own.detail.contains("fail-closed"), "{}", own.detail);
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn workspace_privacy_detection_matches_filesystem_permissions() {
        use std::os::unix::fs::PermissionsExt as _;
        if unsafe { libc::geteuid() } == 0 {
            return;
        }
        let root = temp_root("privacy");
        let workspace = root.join("workspace");
        std::fs::create_dir(&workspace).unwrap();
        // The 0700 temp_root ancestor blocks other UIDs/groups.
        assert!(workspace_private_to_other_uids(&workspace));
        std::fs::set_permissions(&root, std::fs::Permissions::from_mode(0o755)).unwrap();
        std::fs::set_permissions(&workspace, std::fs::Permissions::from_mode(0o755)).unwrap();
        assert!(!workspace_private_to_other_uids(&workspace));
        std::fs::remove_dir_all(&root).unwrap();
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
        freeze_window: FreezeWindowEvidence {
            held: false,
            new_turns_blocked: false,
            child_spawns_blocked: false,
            state_writes_blocked: false,
            workspace_tree_digest: String::new(),
            detail: String::new(),
        },
        external_writers: ExternalWriterProbeEvidence {
            platform: std::env::consts::OS.into(),
            supported: false,
            checked: false,
            active_writers: Vec::new(),
            detail: String::new(),
        },
    }
}
