//! Working-directory admission (FEAT#55 §7, P0.4).
//!
//! Overlap is decided on *normalized* paths (lexical `.`/`..` resolution plus
//! canonicalization when the path exists), never on raw strings — `a/../b`,
//! symlinked dirs and trailing slashes must not fool the check. Phase 1 has no
//! worktrees: two writable workers may not share or nest directories;
//! read-only concurrency additionally requires the factory to declare
//! `workspace_constraint` (the backend must actually honor the cwd).

use crate::approvals::normalize_dir;
use crate::store::WorkerRecord;
use serde::{Deserialize, Serialize};
use std::path::Path;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DirPolicy {
    /// Refuse the dispatch outright.
    Reject,
    /// Leave the task Blocked until the conflicting worker exits.
    Queue,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum AdmissionError {
    /// Shared writable directory with live workers.
    Conflict { holders: Vec<String> },
}

impl std::fmt::Display for AdmissionError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            AdmissionError::Conflict { holders } => {
                write!(f, "workdir shared with live workers: {}", holders.join(", "))
            }
        }
    }
}
impl std::error::Error for AdmissionError {}

/// True when normalized `a` equals or contains `b`, or vice versa.
pub fn overlaps(a: &Path, b: &Path) -> bool {
    let (a, b) = (normalize_dir(a), normalize_dir(b));
    a.starts_with(&b) || b.starts_with(&a)
}

/// Check whether a new worker may use `dir`.
///
/// `active` must already be filtered to resource-holding workers by the
/// caller; this function only applies the overlap rules:
/// - writable vs writable overlap → Conflict;
/// - read-only vs anything overlap → allowed only when BOTH sides are
///   read-only AND `ro_isolated` is asserted by the factory (caller passes
///   the factory capability in `ro_isolated`).
pub fn check_admission(
    active: &[WorkerRecord],
    dir: &Path,
    read_only: bool,
    ro_isolated: bool,
    _policy: DirPolicy,
) -> Result<(), AdmissionError> {
    let mut holders = Vec::new();
    for w in active {
        if !overlaps(&w.workdir, dir) {
            continue;
        }
        let compatible = read_only && w.read_only && ro_isolated;
        if !compatible {
            holders.push(w.id.to_string());
        }
    }
    if holders.is_empty() {
        Ok(())
    } else {
        Err(AdmissionError::Conflict { holders })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::id::*;
    use crate::states::WorkerStatus;
    use std::path::PathBuf;

    fn worker(dir: &str, read_only: bool) -> WorkerRecord {
        WorkerRecord {
            id: WorkerId::new(),
            dispatch: DispatchId::new(),
            factory: "fake".into(),
            workdir: PathBuf::from(dir),
            read_only,
            status: WorkerStatus::Running,
            pid_hint: None,
            created_at_ms: 0,
        }
    }

    #[test]
    fn dotdot_and_trailing_slash_do_not_hide_overlap() {
        assert!(overlaps(
            Path::new("/a/b/../c"),
            Path::new("/a/c/d")
        ));
        assert!(overlaps(Path::new("/a/c/"), Path::new("/a/c")));
        assert!(!overlaps(Path::new("/a/c"), Path::new("/a/cd")));
    }

    #[test]
    fn writable_overlap_rejected_readonly_needs_capability() {
        let active = vec![worker("/data/proj", false)];
        assert!(check_admission(&active, Path::new("/data/proj/sub"), false, true, DirPolicy::Reject).is_err());
        // read-only newcomer vs writable incumbent: still a conflict.
        assert!(check_admission(&active, Path::new("/data/proj"), true, true, DirPolicy::Reject).is_err());

        let ro = vec![worker("/data/ro", true)];
        // read-only pair allowed only with declared isolation.
        assert!(check_admission(&ro, Path::new("/data/ro"), true, false, DirPolicy::Reject).is_err());
        assert!(check_admission(&ro, Path::new("/data/ro"), true, true, DirPolicy::Reject).is_ok());
        // unrelated dir always fine.
        assert!(check_admission(&active, Path::new("/elsewhere"), false, false, DirPolicy::Reject).is_ok());
    }
}
