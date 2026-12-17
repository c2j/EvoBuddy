//! Persisted approval requests with scope, grant version and expiry
//! (FEAT#55 §6, P0.3).
//!
//! Rules encoded here:
//! - a request is durable `Pending` BEFORE any client is notified, and is
//!   never auto-approved when no client is online;
//! - `grant_version` increments on revoke/expire/invalidate, so a late answer
//!   carrying an old version is rejected (`StaleApproval`);
//! - the control session's exit invalidates its pending requests;
//! - the legacy `AllowPlan` grant migrates to an explicit re-confirmation —
//!   history never widens permission.

use crate::id::*;
use crate::store::{ApprovalRecord, ApprovalStatus};
use serde::{Deserialize, Serialize};
use std::path::{Component, Path, PathBuf};

/// What a granted approval covers. Bound to one worker + one dispatch; it
/// does not carry to the next attempt (each dispatch re-authorizes).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ApprovalScope {
    /// Tool class, e.g. "fs.write", "terminal.exec", "*" (explicit wildcard).
    pub tool_class: String,
    /// Normalized directory prefix the grant is limited to; `None` = the
    /// backend cannot constrain paths (must be visible via capabilities).
    #[serde(default)]
    pub path_prefix: Option<PathBuf>,
    #[serde(default)]
    pub description: String,
}

impl ApprovalScope {
    /// Scope derived from a legacy plan approval (the old `AllowPlan` path).
    /// Deliberately narrow-and-explicit: callers must still persist a Pending
    /// request and get user confirmation — this only shapes the question.
    pub fn from_legacy_plan(workspace: &Path) -> Self {
        Self {
            tool_class: "*".into(),
            path_prefix: Some(normalize_dir(workspace)),
            description: "legacy plan approval — re-confirm scope".into(),
        }
    }

    pub fn matches(&self, tool_class: &str, path: Option<&Path>) -> bool {
        let class_ok = self.tool_class == "*" || self.tool_class == tool_class;
        if !class_ok {
            return false;
        }
        match (&self.path_prefix, path) {
            (Some(prefix), Some(p)) => normalize(p).starts_with(prefix),
            (Some(_), None) => false,
            (None, _) => true,
        }
    }
}

/// Lexical normalization: resolve `.`/`..`, drop redundant separators. Does
/// not touch the filesystem (symlinks resolved by `normalize_dir` when the
/// path exists).
pub fn normalize(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for comp in path.components() {
        match comp {
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            other => out.push(other.as_os_str()),
        }
    }
    out
}

/// Normalize a directory for admission/scope checks: canonicalize when it
/// exists (resolves symlinks), else lexical normalize.
pub fn normalize_dir(path: &Path) -> PathBuf {
    path.canonicalize().unwrap_or_else(|_| normalize(path))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ApprovalDecision {
    Allow,
    Deny,
    /// Answered but the request was already resolved/expired — informational.
    Cancelled,
}

#[derive(Debug)]
pub enum ApprovalError {
    NotFound(ApprovalId),
    NotPending(ApprovalId),
    /// Answer carries a grant_version older than the record's current one.
    StaleApproval { approval: ApprovalId, expected: u64, got: u64 },
    Expired(ApprovalId),
}

impl std::fmt::Display for ApprovalError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ApprovalError::NotFound(id) => write!(f, "approval {id} not found"),
            ApprovalError::NotPending(id) => write!(f, "approval {id} is not pending"),
            ApprovalError::StaleApproval { approval, expected, got } => write!(
                f,
                "approval {approval} version mismatch: have {got}, current {expected}"
            ),
            ApprovalError::Expired(id) => write!(f, "approval {id} expired"),
        }
    }
}
impl std::error::Error for ApprovalError {}

/// Validate an answer against the persisted record. Pure — the kernel applies
/// the transition after this passes.
pub fn check_answer(
    record: &ApprovalRecord,
    grant_version: u64,
    now_ms: u64,
) -> Result<(), ApprovalError> {
    if record.status != ApprovalStatus::Pending {
        return Err(ApprovalError::NotPending(record.id.clone()));
    }
    if now_ms > record.expires_at_ms {
        return Err(ApprovalError::Expired(record.id.clone()));
    }
    if grant_version != record.grant_version {
        return Err(ApprovalError::StaleApproval {
            approval: record.id.clone(),
            expected: record.grant_version,
            got: grant_version,
        });
    }
    Ok(())
}

/// Invalidate every pending approval of a dispatch (cancel path) or of a
/// requester session (session-exit path). Bumps grant_version so any in-flight
/// answer is stale on arrival.
pub fn invalidate_pending(
    approvals: &mut [ApprovalRecord],
    predicate: impl Fn(&ApprovalRecord) -> bool,
    reason: &str,
) -> Vec<ApprovalId> {
    let mut out = Vec::new();
    for a in approvals.iter_mut() {
        if a.status == ApprovalStatus::Pending && predicate(a) {
            a.status = ApprovalStatus::Invalidated;
            a.grant_version += 1;
            out.push(a.id.clone());
        }
    }
    let _ = reason;
    out
}

/// Invalidate every approval of a dispatch that could still authorize work: a
/// `Pending` ask waiting for an answer AND a `Granted` scope that must stop
/// being reusable the moment the attempt is cancelled, finished or under
/// review. Bumps `grant_version` so any in-flight answer is stale on arrival.
pub fn invalidate_authorizing(
    approvals: &mut [ApprovalRecord],
    predicate: impl Fn(&ApprovalRecord) -> bool,
    reason: &str,
) -> Vec<ApprovalId> {
    let mut out = Vec::new();
    for a in approvals.iter_mut() {
        if matches!(a.status, ApprovalStatus::Pending | ApprovalStatus::Granted) && predicate(a) {
            a.status = ApprovalStatus::Invalidated;
            a.grant_version += 1;
            out.push(a.id.clone());
        }
    }
    let _ = reason;
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rec() -> ApprovalRecord {
        ApprovalRecord {
            id: ApprovalId::new(),
            dispatch: DispatchId::new(),
            worker: WorkerId::new(),
            scope: ApprovalScope {
                tool_class: "fs.write".into(),
                path_prefix: Some(PathBuf::from("/w")),
                description: String::new(),
            },
            status: ApprovalStatus::Pending,
            grant_version: 3,
            created_at_ms: 0,
            expires_at_ms: 1000,
            requester_session: None,
        }
    }

    #[test]
    fn version_mismatch_and_expiry_are_rejected() {
        let r = rec();
        assert!(check_answer(&r, 3, 10).is_ok());
        assert!(matches!(
            check_answer(&r, 2, 10),
            Err(ApprovalError::StaleApproval { .. })
        ));
        assert!(matches!(
            check_answer(&r, 3, 2000),
            Err(ApprovalError::Expired(_))
        ));
    }

    #[test]
    fn scope_match_respects_class_and_prefix() {
        let scope = ApprovalScope {
            tool_class: "fs.write".into(),
            path_prefix: Some(PathBuf::from("/w")),
            description: String::new(),
        };
        assert!(scope.matches("fs.write", Some(Path::new("/w/a.txt"))));
        assert!(!scope.matches("terminal.exec", Some(Path::new("/w/a.txt"))));
        assert!(!scope.matches("fs.write", Some(Path::new("/other/a.txt"))));
        let wild = ApprovalScope {
            tool_class: "*".into(),
            path_prefix: None,
            description: String::new(),
        };
        assert!(wild.matches("anything", None));
    }

    #[test]
    fn normalize_collapses_dotdot_and_symlinked_dirs() {
        assert_eq!(normalize(Path::new("/a/b/../c")), PathBuf::from("/a/c"));
        // /tmp on macOS is a symlink to /private/tmp — canonicalize resolves it.
        let canon = normalize_dir(Path::new("/tmp"));
        assert!(canon.is_absolute());
        assert_eq!(canon, Path::new("/tmp").canonicalize().unwrap());
    }

    #[test]
    fn invalidation_bumps_version() {
        let mut rs = vec![rec(), rec()];
        rs[1].status = ApprovalStatus::Granted;
        let ids = invalidate_pending(&mut rs, |_| true, "session closed");
        assert_eq!(ids.len(), 1);
        assert_eq!(rs[0].status, ApprovalStatus::Invalidated);
        assert_eq!(rs[0].grant_version, 4);
        assert_eq!(rs[1].status, ApprovalStatus::Granted);
    }

    #[test]
    fn granted_scopes_stop_authorizing_on_invalidation() {
        let mut rs = vec![rec(), rec()];
        rs[1].status = ApprovalStatus::Granted;
        let ids = invalidate_authorizing(&mut rs, |_| true, "dispatch cancel requested");
        assert_eq!(ids.len(), 2);
        assert!(rs.iter().all(|r| r.status == ApprovalStatus::Invalidated));
        assert!(rs.iter().all(|r| r.grant_version == 4));
    }
}
