//! Controlled per-task Git worktrees (FEAT#55 phase 3, §6).
//!
//! The kernel only ever creates worktrees for a task under its own private
//! root (`<data_dir>/worktrees/`, mode 0700) on a kernel-owned branch. A
//! worktree is bound to exactly one task, persisted in the snapshot, and is
//! reclaimed when the task reaches a final state. Reclamation never destroys
//! local modifications or unmerged commits: such a worktree is retained with
//! its record and reason. Path checks reuse `workdir.rs::overlaps` on
//! normalized paths, so a nested/symlinked workdir cannot alias the source.

use crate::approvals::normalize_dir;
use crate::id::*;
use crate::workdir::overlaps;
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
use std::process::Command;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WorktreeStatus {
    /// Created and bound to a task; attempts of that task run here.
    Active,
    /// Released and removed (clean, no commits beyond the base).
    Reclaimed,
    /// Released but kept on disk because it carries uncommitted or unmerged
    /// work. The record preserves the mapping path -> task/branch/base.
    Retained,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorktreeRecord {
    pub id: WorktreeId,
    pub task: TaskId,
    pub run: RunId,
    /// Normalized top-level of the source repository.
    pub repo_root: PathBuf,
    /// Normalized original task workdir.
    pub source_workdir: PathBuf,
    /// Normalized root directory of the created worktree.
    pub path: PathBuf,
    /// Effective directory handed to workers (worktree root + repo-relative
    /// subdirectory of the original task workdir).
    pub workdir: PathBuf,
    pub branch: String,
    pub base_commit: String,
    pub status: WorktreeStatus,
    #[serde(default)]
    pub retained_reason: Option<String>,
    pub created_at_ms: u64,
    #[serde(default)]
    pub released_at_ms: Option<u64>,
}

/// Facts learned about the source directory from git.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GitContext {
    pub repo_root: PathBuf,
    pub rel_dir: PathBuf,
    pub head_commit: String,
    pub source_workdir: PathBuf,
}

/// Paths planned for a new worktree before anything is created.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WorktreePlan {
    pub id: WorktreeId,
    pub path: PathBuf,
    pub workdir: PathBuf,
    pub branch: String,
    pub base_commit: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CreatedWorktree {
    pub path: PathBuf,
    pub workdir: PathBuf,
    pub branch: String,
    pub base_commit: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CleanupOutcome {
    Reclaimed,
    Retained(String),
}

fn git_output(dir: &Path, args: &[&str]) -> Result<std::process::Output, String> {
    Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(args)
        .env("GIT_TERMINAL_PROMPT", "0")
        .output()
        .map_err(|e| format!("cannot run git: {e}"))
}

fn git_stdout(dir: &Path, args: &[&str]) -> Result<String, String> {
    let output = git_output(dir, args)?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(format!("git {} failed: {}", args.join(" "), stderr.trim()));
    }
    Ok(String::from_utf8_lossy(&output.stdout).into_owned())
}

/// Resolve the git repository that owns `source`. Non-git directories are a
/// clean `Err` — callers fall back to the serial admission rule.
pub fn inspect_source(source: &Path) -> Result<GitContext, String> {
    let source_workdir = normalize_dir(source);
    if !source_workdir.is_dir() {
        return Err(format!(
            "source workdir {} is not a directory",
            source_workdir.display()
        ));
    }
    let top = git_stdout(&source_workdir, &["rev-parse", "--show-toplevel"])?;
    let top = top.trim();
    if top.is_empty() {
        return Err("git top-level is empty".into());
    }
    let repo_root = normalize_dir(Path::new(top));
    if !source_workdir.starts_with(&repo_root) {
        return Err(format!(
            "workdir {} is outside its git top-level {}",
            source_workdir.display(),
            repo_root.display()
        ));
    }
    let rel_dir = source_workdir
        .strip_prefix(&repo_root)
        .map_err(|_| "workdir is outside its git top-level".to_string())?
        .to_path_buf();
    if rel_dir
        .components()
        .any(|c| c.as_os_str() == ".git")
    {
        return Err("workdir is inside .git".into());
    }
    let head = git_stdout(&source_workdir, &["rev-parse", "--verify", "HEAD^{commit}"])?;
    let head_commit = head.trim().to_string();
    if head_commit.is_empty()
        || head_commit.len() > 64
        || !head_commit.bytes().all(|b| b.is_ascii_hexdigit())
    {
        return Err("git HEAD is not a commit".into());
    }
    Ok(GitContext {
        repo_root,
        rel_dir,
        head_commit,
        source_workdir,
    })
}

/// Ensure the kernel-owned worktree root exists and is private (0700).
pub fn ensure_private_root(root: &Path) -> Result<PathBuf, String> {
    match std::fs::symlink_metadata(root) {
        Ok(meta) => {
            if meta.file_type().is_symlink() {
                return Err(format!(
                    "worktree root {} is a symlink",
                    root.display()
                ));
            }
            if !meta.is_dir() {
                return Err(format!(
                    "worktree root {} is not a directory",
                    root.display()
                ));
            }
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            std::fs::create_dir_all(root)
                .map_err(|e| format!("cannot create worktree root {}: {e}", root.display()))?;
        }
        Err(e) => return Err(format!("cannot inspect worktree root {}: {e}", root.display())),
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(root, std::fs::Permissions::from_mode(0o700))
            .map_err(|e| format!("cannot secure worktree root {}: {e}", root.display()))?;
    }
    Ok(normalize_dir(root))
}

/// Kernel ids are generated as `wt_<hex>`; persisted/forged ids are accepted
/// only within a path-safe charset so they can never traverse directories.
fn validate_id(id: &WorktreeId) -> Result<(), String> {
    let s = id.as_str();
    if !s.starts_with("wt_")
        || s.len() <= 3
        || s.len() > 128
        || !s
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
    {
        return Err(format!("worktree id {s:?} is not a valid kernel worktree id"));
    }
    Ok(())
}

fn check_candidate_paths(
    root: &Path,
    candidate: &Path,
    candidate_workdir: &Path,
    ctx: &GitContext,
) -> Result<(), String> {
    let root_n = normalize_dir(root);
    let cand_n = normalize_dir(candidate);
    if cand_n == root_n || !cand_n.starts_with(&root_n) {
        return Err(format!(
            "worktree path {} is outside {}",
            cand_n.display(),
            root_n.display()
        ));
    }
    if overlaps(&cand_n, &ctx.source_workdir) || overlaps(&cand_n, &ctx.repo_root) {
        return Err(format!(
            "worktree path {} overlaps source {}",
            cand_n.display(),
            ctx.repo_root.display()
        ));
    }
    let wd_n = normalize_dir(candidate_workdir);
    if !wd_n.starts_with(&cand_n) {
        return Err("effective workdir is outside the worktree".into());
    }
    if overlaps(&wd_n, &ctx.source_workdir) || overlaps(&wd_n, &ctx.repo_root) {
        return Err(format!(
            "worktree workdir {} overlaps source {}",
            wd_n.display(),
            ctx.repo_root.display()
        ));
    }
    Ok(())
}

/// Validate the path plan without touching the filesystem beyond the private
/// root directory. The caller can run authorization/admission checks on the
/// planned paths before calling [`create_planned`].
pub fn plan(ctx: &GitContext, root: &Path, id: WorktreeId) -> Result<WorktreePlan, String> {
    validate_id(&id)?;
    let root_n = ensure_private_root(root)?;
    let candidate = root_n.join(id.as_str());
    if std::fs::symlink_metadata(&candidate).is_ok() {
        return Err(format!("worktree path {} already exists", candidate.display()));
    }
    // Check and return the same normalized path: git resolves `..` itself, so
    // an un-normalized candidate could land outside the private root.
    let path = normalize_dir(&candidate);
    if path != candidate || path.parent() != Some(root_n.as_path()) {
        return Err(format!(
            "worktree path {} is not the normalized candidate {}",
            path.display(),
            candidate.display()
        ));
    }
    let raw_workdir = if ctx.rel_dir.as_os_str().is_empty() {
        path.clone()
    } else {
        path.join(&ctx.rel_dir)
    };
    let workdir = normalize_dir(&raw_workdir);
    check_candidate_paths(&root_n, &path, &workdir, ctx)?;
    let branch = format!("evobuddy/{id}");
    let existed = git_output(
        &ctx.repo_root,
        &["show-ref", "--verify", "--quiet", &format!("refs/heads/{branch}")],
    )?;
    if existed.status.success() {
        return Err(format!("branch {branch} already exists"));
    }
    Ok(WorktreePlan {
        id,
        path,
        workdir,
        branch,
        base_commit: ctx.head_commit.clone(),
    })
}

fn cleanup_failed_create(root: &Path, path: &Path) {
    let root_n = normalize_dir(root);
    let path_n = normalize_dir(path);
    if path_n == root_n || !path_n.starts_with(&root_n) {
        return;
    }
    if let Ok(meta) = std::fs::symlink_metadata(path) {
        if meta.file_type().is_symlink() {
            let _ = std::fs::remove_file(path);
        } else if meta.is_dir() {
            let _ = std::fs::remove_dir_all(path);
        }
    }
}

/// Create the git worktree for a validated plan. Never uses `--force`.
pub fn create_planned(
    ctx: &GitContext,
    root: &Path,
    plan: &WorktreePlan,
) -> Result<CreatedWorktree, String> {
    validate_id(&plan.id)?;
    let expected_branch = format!("evobuddy/{}", plan.id);
    if plan.branch != expected_branch {
        return Err(format!(
            "branch {} is not the kernel branch for {}",
            plan.branch, plan.id
        ));
    }
    let root_n = normalize_dir(root);
    let expected_path = root_n.join(plan.id.as_str());
    let plan_path = normalize_dir(&plan.path);
    if plan_path != expected_path {
        return Err(format!(
            "worktree plan path {} is not the normalized candidate {}",
            plan.path.display(),
            expected_path.display()
        ));
    }
    check_candidate_paths(&root_n, &plan_path, &plan.workdir, ctx)?;
    let output = git_output(
        &ctx.repo_root,
        &[
            "worktree",
            "add",
            "-b",
            &plan.branch,
            plan_path.to_string_lossy().as_ref(),
        ],
    )?;
    if !output.status.success() {
        cleanup_failed_create(&root_n, &plan_path);
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(format!("git worktree add failed: {}", stderr.trim()));
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if let Err(e) = std::fs::set_permissions(&plan_path, std::fs::Permissions::from_mode(0o700))
        {
            cleanup_failed_create(&root_n, &plan_path);
            return Err(format!("cannot secure worktree {}: {e}", plan_path.display()));
        }
    }
    let path = normalize_dir(&plan_path);
    let workdir = normalize_dir(&plan.workdir);
    if !workdir.is_dir() {
        cleanup_failed_create(&root_n, &path);
        return Err(format!(
            "worktree workdir {} was not created",
            workdir.display()
        ));
    }
    if let Err(reason) = check_candidate_paths(&root_n, &path, &workdir, ctx) {
        cleanup_failed_create(&root_n, &path);
        return Err(reason);
    }
    Ok(CreatedWorktree {
        path,
        workdir,
        branch: plan.branch.clone(),
        base_commit: plan.base_commit.clone(),
    })
}

/// Record fields are persisted state; validate everything that decides what
/// git/remove operations may run before using any of it.
fn validate_record(root: &Path, record: &WorktreeRecord) -> Result<PathBuf, String> {
    validate_id(&record.id)?;
    let expected_branch = format!("evobuddy/{}", record.id);
    if record.branch != expected_branch {
        return Err(format!(
            "branch {} is not the kernel branch for {}",
            record.branch, record.id
        ));
    }
    if record.base_commit.is_empty()
        || record.base_commit.len() > 64
        || !record.base_commit.bytes().all(|b| b.is_ascii_hexdigit())
    {
        return Err("base_commit is not a hex commit id".into());
    }
    let raw = record.path.as_path();
    if let Ok(meta) = std::fs::symlink_metadata(raw) {
        if meta.file_type().is_symlink() {
            return Err(format!("worktree path {} is a symlink", raw.display()));
        }
    }
    let root_n = normalize_dir(root);
    let path_n = normalize_dir(raw);
    if path_n == root_n || !path_n.starts_with(&root_n) {
        return Err(format!(
            "worktree path {} is outside {}",
            path_n.display(),
            root_n.display()
        ));
    }
    Ok(path_n)
}

/// Inspect a worktree and reclaim it only when provably safe: no local
/// changes and no commits beyond the creation base. Otherwise retain it with
/// a reason — unmerged work is never destroyed.
pub fn cleanup(root: &Path, record: &WorktreeRecord) -> Result<CleanupOutcome, String> {
    let path = validate_record(root, record)?;
    if std::fs::symlink_metadata(&path).is_err() {
        // Directory already gone: still try to drop a clean kernel branch.
        return cleanup_orphan_branch(record);
    }
    let status = git_stdout(&path, &["status", "--porcelain"])?;
    if !status.trim().is_empty() {
        return Ok(CleanupOutcome::Retained(
            "uncommitted changes in worktree".into(),
        ));
    }
    let range = format!("{}..HEAD", record.base_commit);
    let count = git_stdout(&path, &["rev-list", "--count", &range])?;
    let commits: u64 = count
        .trim()
        .parse()
        .map_err(|_| format!("cannot parse rev-list count {:?}", count.trim()))?;
    if commits > 0 {
        return Ok(CleanupOutcome::Retained(format!(
            "{commits} unmerged commit(s) on branch {}",
            record.branch
        )));
    }
    // Re-check the branch ref itself before touching anything. A surviving
    // process can commit into the worktree between the first rev-list and the
    // removal; verifying the branch tip keeps the worktree on disk in that
    // case, and the expected-tip ref deletion below closes the remaining race.
    let verified_tip = match check_branch_base(&record.repo_root, &record.branch, &record.base_commit)? {
        BranchCheck::Missing => {
            return Ok(CleanupOutcome::Retained(format!(
                "branch {} is missing",
                record.branch
            )));
        }
        BranchCheck::Unmerged(commits) => {
            return Ok(CleanupOutcome::Retained(format!(
                "{commits} unmerged commit(s) on branch {}",
                record.branch
            )));
        }
        BranchCheck::BaseOnly(tip) => tip,
    };
    let output = git_output(
        &record.repo_root,
        &["worktree", "remove", path.to_string_lossy().as_ref()],
    )?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Ok(CleanupOutcome::Retained(format!(
            "git worktree remove kept the worktree: {}",
            stderr.trim()
        )));
    }
    match delete_branch_at_tip(&record.repo_root, &record.branch, &verified_tip)? {
        BranchDelete::Deleted => Ok(CleanupOutcome::Reclaimed),
        BranchDelete::Retained(reason) => Ok(CleanupOutcome::Retained(reason)),
    }
}

#[derive(Debug)]
enum BranchCheck {
    Missing,
    BaseOnly(String),
    Unmerged(u64),
}

#[derive(Debug)]
enum BranchDelete {
    Deleted,
    Retained(String),
}

fn branch_tip(repo_root: &Path, branch: &str) -> Result<Option<String>, String> {
    let ref_name = format!("refs/heads/{branch}");
    let output = git_output(
        repo_root,
        &["rev-parse", "--verify", "--quiet", &format!("{ref_name}^{{commit}}")],
    )?;
    if !output.status.success() {
        if output.status.code() == Some(1) {
            return Ok(None);
        }
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(format!("git rev-parse {ref_name} failed: {}", stderr.trim()));
    }
    let tip = String::from_utf8_lossy(&output.stdout).trim().to_string();
    if tip.is_empty() || tip.len() > 64 || !tip.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(format!("branch {branch} resolved to invalid commit {tip:?}"));
    }
    Ok(Some(tip))
}

/// Verify the branch tip against `base_commit`. Returns the verified tip so
/// the caller can delete exactly that ref value atomically with update-ref.
fn check_branch_base(
    repo_root: &Path,
    branch: &str,
    base_commit: &str,
) -> Result<BranchCheck, String> {
    let Some(tip) = branch_tip(repo_root, branch)? else {
        return Ok(BranchCheck::Missing);
    };
    let range = format!("{base_commit}..{tip}");
    let count = git_stdout(repo_root, &["rev-list", "--count", &range])?;
    let commits: u64 = count
        .trim()
        .parse()
        .map_err(|_| format!("cannot parse rev-list count {:?}", count.trim()))?;
    if commits > 0 {
        Ok(BranchCheck::Unmerged(commits))
    } else {
        Ok(BranchCheck::BaseOnly(tip))
    }
}

fn cleanup_orphan_branch(record: &WorktreeRecord) -> Result<CleanupOutcome, String> {
    match check_branch_base(&record.repo_root, &record.branch, &record.base_commit)? {
        BranchCheck::Missing => Ok(CleanupOutcome::Reclaimed),
        BranchCheck::Unmerged(commits) => Ok(CleanupOutcome::Retained(format!(
            "{commits} unmerged commit(s) on branch {}",
            record.branch
        ))),
        BranchCheck::BaseOnly(tip) => {
            match delete_branch_at_tip(&record.repo_root, &record.branch, &tip)? {
                BranchDelete::Deleted => Ok(CleanupOutcome::Reclaimed),
                BranchDelete::Retained(reason) => Ok(CleanupOutcome::Retained(reason)),
            }
        }
    }
}

/// Delete the kernel branch only if the ref still points at the exact tip that
/// was verified to carry no commits beyond the base. `update-ref -d <ref>
/// <old>` is a compare-and-swap: if a commit landed after the check, or the
/// branch moved to another tip, git refuses the delete and the branch (with
/// its commits) is retained.
fn delete_branch_at_tip(
    repo_root: &Path,
    branch: &str,
    expected_tip: &str,
) -> Result<BranchDelete, String> {
    let ref_name = format!("refs/heads/{branch}");
    let output = git_output(repo_root, &["update-ref", "-d", &ref_name, expected_tip])?;
    if output.status.success() {
        return Ok(BranchDelete::Deleted);
    }
    let stderr = String::from_utf8_lossy(&output.stderr);
    if branch_tip(repo_root, branch)?.is_none() {
        return Ok(BranchDelete::Deleted);
    }
    Ok(BranchDelete::Retained(format!(
        "branch {branch} changed after verification; kept (expected {expected_tip}): {}",
        stderr.trim()
    )))
}

/// Result of reconciling a `Reclaimed` record's branch on owner restart.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum ReclaimedBranchOutcome {
    /// The branch is gone; nothing to do.
    Absent,
    /// A base-only branch recreated after the CAS delete was removed.
    Deleted,
    /// A surviving branch was kept (unmerged work or concurrent movement).
    Retained(String),
}

/// Reconcile a `Reclaimed` record whose branch was recreated after the
/// cleanup CAS delete by a surviving in-flight writer. A base-only orphan is
/// removed with the same expected-tip CAS; a branch carrying commits (or that
/// moves during deletion) is kept and reported.
pub(crate) fn reconcile_reclaimed_branch(
    root: &Path,
    record: &WorktreeRecord,
) -> Result<ReclaimedBranchOutcome, String> {
    validate_record(root, record)?;
    match check_branch_base(&record.repo_root, &record.branch, &record.base_commit)? {
        BranchCheck::Missing => Ok(ReclaimedBranchOutcome::Absent),
        BranchCheck::Unmerged(commits) => Ok(ReclaimedBranchOutcome::Retained(format!(
            "branch {} reappeared after reclaim with {commits} unmerged commit(s)",
            record.branch
        ))),
        BranchCheck::BaseOnly(tip) => match delete_branch_at_tip(
            &record.repo_root,
            &record.branch,
            &tip,
        )? {
            BranchDelete::Deleted => Ok(ReclaimedBranchOutcome::Deleted),
            BranchDelete::Retained(reason) => Ok(ReclaimedBranchOutcome::Retained(format!(
                "branch {} reappeared after reclaim and changed during cleanup: {reason}",
                record.branch
            ))),
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn record(path: &str, branch: &str) -> WorktreeRecord {
        WorktreeRecord {
            id: WorktreeId("wt_test".into()),
            task: TaskId::new(),
            run: RunId::new(),
            repo_root: PathBuf::from("/repo"),
            source_workdir: PathBuf::from("/repo"),
            path: PathBuf::from(path),
            workdir: PathBuf::from(path),
            branch: branch.into(),
            base_commit: "a".repeat(40),
            status: WorktreeStatus::Active,
            retained_reason: None,
            created_at_ms: 0,
            released_at_ms: None,
        }
    }

    #[test]
    fn cleanup_refuses_paths_outside_the_private_root() {
        let root = std::env::temp_dir().join(format!("eb-wt-root-{}", WorktreeId::new()));
        std::fs::create_dir_all(&root).unwrap();
        let outside = root.parent().unwrap().join(format!("eb-wt-victim-{}", std::process::id()));
        std::fs::create_dir_all(&outside).unwrap();
        let escaped = root.join("../").join(outside.file_name().unwrap());

        let err = cleanup(&root, &record(&escaped.to_string_lossy(), "evobuddy/wt_test"))
            .unwrap_err();
        assert!(err.contains("outside"), "{err}");
        assert!(outside.is_dir(), "an outside directory must never be removed");

        // A forged branch name is refused before any git command could run.
        let inside = root.join("wt_test");
        let err = cleanup(&root, &record(&inside.to_string_lossy(), "main")).unwrap_err();
        assert!(err.contains("not the kernel branch"), "{err}");

        std::fs::remove_dir_all(&root).ok();
        std::fs::remove_dir_all(&outside).ok();
    }
}
