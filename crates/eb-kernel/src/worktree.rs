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
    let root_n = ensure_private_root(root)?;
    let path = root_n.join(id.as_str());
    if std::fs::symlink_metadata(&path).is_ok() {
        return Err(format!("worktree path {} already exists", path.display()));
    }
    let workdir = if ctx.rel_dir.as_os_str().is_empty() {
        path.clone()
    } else {
        path.join(&ctx.rel_dir)
    };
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
    let root_n = normalize_dir(root);
    check_candidate_paths(&root_n, &plan.path, &plan.workdir, ctx)?;
    let output = git_output(
        &ctx.repo_root,
        &[
            "worktree",
            "add",
            "-b",
            &plan.branch,
            plan.path.to_string_lossy().as_ref(),
        ],
    )?;
    if !output.status.success() {
        cleanup_failed_create(&root_n, &plan.path);
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(format!("git worktree add failed: {}", stderr.trim()));
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if let Err(e) = std::fs::set_permissions(&plan.path, std::fs::Permissions::from_mode(0o700))
        {
            cleanup_failed_create(&root_n, &plan.path);
            return Err(format!("cannot secure worktree {}: {e}", plan.path.display()));
        }
    }
    let path = normalize_dir(&plan.path);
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
    delete_branch(record)?;
    Ok(CleanupOutcome::Reclaimed)
}

fn cleanup_orphan_branch(record: &WorktreeRecord) -> Result<CleanupOutcome, String> {
    let branch_ref = format!("refs/heads/{}", record.branch);
    let exists = git_output(
        &record.repo_root,
        &["show-ref", "--verify", "--quiet", &branch_ref],
    )?;
    if !exists.status.success() {
        return Ok(CleanupOutcome::Reclaimed);
    }
    let range = format!("{}..{}", record.base_commit, branch_ref);
    let count = git_stdout(&record.repo_root, &["rev-list", "--count", &range])?;
    let commits: u64 = count
        .trim()
        .parse()
        .map_err(|_| "cannot parse rev-list count".to_string())?;
    if commits > 0 {
        return Ok(CleanupOutcome::Retained(format!(
            "{commits} unmerged commit(s) on branch {}",
            record.branch
        )));
    }
    delete_branch(record)?;
    Ok(CleanupOutcome::Reclaimed)
}

fn delete_branch(record: &WorktreeRecord) -> Result<(), String> {
    // `-D` is safe only after the caller proved the branch has no commits
    // beyond `base_commit` and the branch name is kernel-owned (validated).
    let output = git_output(
        &record.repo_root,
        &["branch", "-D", &record.branch],
    )?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(format!(
            "branch {} could not be removed: {}",
            record.branch,
            stderr.trim()
        ));
    }
    Ok(())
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
