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
            // Both sides go through `normalize_dir`, so a symlinked alias
            // (`/tmp` vs `/private/tmp`) cannot make a covered path look
            // outside the grant — nor an outside path look covered.
            (Some(prefix), Some(p)) => normalize_dir(p).starts_with(normalize_dir(prefix)),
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
/// exists (resolves symlinks), else canonicalize the deepest existing ancestor
/// and re-attach the remainder lexically. The fallback matters: a grant over
/// `/w` must still cover `/w/new-file` before that file exists, and on macOS
/// `/var` → `/private/var` would otherwise make an in-scope path look outside.
pub fn normalize_dir(path: &Path) -> PathBuf {
    if let Ok(canon) = path.canonicalize() {
        return canon;
    }
    let lexical = normalize(path);
    let mut remainder: Vec<std::ffi::OsString> = Vec::new();
    let mut probe = lexical.clone();
    while let (Some(name), Some(parent)) = (probe.file_name(), probe.parent()) {
        let name = name.to_os_string();
        let parent = parent.to_path_buf();
        remainder.push(name);
        probe = parent;
        if let Ok(canon) = probe.canonicalize() {
            let mut out = canon;
            for part in remainder.iter().rev() {
                out.push(part);
            }
            return out;
        }
    }
    lexical
}

/// A legacy `AllowPlan` approval as the chat path recorded it. It is history,
/// not authorization: migrating one can only produce a question the user has to
/// answer again (P0.3 — history never widens permission).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct LegacyPlanGrant {
    /// Identity of the legacy plan item; opaque to the kernel.
    pub plan_id: String,
    /// Workspace the legacy plan was approved for.
    pub workspace: PathBuf,
    /// When the legacy approval happened. Audit only — it never authorizes.
    pub approved_at_ms: u64,
    /// Scope the legacy record actually carried. `None` is the old `AllowPlan`
    /// path: every tool was allowed and no scope was ever recorded.
    #[serde(default)]
    pub explicit_scope: Option<ApprovalScope>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LegacyGrantStatus {
    /// Migrated, waiting for the user to re-confirm a scope. NOT an
    /// authorization: a task that references it cannot be dispatched.
    ScopeUnconfirmed,
    /// The user re-confirmed a scope no wider than the migrated baseline.
    Confirmed,
    /// The one-shot confirmation was spent by exactly one dispatch.
    Consumed,
    /// Refused or revoked. Terminal.
    Rejected,
}

impl LegacyGrantStatus {
    pub fn is_terminal(self) -> bool {
        matches!(self, LegacyGrantStatus::Consumed | LegacyGrantStatus::Rejected)
    }
    /// Only a re-confirmed grant may authorize a dispatch.
    pub fn authorizes_dispatch(self) -> bool {
        self == LegacyGrantStatus::Confirmed
    }
}

/// The widest scope a re-confirmation of `legacy` may produce. A legacy record
/// that carried a scope keeps exactly that scope; one that carried none (the
/// `AllowPlan` path) asks the `*`-inside-the-workspace question from
/// [`ApprovalScope::from_legacy_plan`]. Migration never derives anything wider
/// than what was recorded.
pub fn legacy_baseline_scope(legacy: &LegacyPlanGrant) -> ApprovalScope {
    match &legacy.explicit_scope {
        Some(scope) => ApprovalScope {
            tool_class: scope.tool_class.clone(),
            path_prefix: scope.path_prefix.as_deref().map(normalize_dir),
            description: scope.description.clone(),
        },
        None => ApprovalScope::from_legacy_plan(&legacy.workspace),
    }
}

/// Why `candidate` would authorize more than `baseline` allows, or `None` when
/// it stays within it. Widening is refused: a different tool class is not a
/// subset of a specific one, and dropping the path prefix removes the only
/// constraint the baseline had.
pub fn scope_widening(candidate: &ApprovalScope, baseline: &ApprovalScope) -> Option<String> {
    let class_ok = baseline.tool_class == "*" || candidate.tool_class == baseline.tool_class;
    if !class_ok {
        return Some(format!(
            "tool_class '{}' is not covered by '{}'",
            candidate.tool_class, baseline.tool_class
        ));
    }
    match (&baseline.path_prefix, &candidate.path_prefix) {
        (None, _) => None,
        (Some(base), None) => Some(format!(
            "path_prefix is unconstrained where the baseline limited it to {}",
            base.display()
        )),
        (Some(base), Some(candidate)) => {
            let candidate = normalize_dir(candidate);
            let base = normalize_dir(base);
            if candidate.starts_with(&base) {
                None
            } else {
                Some(format!(
                    "path {} is outside the baseline {}",
                    candidate.display(),
                    base.display()
                ))
            }
        }
    }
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
    fn a_path_that_does_not_exist_yet_inherits_its_ancestors_symlinks() {
        // A grant covers files the worker has not created yet; those cannot be
        // canonicalized, so their symlinked ancestors must still be resolved.
        let base = normalize_dir(Path::new("/tmp"));
        let child = normalize_dir(Path::new("/tmp/eb-kernel-absent/inner"));
        assert!(child.starts_with(&base), "{child:?} must be under {base:?}");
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

    fn legacy(explicit: Option<ApprovalScope>) -> LegacyPlanGrant {
        LegacyPlanGrant {
            plan_id: "plan-1".into(),
            workspace: PathBuf::from("/w"),
            approved_at_ms: 7,
            explicit_scope: explicit,
        }
    }

    #[test]
    fn a_scopeless_legacy_plan_asks_the_workspace_wildcard_question() {
        let baseline = legacy_baseline_scope(&legacy(None));
        assert_eq!(baseline.tool_class, "*");
        assert_eq!(baseline.path_prefix, Some(normalize_dir(Path::new("/w"))));
    }

    #[test]
    fn a_scoped_legacy_plan_keeps_exactly_the_scope_it_recorded() {
        let recorded = ApprovalScope {
            tool_class: "fs.write".into(),
            path_prefix: Some(PathBuf::from("/w/sub")),
            description: "recorded".into(),
        };
        let baseline = legacy_baseline_scope(&legacy(Some(recorded.clone())));
        assert_eq!(baseline.tool_class, "fs.write");
        assert_eq!(baseline.path_prefix, Some(normalize_dir(Path::new("/w/sub"))));
        assert_eq!(baseline.description, "recorded");
    }

    #[test]
    fn widening_a_migrated_scope_is_detected() {
        let baseline = legacy_baseline_scope(&legacy(Some(ApprovalScope {
            tool_class: "fs.write".into(),
            path_prefix: Some(PathBuf::from("/w")),
            description: String::new(),
        })));
        // Another tool class is not a subset of the recorded one.
        assert!(scope_widening(
            &ApprovalScope { tool_class: "terminal.exec".into(), path_prefix: Some("/w".into()), description: String::new() },
            &baseline
        )
        .is_some());
        // A wildcard is wider than a specific class.
        assert!(scope_widening(
            &ApprovalScope { tool_class: "*".into(), path_prefix: Some("/w".into()), description: String::new() },
            &baseline
        )
        .is_some());
        // Dropping the path constraint removes the only limit the baseline had.
        assert!(scope_widening(
            &ApprovalScope { tool_class: "fs.write".into(), path_prefix: None, description: String::new() },
            &baseline
        )
        .is_some());
        // A path outside the baseline prefix is outside the grant.
        assert!(scope_widening(
            &ApprovalScope { tool_class: "fs.write".into(), path_prefix: Some("/other".into()), description: String::new() },
            &baseline
        )
        .is_some());
        // Equal and narrower scopes stay inside it.
        assert!(scope_widening(&baseline, &baseline).is_none());
        assert!(scope_widening(
            &ApprovalScope { tool_class: "fs.write".into(), path_prefix: Some("/w/deep".into()), description: String::new() },
            &baseline
        )
        .is_none());
    }

    #[test]
    fn a_wildcard_baseline_still_bounds_the_path() {
        let baseline = legacy_baseline_scope(&legacy(None));
        assert!(scope_widening(
            &ApprovalScope { tool_class: "fs.write".into(), path_prefix: Some("/w/a".into()), description: String::new() },
            &baseline
        )
        .is_none());
        assert!(scope_widening(
            &ApprovalScope { tool_class: "*".into(), path_prefix: Some("/elsewhere".into()), description: String::new() },
            &baseline
        )
        .is_some());
    }

    #[test]
    fn only_a_reconfirmed_grant_authorizes_a_dispatch() {
        assert!(!LegacyGrantStatus::ScopeUnconfirmed.authorizes_dispatch());
        assert!(LegacyGrantStatus::Confirmed.authorizes_dispatch());
        assert!(!LegacyGrantStatus::Consumed.authorizes_dispatch());
        assert!(!LegacyGrantStatus::Rejected.authorizes_dispatch());
        assert!(LegacyGrantStatus::Consumed.is_terminal());
        assert!(LegacyGrantStatus::Rejected.is_terminal());
        assert!(!LegacyGrantStatus::ScopeUnconfirmed.is_terminal());
    }
}
