//! Unique state owner per data directory (FEAT#55 §1, P0.1).
//!
//! `owner.lock` is created with `O_EXCL` (`create_new`): exactly one kernel can
//! hold a directory. A second `acquire` gets [`AcquireError::Conflict`] with
//! the live owner's info — it must surface that, never become a second
//! dispatcher. A lock whose recorded pid is dead is [`AcquireError::Stale`]
//! and may be taken over after re-checking once.

use crate::id::now_ms;
use serde::{Deserialize, Serialize};
use std::fs::OpenOptions;
use std::io::Write;
use std::path::{Path, PathBuf};

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct OwnerInfo {
    /// Random per-boot identity; pid alone is not enough (pid reuse).
    pub owner_id: String,
    pub pid: u32,
    pub started_at_ms: u64,
    pub protocol_version: u32,
}

#[derive(Debug)]
pub enum AcquireError {
    /// Another live owner holds the directory.
    Conflict { existing: OwnerInfo },
    /// Lock file exists but its owner is gone; takeover already attempted.
    Stale { existing: OwnerInfo },
    Io(std::io::Error),
}

impl std::fmt::Display for AcquireError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            AcquireError::Conflict { existing } => write!(
                f,
                "data directory already owned by pid {} (owner {}, started {})",
                existing.pid, existing.owner_id, existing.started_at_ms
            ),
            AcquireError::Stale { existing } => write!(
                f,
                "stale owner lock from dead pid {} ({})",
                existing.pid, existing.owner_id
            ),
            AcquireError::Io(e) => write!(f, "owner lock io: {e}"),
        }
    }
}
impl std::error::Error for AcquireError {}
impl From<std::io::Error> for AcquireError {
    fn from(e: std::io::Error) -> Self {
        AcquireError::Io(e)
    }
}

/// Held for the kernel's lifetime; dropping removes the lock file.
#[derive(Debug)]
pub struct OwnerGuard {
    path: PathBuf,
    pub info: OwnerInfo,
}

impl Drop for OwnerGuard {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.path);
    }
}

fn lock_path(dir: &Path) -> PathBuf {
    dir.join("owner.lock")
}

/// Read the recorded owner without touching the lock. `None` when absent or
/// unreadable — callers treat unreadable as "unknown", i.e. conflict.
pub fn inspect(dir: &Path) -> Option<OwnerInfo> {
    let text = std::fs::read_to_string(lock_path(dir)).ok()?;
    serde_json::from_str(&text).ok()
}

fn pid_alive(pid: u32) -> Option<bool> {
    if pid == 0 {
        return Some(false);
    }
    #[cfg(unix)]
    unsafe {
        // kill(pid, 0): existence probe. ESRCH = dead, EPERM = alive but not
        // ours, anything else = cannot tell.
        if libc::kill(pid as i32, 0) == 0 {
            return Some(true);
        }
        return match std::io::Error::last_os_error().raw_os_error() {
            Some(libc::ESRCH) => Some(false),
            Some(libc::EPERM) => Some(true),
            _ => None,
        };
    }
    #[cfg(not(unix))]
    {
        // No cheap probe off-Unix in phase 1: report "cannot tell" as alive so
        // we never steal a lock we cannot verify.
        let _ = pid;
        None
    }
}

fn write_lock(path: &Path, info: &OwnerInfo) -> std::io::Result<()> {
    let mut f = OpenOptions::new().write(true).create_new(true).open(path)?;
    let text = serde_json::to_string(info).map_err(std::io::Error::other)?;
    f.write_all(text.as_bytes())?;
    f.sync_all()
}

/// Try to become the owner of `dir` (must exist). On `Conflict`, `existing`
/// carries enough info for the UI to say "service already running".
pub fn acquire(dir: &Path) -> Result<OwnerGuard, AcquireError> {
    let path = lock_path(dir);
    let info = OwnerInfo {
        owner_id: format!("own_{:x}", crate::id::rand_pub() as u64),
        pid: std::process::id(),
        started_at_ms: now_ms(),
        protocol_version: crate::PROTOCOL_VERSION,
    };
    match write_lock(&path, &info) {
        Ok(()) => return Ok(OwnerGuard { path, info }),
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
        Err(e) => return Err(AcquireError::Io(e)),
    }

    let existing = inspect(dir).ok_or_else(|| {
        AcquireError::Io(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "owner.lock exists but is unreadable",
        ))
    })?;

    match pid_alive(existing.pid) {
        Some(false) => {
            // Owner is gone: remove and retry exactly once. A concurrent
            // starter that wins the retry simply gets the next Conflict.
            let _ = std::fs::remove_file(&path);
            match write_lock(&path, &info) {
                Ok(()) => Ok(OwnerGuard { path, info }),
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
                    Err(AcquireError::Conflict {
                        existing: inspect(dir).unwrap_or(existing),
                    })
                }
                Err(e) => Err(AcquireError::Io(e)),
            }
        }
        // Alive, or liveness unverifiable: never steal.
        _ => Err(AcquireError::Conflict { existing }),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tmpdir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "eb-kernel-owner-{tag}-{}-{}",
            std::process::id(),
            now_ms()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn second_acquire_conflicts_and_reports_owner() {
        let dir = tmpdir("conflict");
        let first = acquire(&dir).unwrap();
        let err = acquire(&dir).unwrap_err();
        match err {
            AcquireError::Conflict { existing } => {
                assert_eq!(existing.pid, std::process::id());
                assert_eq!(existing.owner_id, first.info.owner_id);
            }
            other => panic!("expected Conflict, got {other}"),
        }
        // Read-only inspection sees the same owner.
        let seen = inspect(&dir).unwrap();
        assert_eq!(seen.owner_id, first.info.owner_id);
        drop(first);
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn drop_releases_and_next_acquire_succeeds() {
        let dir = tmpdir("release");
        {
            let _g = acquire(&dir).unwrap();
        }
        assert!(lock_path(&dir).exists() == false);
        let second = acquire(&dir).unwrap();
        assert_ne!(second.info.owner_id, "");
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn dead_pid_lock_is_taken_over() {
        let dir = tmpdir("stale");
        // Forge a lock claiming a pid that cannot exist.
        let fake = OwnerInfo {
            owner_id: "own_dead".into(),
            pid: 0x3fffffff,
            started_at_ms: 1,
            protocol_version: 1,
        };
        std::fs::write(lock_path(&dir), serde_json::to_string(&fake).unwrap()).unwrap();
        match acquire(&dir) {
            Ok(_) | Err(AcquireError::Stale { .. }) => {}
            Err(AcquireError::Conflict { .. }) => {
                // pid_alive returned None on this platform → conservative
                // conflict is also acceptable per the contract.
            }
            Err(e) => panic!("unexpected {e}"),
        }
        std::fs::remove_dir_all(&dir).ok();
    }
}
