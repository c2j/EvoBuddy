//! Controlled worktree lifecycle tests (FEAT#55 §6 phase 3).
//!
//! These tests use real temporary git repositories; the kernel shells out to
//! `git` for creation/cleanup, so a fake repository would not exercise the
//! actual safety checks (status, unmerged commits, branch removal).

use eb_kernel::*;
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// Tests that prepend a git shim to PATH serialize on this lock; other tests
/// only ever see the shim delegate to the real git binary.
static SHIM_ENV_LOCK: Mutex<()> = Mutex::new(());

fn tmpdir(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "eb-kernel-wt-{tag}-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn canon(path: &Path) -> PathBuf {
    std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf())
}

fn git(dir: &Path, args: &[&str]) -> std::process::Output {
    Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(args)
        .env("GIT_TERMINAL_PROMPT", "0")
        .output()
        .expect("git must be runnable")
}

fn git_ok(dir: &Path, args: &[&str]) -> String {
    let out = git(dir, args);
    assert!(
        out.status.success(),
        "git {:?} failed: {}",
        args,
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).into_owned()
}

fn git_repo(tag: &str) -> PathBuf {
    let repo = tmpdir(tag);
    git_ok(&repo, &["init"]);
    git_ok(&repo, &["config", "user.email", "test@evobuddy.invalid"]);
    git_ok(&repo, &["config", "user.name", "Eb Test"]);
    std::fs::write(repo.join("README.md"), "hello\n").unwrap();
    git_ok(&repo, &["add", "README.md"]);
    git_ok(&repo, &["commit", "-m", "init"]);
    repo
}

fn real_git() -> String {
    if let Some(path) = std::env::var_os("PATH") {
        for dir in std::env::split_paths(&path) {
            let candidate = dir.join("git");
            {
                #[cfg(unix)]
                {
                    use std::os::unix::fs::PermissionsExt;
                    if candidate
                        .metadata()
                        .map(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
                        .unwrap_or(false)
                    {
                        return candidate.to_string_lossy().into_owned();
                    }
                }
                #[cfg(not(unix))]
                if candidate.is_file() {
                    return candidate.to_string_lossy().into_owned();
                }
            }
        }
    }
    "/usr/bin/git".into()
}

fn write_shim(dir: &Path, body: &str) -> PathBuf {
    let script = dir.join("git");
    std::fs::write(&script, body).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    script
}

struct ShimEnv {
    old_path: Option<OsString>,
    saved: Vec<(&'static str, Option<OsString>)>,
}

impl ShimEnv {
    fn apply(shim_dir: &Path, vars: &[(&'static str, String)]) -> Self {
        let old_path = std::env::var_os("PATH");
        let mut saved = Vec::new();
        for (key, value) in vars {
            saved.push((*key, std::env::var_os(key)));
            std::env::set_var(key, value);
        }
        let base = old_path.clone().unwrap_or_default();
        std::env::set_var(
            "PATH",
            format!("{}:{}", shim_dir.display(), base.to_string_lossy()),
        );
        Self { old_path, saved }
    }
}

impl Drop for ShimEnv {
    fn drop(&mut self) {
        for (key, value) in self.saved.drain(..) {
            match value {
                Some(value) => std::env::set_var(key, value),
                None => std::env::remove_var(key),
            }
        }
        match &self.old_path {
            Some(value) => std::env::set_var("PATH", value),
            None => std::env::remove_var("PATH"),
        }
    }
}

fn caps() -> AgentCapabilities {
    AgentCapabilities {
        resume_session: false,
        structured_events: true,
        workspace_constraint: true,
        permission_approval: true,
        cancel_confirm: true,
        exit_probe: true,
        max_concurrent: None,
        notes: vec![],
    }
}

fn config(policy: DirPolicy) -> KernelConfig {
    KernelConfig {
        cancel_grace: Duration::from_millis(80),
        dir_policy: policy,
        ..KernelConfig::default()
    }
}

fn task_spec(dir: &Path) -> TaskSpec {
    TaskSpec {
        prompt: "do the thing".into(),
        workdir: dir.to_path_buf(),
        agent_factory: "fake".into(),
        read_only: false,
        requires_approval: false,
        legacy_grant: None,
        meta: serde_json::Value::Null,
    }
}

fn long_running() -> Vec<FakeStep> {
    vec![FakeStep::WaitThen {
        ms: 60_000,
        on_done: vec![WorkerEvent::Exited { code: Some(0) }],
    }]
}

fn ok_steps() -> Vec<FakeStep> {
    vec![FakeStep::Emit(vec![
        WorkerEvent::Result {
            outcome: DispatchOutcome::Succeeded { output: "done".into() },
        },
        WorkerEvent::Exited { code: Some(0) },
    ])]
}

fn failing_steps(reason: &str) -> Vec<FakeStep> {
    vec![FakeStep::Emit(vec![
        WorkerEvent::Result {
            outcome: DispatchOutcome::Failed { reason: reason.into() },
        },
        WorkerEvent::Exited { code: Some(1) },
    ])]
}

fn wait_for<F: FnMut() -> bool>(mut f: F, timeout: Duration) -> bool {
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        if f() {
            return true;
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    false
}

fn has_event(k: &Kernel, pred: impl Fn(&KernelEvent) -> bool) -> bool {
    k.events_since(EventCursor(0)).iter().any(|e| pred(&e.event))
}

fn worker_exited(k: &Kernel, dispatch: &DispatchId) -> bool {
    k.get_dispatch(dispatch)
        .and_then(|d| k.worker(&d.worker))
        .map(|w| w.status == WorkerStatus::Exited)
        .unwrap_or(false)
}

#[test]
fn queue_conflict_allocates_an_isolated_worktree_and_reclaims_it_after_exit() {
    let data = tmpdir("queue-data");
    let repo = git_repo("queue-repo");
    let f = Arc::new(FakeFactory::new(caps()));
    f.push_script(long_running());
    f.push_script(ok_steps());
    let k = Kernel::open(&data, vec![f], config(DirPolicy::Queue)).unwrap();
    let ctl = k.control_session();
    let run = k.create_run(&ctl, "goal", IdempotencyKey::new("run-wt-q")).unwrap();
    let a = k
        .add_task(&ctl, &run, task_spec(&repo), IdempotencyKey::new("t-wt-q-a"))
        .unwrap();
    let b = k
        .add_task(&ctl, &run, task_spec(&repo), IdempotencyKey::new("t-wt-q-b"))
        .unwrap();

    let da = k.dispatch(&ctl, &a, IdempotencyKey::new("d-wt-q-a")).unwrap();
    assert!(wait_for(
        || k.get_dispatch(&da).unwrap().status == DispatchStatus::Running,
        Duration::from_secs(5)
    ));

    // Queue policy + allocatable worktree: the second task starts in its own
    // worktree instead of being parked Blocked.
    let db = k
        .dispatch(&ctl, &b, IdempotencyKey::new("d-wt-q-b"))
        .expect("a git worktree must be allocated instead of parking the task");
    assert!(
        wait_for(
            || k.worktrees_of_task(&b)
                .iter()
                .any(|w| w.status == WorktreeStatus::Reclaimed),
            Duration::from_secs(5)
        ),
        "the clean worktree must be reclaimed after the task's worker exits"
    );

    let records = k.worktrees_of_task(&b);
    assert_eq!(records.len(), 1);
    let rec = &records[0];
    assert_eq!(rec.task, b);
    assert_eq!(rec.run, run);
    assert_eq!(rec.status, WorktreeStatus::Reclaimed);
    assert!(rec.released_at_ms.is_some());
    assert_eq!(rec.branch, format!("evobuddy/{}", rec.id));
    assert_eq!(rec.repo_root, canon(&repo));
    assert_eq!(rec.source_workdir, canon(&repo));
    assert!(
        rec.path.starts_with(canon(&data).join("worktrees")),
        "worktree must live under the kernel's private root: {}",
        rec.path.display()
    );
    assert!(!rec.path.exists(), "reclaimed worktree directory must be gone");
    assert!(
        !git(&repo, &["show-ref", "--verify", "--quiet", &format!("refs/heads/{}", rec.branch)])
            .status
            .success(),
        "the kernel branch must be removed with the clean worktree"
    );

    let dispatch_b = k.get_dispatch(&db).unwrap();
    let worker_b = k.worker(&dispatch_b.worker).unwrap();
    assert_eq!(worker_b.workdir, rec.workdir);
    assert_eq!(worker_b.workdir, rec.path);
    assert_ne!(worker_b.workdir, rec.source_workdir);
    // The task keeps its original spec; only attempts run in the worktree.
    assert_eq!(k.task(&b).unwrap().spec.workdir, repo);

    assert!(has_event(&k, |e| matches!(
        e,
        KernelEvent::WorktreeAllocated { worktree, task, path, branch, .. }
            if *worktree == rec.id && *task == b
                && *path == rec.path.to_string_lossy()
                && *branch == rec.branch
    )));
    assert!(has_event(&k, |e| matches!(
        e,
        KernelEvent::WorktreeReleased { worktree, task, reclaimed: true, reason: None }
            if *worktree == rec.id && *task == b
    )));

    k.cancel_dispatch(&ctl, &da).unwrap();
    assert!(wait_for(
        || k.get_dispatch(&da).map(|d| d.status.is_terminal()).unwrap_or(false)
            && worker_exited(&k, &da),
        Duration::from_secs(5)
    ));
    drop(k);
    std::fs::remove_dir_all(&data).ok();
    std::fs::remove_dir_all(&repo).ok();
}

#[test]
fn a_worktree_with_local_changes_is_retained_never_destroyed() {
    let data = tmpdir("retain-data");
    let repo = git_repo("retain-repo");
    let f = Arc::new(FakeFactory::new(caps()));
    let k = Kernel::open(&data, vec![f], config(DirPolicy::Reject)).unwrap();
    let ctl = k.control_session();
    let run = k.create_run(&ctl, "goal", IdempotencyKey::new("run-wt-r")).unwrap();
    let task = k
        .add_task(&ctl, &run, task_spec(&repo), IdempotencyKey::new("t-wt-r"))
        .unwrap();

    // Explicit allocation is idempotent while active.
    let rec = k.allocate_worktree(&ctl, &task).unwrap();
    assert_eq!(rec.status, WorktreeStatus::Active);
    assert!(rec.path.is_dir());
    assert!(rec.workdir.is_dir());
    let again = k.allocate_worktree(&ctl, &task).unwrap();
    assert_eq!(again.id, rec.id);
    let allocated_events = k
        .events_since(EventCursor(0))
        .into_iter()
        .filter(|e| matches!(&e.event, KernelEvent::WorktreeAllocated { task: t, .. } if *t == task))
        .count();
    assert_eq!(allocated_events, 1);

    // Uncommitted work must be retained, never destroyed.
    let dirty = rec.workdir.join("dirty.txt");
    std::fs::write(&dirty, "uncommitted work\n").unwrap();
    let retained = k.reclaim_worktree(&ctl, &rec.id).unwrap();
    assert_eq!(retained.status, WorktreeStatus::Retained);
    assert!(
        retained
            .retained_reason
            .as_deref()
            .is_some_and(|r| r.contains("uncommitted")),
        "{:?}",
        retained.retained_reason
    );
    assert!(rec.path.is_dir(), "retained worktree must stay on disk");
    assert_eq!(std::fs::read_to_string(&dirty).unwrap(), "uncommitted work\n");
    assert!(git(&repo, &["show-ref", "--verify", "--quiet", &format!("refs/heads/{}", rec.branch)])
        .status
        .success());
    assert!(has_event(&k, |e| matches!(
        e,
        KernelEvent::WorktreeReleased { worktree, reclaimed: false, reason: Some(reason), .. }
            if *worktree == rec.id && reason.contains("uncommitted")
    )));

    // A local commit beyond the base is also unmerged work: still retained.
    git_ok(&rec.path, &["add", "dirty.txt"]);
    git_ok(&rec.path, &["commit", "-m", "local work"]);
    let local_head = git_ok(&rec.path, &["rev-parse", "HEAD"]).trim().to_string();
    assert_ne!(local_head, rec.base_commit);
    let retained2 = k.reclaim_worktree(&ctl, &rec.id).unwrap();
    assert_eq!(retained2.status, WorktreeStatus::Retained);
    assert!(
        retained2
            .retained_reason
            .as_deref()
            .is_some_and(|r| r.contains("unmerged commit")),
        "{:?}",
        retained2.retained_reason
    );
    assert_eq!(git_ok(&rec.path, &["rev-parse", "HEAD"]).trim(), local_head);
    assert!(dirty.is_file());
    assert_eq!(retained2.branch, rec.branch);
    assert_eq!(retained2.base_commit, rec.base_commit);
    assert_eq!(retained2.task, task);
    assert_eq!(retained2.run, run);

    drop(ctl);
    k.shutdown();
    drop(k);
    // Restart: the retained mapping and dirty work survive reconciliation.
    let f2 = Arc::new(FakeFactory::new(caps()));
    let k = Kernel::open(&data, vec![f2], config(DirPolicy::Reject)).unwrap();
    let persisted = k.worktree(&rec.id).expect("worktree record survives restart");
    assert_eq!(persisted.status, WorktreeStatus::Retained);
    assert_eq!(persisted.branch, rec.branch);
    assert_eq!(persisted.base_commit, rec.base_commit);
    assert_eq!(persisted.task, task);
    assert_eq!(persisted.path, rec.path);
    assert_eq!(std::fs::read_to_string(&dirty).unwrap(), "uncommitted work\n");
    assert!(k.task(&task).is_some());

    drop(k);
    std::fs::remove_dir_all(&data).ok();
    std::fs::remove_dir_all(&repo).ok();
}

#[test]
fn explicit_worktree_api_is_audited_and_refuses_bad_calls() {
    let data = tmpdir("explicit-data");
    let repo = git_repo("explicit-repo");
    // A nested task workdir maps to the same subdirectory inside the worktree.
    std::fs::create_dir_all(repo.join("sub")).unwrap();
    std::fs::write(repo.join("sub").join("note.txt"), "nested\n").unwrap();
    git_ok(&repo, &["add", "sub/note.txt"]);
    git_ok(&repo, &["commit", "-m", "add subdir"]);
    let nested = repo.join("sub");

    let f = Arc::new(FakeFactory::new(caps()));
    let k = Kernel::open(&data, vec![f], config(DirPolicy::Reject)).unwrap();
    let ctl = k.control_session();
    let obs = k.observer_session();
    let run = k.create_run(&ctl, "goal", IdempotencyKey::new("run-wt-e")).unwrap();
    let task = k
        .add_task(&ctl, &run, task_spec(&nested), IdempotencyKey::new("t-wt-e"))
        .unwrap();

    // Observer may not allocate or reclaim: both refusals leave an audit line.
    assert!(matches!(
        k.allocate_worktree(&obs, &task),
        Err(KernelError::NeedsControl(_))
    ));
    assert!(matches!(
        k.reclaim_worktree(&obs, &WorktreeId::new()),
        Err(KernelError::NeedsControl(_))
    ));

    // Non-git source falls back to WorktreeUnavailable and is audited.
    let non_git = tmpdir("explicit-nongit");
    let run2 = k.create_run(&ctl, "goal2", IdempotencyKey::new("run-wt-e2")).unwrap();
    let task2 = k
        .add_task(&ctl, &run2, task_spec(&non_git), IdempotencyKey::new("t-wt-e2"))
        .unwrap();
    match k.allocate_worktree(&ctl, &task2) {
        Err(KernelError::WorktreeUnavailable { reason }) => {
            assert!(!reason.is_empty());
        }
        other => panic!("expected WorktreeUnavailable, got {other:?}"),
    }
    assert!(k.worktrees_of_task(&task2).is_empty());

    // Unknown worktree id.
    let missing = WorktreeId::new();
    assert!(matches!(
        k.reclaim_worktree(&ctl, &missing),
        Err(KernelError::NotFound(_))
    ));

    // Clean explicit allocation + clean explicit reclaim.
    let rec = k.allocate_worktree(&ctl, &task).unwrap();
    assert_eq!(rec.status, WorktreeStatus::Active);
    assert_eq!(rec.workdir, rec.path.join("sub"));
    assert!(rec.workdir.is_dir());
    assert!(rec.workdir.join("note.txt").is_file());
    assert_ne!(rec.workdir, canon(&nested));

    let reclaimed = k.reclaim_worktree(&ctl, &rec.id).unwrap();
    assert_eq!(reclaimed.status, WorktreeStatus::Reclaimed);
    assert!(!rec.path.exists());
    assert!(!git(&repo, &["show-ref", "--verify", "--quiet", &format!("refs/heads/{}", rec.branch)])
        .status
        .success());
    // Reclaiming twice is an idempotent no-op with no duplicate event.
    let reclaimed2 = k.reclaim_worktree(&ctl, &rec.id).unwrap();
    assert_eq!(reclaimed2.status, WorktreeStatus::Reclaimed);
    let released_events = k
        .events_since(EventCursor(0))
        .into_iter()
        .filter(|e| matches!(&e.event, KernelEvent::WorktreeReleased { worktree, .. } if *worktree == rec.id))
        .count();
    assert_eq!(released_events, 1);
    // The mapping survives deletion.
    let kept = k.worktree(&rec.id).unwrap();
    assert_eq!(kept.task, task);
    assert_eq!(kept.branch, rec.branch);
    assert_eq!(kept.base_commit, rec.base_commit);
    assert_eq!(kept.path, rec.path);

    // Audit: one line per call for both worktree entry points, allowed and refused.
    let events = k.events_since(EventCursor(0));
    let allocate_audits: Vec<(bool, Option<String>)> = events
        .iter()
        .filter_map(|e| match &e.event {
            KernelEvent::EntryAudited { op, allowed, reason, .. } if op == "allocate_worktree" => {
                Some((*allowed, reason.clone()))
            }
            _ => None,
        })
        .collect();
    // obs refusal, non-git refusal, clean allocation
    assert_eq!(allocate_audits.len(), 3, "{allocate_audits:?}");
    assert_eq!(allocate_audits.iter().filter(|(a, _)| *a).count(), 1);
    let refused_alloc = allocate_audits.iter().filter(|(a, _)| !*a).count();
    assert_eq!(refused_alloc, 2);
    assert!(allocate_audits
        .iter()
        .filter(|(a, _)| !*a)
        .all(|(_, r)| r.is_some()));

    let reclaim_audits: Vec<(bool, Option<String>)> = events
        .iter()
        .filter_map(|e| match &e.event {
            KernelEvent::EntryAudited { op, allowed, reason, .. } if op == "reclaim_worktree" => {
                Some((*allowed, reason.clone()))
            }
            _ => None,
        })
        .collect();
    // obs refusal, unknown id refusal, clean reclaim, idempotent reclaim
    assert_eq!(reclaim_audits.len(), 4, "{reclaim_audits:?}");
    assert_eq!(reclaim_audits.iter().filter(|(a, _)| *a).count(), 2);
    assert!(reclaim_audits
        .iter()
        .filter(|(a, _)| !*a)
        .all(|(_, r)| r.is_some()));

    drop(k);
    std::fs::remove_dir_all(&data).ok();
    std::fs::remove_dir_all(&repo).ok();
    std::fs::remove_dir_all(&non_git).ok();
}

#[test]
fn a_retry_reuses_the_bound_worktree_until_the_task_finishes() {
    let data = tmpdir("retry-data");
    let repo = git_repo("retry-repo");
    let f = Arc::new(FakeFactory::new(caps()));
    f.push_script(long_running());
    f.push_script(failing_steps("first attempt failed"));
    f.push_script(ok_steps());
    let k = Kernel::open(&data, vec![f], config(DirPolicy::Queue)).unwrap();
    let ctl = k.control_session();
    let run = k.create_run(&ctl, "goal", IdempotencyKey::new("run-wt-rt")).unwrap();
    let a = k
        .add_task(&ctl, &run, task_spec(&repo), IdempotencyKey::new("t-wt-rt-a"))
        .unwrap();
    let b = k
        .add_task_with(
            &ctl,
            &run,
            task_spec(&repo),
            TaskScheduling { max_attempts: 2, ..Default::default() },
            IdempotencyKey::new("t-wt-rt-b"),
        )
        .unwrap();

    let da = k.dispatch(&ctl, &a, IdempotencyKey::new("d-wt-rt-a")).unwrap();
    assert!(wait_for(
        || k.get_dispatch(&da).unwrap().status == DispatchStatus::Running,
        Duration::from_secs(5)
    ));
    let db1 = k.dispatch(&ctl, &b, IdempotencyKey::new("d-wt-rt-b1")).unwrap();
    assert!(wait_for(
        || k.task(&b).map(|t| t.status == TaskStatus::Failed).unwrap_or(false)
            && worker_exited(&k, &db1),
        Duration::from_secs(5)
    ));

    // A retryable failure must keep its worktree for the retry attempt.
    let first = k.worktrees_of_task(&b).into_iter().next().unwrap();
    assert_eq!(first.status, WorktreeStatus::Active);
    assert!(first.path.is_dir());

    let db2 = k.retry_task(&ctl, &b, IdempotencyKey::new("d-wt-rt-b2")).unwrap();
    assert_ne!(db1, db2);
    assert!(wait_for(
        || k.task(&b).map(|t| t.status == TaskStatus::Settled).unwrap_or(false)
            && k.worktrees_of_task(&b)
                .iter()
                .any(|w| w.status == WorktreeStatus::Reclaimed),
        Duration::from_secs(5)
    ));
    let records = k.worktrees_of_task(&b);
    assert_eq!(records.len(), 1, "a retry must reuse its bound worktree");
    assert_eq!(records[0].id, first.id);
    let d2 = k.get_dispatch(&db2).unwrap();
    assert_eq!(
        k.worker(&d2.worker).unwrap().workdir,
        first.workdir,
        "the retry attempt must run in the same worktree"
    );
    let allocated = k
        .events_since(EventCursor(0))
        .into_iter()
        .filter(|e| matches!(&e.event, KernelEvent::WorktreeAllocated { task: t, .. } if *t == b))
        .count();
    assert_eq!(allocated, 1, "retry must not allocate a second worktree");
    assert!(!first.path.exists());
    assert!(!git(&repo, &["show-ref", "--verify", "--quiet", &format!("refs/heads/{}", first.branch)])
        .status
        .success());

    k.cancel_dispatch(&ctl, &da).unwrap();
    assert!(wait_for(
        || k.get_dispatch(&da).map(|d| d.status.is_terminal()).unwrap_or(false)
            && worker_exited(&k, &da),
        Duration::from_secs(5)
    ));
    drop(k);
    std::fs::remove_dir_all(&data).ok();
    std::fs::remove_dir_all(&repo).ok();
}

#[test]
fn reject_policy_refuses_and_queue_without_a_git_repo_parks_blocked() {
    // Reject policy: no auto allocation at all.
    let data = tmpdir("reject-data");
    let repo = git_repo("reject-repo");
    let f = Arc::new(FakeFactory::new(caps()));
    f.push_script(long_running());
    let k = Kernel::open(&data, vec![f], config(DirPolicy::Reject)).unwrap();
    let ctl = k.control_session();
    let run = k.create_run(&ctl, "goal", IdempotencyKey::new("run-wt-rj")).unwrap();
    let a = k
        .add_task(&ctl, &run, task_spec(&repo), IdempotencyKey::new("t-wt-rj-a"))
        .unwrap();
    let b = k
        .add_task(&ctl, &run, task_spec(&repo), IdempotencyKey::new("t-wt-rj-b"))
        .unwrap();
    let da = k.dispatch(&ctl, &a, IdempotencyKey::new("d-wt-rj-a")).unwrap();
    assert!(wait_for(
        || k.get_dispatch(&da).unwrap().status == DispatchStatus::Running,
        Duration::from_secs(5)
    ));
    match k.dispatch(&ctl, &b, IdempotencyKey::new("d-wt-rj-b")) {
        Err(KernelError::DirConflict { .. }) => {}
        other => panic!("expected DirConflict under Reject, got {other:?}"),
    }
    assert!(k.worktrees().is_empty());
    assert!(!has_event(&k, |e| matches!(e, KernelEvent::WorktreeAllocated { .. })));
    assert_eq!(k.task(&b).unwrap().status, TaskStatus::Ready);
    k.cancel_dispatch(&ctl, &da).unwrap();
    assert!(wait_for(
        || k.get_dispatch(&da).map(|d| d.status.is_terminal()).unwrap_or(false)
            && worker_exited(&k, &da),
        Duration::from_secs(5)
    ));
    drop(k);
    std::fs::remove_dir_all(&data).ok();

    // Queue policy on a non-git directory: allocation is impossible, so the
    // task is parked exactly as before.
    let data2 = tmpdir("nogit-data");
    let work = tmpdir("nogit-work");
    let f2 = Arc::new(FakeFactory::new(caps()));
    f2.push_script(long_running());
    let k = Kernel::open(&data2, vec![f2], config(DirPolicy::Queue)).unwrap();
    let ctl = k.control_session();
    let run = k.create_run(&ctl, "goal", IdempotencyKey::new("run-wt-ng")).unwrap();
    let a = k
        .add_task(&ctl, &run, task_spec(&work), IdempotencyKey::new("t-wt-ng-a"))
        .unwrap();
    let b = k
        .add_task(&ctl, &run, task_spec(&work), IdempotencyKey::new("t-wt-ng-b"))
        .unwrap();
    let da = k.dispatch(&ctl, &a, IdempotencyKey::new("d-wt-ng-a")).unwrap();
    assert!(wait_for(
        || k.get_dispatch(&da).unwrap().status == DispatchStatus::Running,
        Duration::from_secs(5)
    ));
    match k.dispatch(&ctl, &b, IdempotencyKey::new("d-wt-ng-b")) {
        Err(KernelError::Queued { reason }) => assert!(reason.starts_with(eb_kernel::kernel::DIR_REASON_PREFIX)),
        other => panic!("expected Queued (non-git fallback), got {other:?}"),
    }
    let blocked = k.task(&b).unwrap();
    assert_eq!(blocked.status, TaskStatus::Blocked);
    assert!(blocked
        .block_reason
        .as_deref()
        .is_some_and(|r| r.starts_with(eb_kernel::kernel::DIR_REASON_PREFIX)));
    assert!(k.worktrees().is_empty());
    assert!(!has_event(&k, |e| matches!(e, KernelEvent::WorktreeAllocated { .. })));
    assert!(has_event(&k, |e| matches!(
        e,
        KernelEvent::WorktreeAllocationFailed { task: t, run: r, reason }
            if *t == b && *r == run && !reason.is_empty()
    )));
    let auto_refusal = k.events_since(EventCursor(0)).into_iter().find_map(|e| match e.event {
        KernelEvent::EntryAudited { op, target, allowed: false, reason, .. }
            if op == "allocate_worktree" && target == b.to_string() =>
        {
            Some(reason)
        }
        _ => None,
    });
    assert!(
        auto_refusal.is_some_and(|r| r.is_some()),
        "failed auto allocation must be audited with a reason"
    );
    k.cancel_dispatch(&ctl, &da).unwrap();
    assert!(wait_for(
        || k.get_dispatch(&da).map(|d| d.status.is_terminal()).unwrap_or(false)
            && worker_exited(&k, &da)
            && k.task(&b).map(|t| t.status == TaskStatus::Ready).unwrap_or(false),
        Duration::from_secs(5)
    ));
    drop(k);
    std::fs::remove_dir_all(&data2).ok();
    std::fs::remove_dir_all(&work).ok();
    std::fs::remove_dir_all(&repo).ok();
}

#[test]
fn a_worktree_root_inside_the_source_repo_is_refused() {
    let repo = git_repo("inside-repo");
    // Data dir inside the source repo: <repo>/.eb-data/worktrees overlaps the
    // repository, so the worktree plan must be refused rather than nested.
    let data = repo.join(".eb-data");
    std::fs::create_dir_all(&data).unwrap();
    let f = Arc::new(FakeFactory::new(caps()));
    let k = Kernel::open(&data, vec![f], config(DirPolicy::Queue)).unwrap();
    let ctl = k.control_session();
    let run = k.create_run(&ctl, "goal", IdempotencyKey::new("run-wt-in")).unwrap();
    let task = k
        .add_task(&ctl, &run, task_spec(&repo), IdempotencyKey::new("t-wt-in"))
        .unwrap();
    match k.allocate_worktree(&ctl, &task) {
        Err(KernelError::WorktreeUnavailable { reason }) => {
            assert!(reason.contains("overlap"), "{reason}");
        }
        other => panic!("expected WorktreeUnavailable (overlap), got {other:?}"),
    }
    assert!(k.worktrees().is_empty());
    assert!(!has_event(&k, |e| matches!(e, KernelEvent::WorktreeAllocated { .. })));
    drop(k);
    std::fs::remove_dir_all(&repo).ok();
}

#[test]
fn plan_rejects_forged_ids_and_returns_normalized_paths() {
    let repo = git_repo("plan-id-repo");
    let root = tmpdir("plan-id-root");
    let nested = root.join("nested");
    std::fs::create_dir_all(&nested).unwrap();
    let ctx = worktree::inspect_source(&repo).unwrap();

    for forged in [
        "wt_../../escape",
        "wt_sub/dir",
        "wt_a.b",
        "wt_",
        "",
        "not_prefixed",
        "wt_ok\n",
    ] {
        let err = worktree::plan(&ctx, &root, WorktreeId(forged.into())).unwrap_err();
        assert!(
            err.contains("not a valid kernel worktree id"),
            "forged id {forged:?} must be refused: {err}"
        );
    }
    assert!(!root.join("sub").exists());
    assert!(!root.parent().unwrap().join("escape").exists());

    // A still-valid id planned through an un-normalized root returns the
    // canonical path the checks were made against.
    let id = WorktreeId("wt_Normalized-123".into());
    let unnormalized_root = nested.join("..");
    let plan = worktree::plan(&ctx, &unnormalized_root, id.clone()).unwrap();
    assert_eq!(plan.path, canon(&root).join(id.as_str()));
    assert_eq!(plan.workdir, plan.path);
    assert!(plan
        .path
        .components()
        .all(|c| !matches!(c, std::path::Component::CurDir | std::path::Component::ParentDir)));
    assert!(plan.path.starts_with(canon(&root)));
    assert!(!plan.path.exists(), "planning must not create the worktree");

    // A persisted record with a traversal id is refused before any git call.
    let bad = WorktreeRecord {
        id: WorktreeId("wt_../../escape".into()),
        task: TaskId::new(),
        run: RunId::new(),
        repo_root: repo.clone(),
        source_workdir: repo.clone(),
        path: canon(&root).join("escape"),
        workdir: canon(&root).join("escape"),
        branch: "evobuddy/wt_../../escape".into(),
        base_commit: "a".repeat(40),
        status: WorktreeStatus::Active,
        retained_reason: None,
        created_at_ms: 0,
        released_at_ms: None,
    };
    let err = worktree::cleanup(&root, &bad).unwrap_err();
    assert!(err.contains("not a valid kernel worktree id"), "{err}");

    let _ = std::fs::remove_dir_all(&root);
    let _ = std::fs::remove_dir_all(&repo);
}

fn shim_repo(tag: &str) -> (Kernel, SessionHandle, TaskId, WorktreeRecord, PathBuf, PathBuf) {
    let data = tmpdir(&format!("{tag}-data"));
    let repo = git_repo(&format!("{tag}-repo"));
    let f = Arc::new(FakeFactory::new(caps()));
    let k = Kernel::open(&data, vec![f], config(DirPolicy::Reject)).unwrap();
    let ctl = k.control_session();
    let run = k
        .create_run(&ctl, "goal", IdempotencyKey::new(format!("run-{tag}")))
        .unwrap();
    let task = k
        .add_task(&ctl, &run, task_spec(&repo), IdempotencyKey::new(format!("t-{tag}")))
        .unwrap();
    let rec = k.allocate_worktree(&ctl, &task).unwrap();
    (k, ctl, task, rec, data, repo)
}

/// Reviewer P3 probe semantics: the shim answers the worktree's first
/// `rev-list` with "0", then commits inside the worktree before returning.
/// The cleanup re-check must see the commit and retain the worktree and branch.
#[test]
fn a_commit_landing_in_the_revlist_cleanup_window_is_retained() {
    let _guard = SHIM_ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let (k, ctl, _task, rec, data, repo) = shim_repo("toctou-a");
    let shim_dir = tmpdir("toctou-a-shim");
    let marker = shim_dir.join("injected.sha");
    let real = real_git().replace('\'', "'\\''");
    let script = format!(
        "#!/bin/bash\n\
REAL='{real}'\n\
if [ -n \"$EB_TOC_DIR\" ] && [ \"$2\" = \"$EB_TOC_DIR\" ] && [ \"$3\" = \"rev-list\" ]; then\n\
  OUT=$(\"$REAL\" \"$@\") || exit $?\n\
  cd \"$EB_TOC_DIR\" || exit 1\n\
  echo injected > injected.txt\n\
  \"$REAL\" add injected.txt >/dev/null 2>&1\n\
  \"$REAL\" -c user.email=probe@invalid -c user.name=Probe commit -m injected-commit >/dev/null 2>&1\n\
  \"$REAL\" rev-parse HEAD > '{marker}' 2>/dev/null\n\
  printf '%s' \"$OUT\"\n\
  exit 0\n\
fi\n\
exec \"$REAL\" \"$@\"\n",
        marker = marker.display()
    );
    write_shim(&shim_dir, &script);
    let env = ShimEnv::apply(
        &shim_dir,
        &[("EB_TOC_DIR", rec.path.to_string_lossy().into_owned())],
    );
    let outcome = k.reclaim_worktree(&ctl, &rec.id).unwrap();
    drop(env);

    let injected = std::fs::read_to_string(&marker)
        .expect("the shim must have injected a commit during the first rev-list")
        .trim()
        .to_string();
    assert_eq!(
        outcome.status,
        WorktreeStatus::Retained,
        "a commit landing in the check window must retain: {:?}",
        outcome.retained_reason
    );
    assert!(
        outcome
            .retained_reason
            .as_deref()
            .is_some_and(|r| r.contains("unmerged commit")),
        "{:?}",
        outcome.retained_reason
    );
    assert!(rec.path.is_dir(), "retained worktree must stay on disk");
    assert_eq!(
        std::fs::read_to_string(rec.path.join("injected.txt")).unwrap().trim(),
        "injected"
    );
    let branch_ref = format!("refs/heads/{}", rec.branch);
    assert!(
        git(&repo, &["show-ref", "--verify", "--quiet", &branch_ref])
            .status
            .success(),
        "branch with the injected commit must survive"
    );
    assert!(
        git(&repo, &["merge-base", "--is-ancestor", &injected, &branch_ref])
            .status
            .success(),
        "injected commit {injected} must stay reachable from {branch_ref}"
    );
    assert!(has_event(&k, |e| matches!(
        e,
        KernelEvent::WorktreeReleased { worktree, reclaimed: false, .. } if *worktree == rec.id
    )));
    k.shutdown();
    drop(k);
    let _ = std::fs::remove_dir_all(&data);
    let _ = std::fs::remove_dir_all(&repo);
}

/// The shim injects a commit during `worktree remove`, after the rev-list
/// re-check. Deleting by expected-tip CAS must refuse; a plain `branch -D`
/// would destroy the new commit.
#[test]
fn a_commit_landing_during_worktree_removal_is_not_destroyed() {
    let _guard = SHIM_ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let (k, ctl, _task, rec, data, repo) = shim_repo("toctou-b");
    let shim_dir = tmpdir("toctou-b-shim");
    let marker = shim_dir.join("injected.sha");
    let real = real_git().replace('\'', "'\\''");
    let script = format!(
        "#!/bin/bash\n\
REAL='{real}'\n\
if [ -n \"$EB_TOC_REPO\" ] && [ \"$2\" = \"$EB_TOC_REPO\" ] && [ \"$3\" = \"worktree\" ] && [ \"$4\" = \"remove\" ]; then\n\
  cd \"$EB_TOC_DIR\" || exit 1\n\
  echo injected > injected.txt\n\
  \"$REAL\" add injected.txt >/dev/null 2>&1\n\
  \"$REAL\" -c user.email=probe@invalid -c user.name=Probe commit -m injected-during-remove >/dev/null 2>&1\n\
  \"$REAL\" rev-parse HEAD > '{marker}' 2>/dev/null\n\
fi\n\
exec \"$REAL\" \"$@\"\n",
        marker = marker.display()
    );
    write_shim(&shim_dir, &script);
    let env = ShimEnv::apply(
        &shim_dir,
        &[
            ("EB_TOC_DIR", rec.path.to_string_lossy().into_owned()),
            ("EB_TOC_REPO", rec.repo_root.to_string_lossy().into_owned()),
        ],
    );
    let outcome = k.reclaim_worktree(&ctl, &rec.id).unwrap();
    drop(env);

    let injected = std::fs::read_to_string(&marker)
        .expect("the shim must have injected a commit during worktree remove")
        .trim()
        .to_string();
    assert_eq!(
        outcome.status,
        WorktreeStatus::Retained,
        "a branch that moved after verification must be kept: {:?}",
        outcome.retained_reason
    );
    assert!(
        outcome
            .retained_reason
            .as_deref()
            .is_some_and(|r| r.contains("changed after verification")),
        "{:?}",
        outcome.retained_reason
    );
    let branch_ref = format!("refs/heads/{}", rec.branch);
    assert!(
        git(&repo, &["show-ref", "--verify", "--quiet", &branch_ref])
            .status
            .success(),
        "branch with the injected commit must survive"
    );
    assert!(
        git(&repo, &["merge-base", "--is-ancestor", &injected, &branch_ref])
            .status
            .success(),
        "injected commit {injected} must stay reachable from {branch_ref}"
    );
    k.shutdown();
    drop(k);
    let _ = std::fs::remove_dir_all(&data);
    let _ = std::fs::remove_dir_all(&repo);
}

/// Recreate the kernel branch after a clean reclaim deleted it, optionally
/// adding an unmerged commit on top of the base.
fn recreate_kernel_branch(repo: &Path, branch: &str, base: &str, with_commit: bool) -> String {
    let branch_ref = format!("refs/heads/{branch}");
    git_ok(repo, &["update-ref", &branch_ref, base]);
    if !with_commit {
        return base.to_string();
    }
    let tree = git_ok(repo, &["rev-parse", &format!("{base}^{{tree}}")])
        .trim()
        .to_string();
    let commit = git_ok(
        repo,
        &[
            "-c",
            "user.email=probe@invalid",
            "-c",
            "user.name=Probe",
            "commit-tree",
            &tree,
            "-p",
            base,
            "-m",
            "reappeared work",
        ],
    )
    .trim()
    .to_string();
    git_ok(repo, &["update-ref", &branch_ref, &commit, base]);
    commit
}

#[test]
fn reconcile_cleans_a_reclaimed_branch_recreated_by_a_surviving_writer() {
    let (k, ctl, _task, rec, data, repo) = shim_repo("recon-base");
    let reclaimed = k.reclaim_worktree(&ctl, &rec.id).unwrap();
    assert_eq!(reclaimed.status, WorktreeStatus::Reclaimed);
    let branch_ref = format!("refs/heads/{}", rec.branch);
    assert!(!git(&repo, &["show-ref", "--verify", "--quiet", &branch_ref])
        .status
        .success());

    // A surviving process recreates the branch after the cleanup CAS delete.
    recreate_kernel_branch(&repo, &rec.branch, &rec.base_commit, false);
    assert!(git(&repo, &["show-ref", "--verify", "--quiet", &branch_ref])
        .status
        .success());

    drop(ctl);
    k.shutdown();
    drop(k);

    let f2 = Arc::new(FakeFactory::new(caps()));
    let k = Kernel::open(&data, vec![f2], config(DirPolicy::Reject)).unwrap();
    assert!(
        !git(&repo, &["show-ref", "--verify", "--quiet", &branch_ref])
            .status
            .success(),
        "reconcile must remove a base-only branch recreated after reclaim"
    );
    let record = k.worktree(&rec.id).expect("record kept");
    assert_eq!(record.status, WorktreeStatus::Reclaimed);
    assert!(!record.path.exists());
    k.shutdown();
    drop(k);
    let _ = std::fs::remove_dir_all(&data);
    let _ = std::fs::remove_dir_all(&repo);
}

#[test]
fn reconcile_alerts_on_a_reclaimed_branch_recreated_with_unmerged_commits() {
    let (k, ctl, _task, rec, data, repo) = shim_repo("recon-unmerged");
    let reclaimed = k.reclaim_worktree(&ctl, &rec.id).unwrap();
    assert_eq!(reclaimed.status, WorktreeStatus::Reclaimed);
    let injected = recreate_kernel_branch(&repo, &rec.branch, &rec.base_commit, true);
    let branch_ref = format!("refs/heads/{}", rec.branch);

    drop(ctl);
    k.shutdown();
    drop(k);

    let f2 = Arc::new(FakeFactory::new(caps()));
    let k = Kernel::open(&data, vec![f2], config(DirPolicy::Reject)).unwrap();
    assert!(
        git(&repo, &["show-ref", "--verify", "--quiet", &branch_ref])
            .status
            .success(),
        "unmerged work on the recreated branch must be preserved"
    );
    assert_eq!(
        git_ok(&repo, &["rev-parse", &format!("{branch_ref}^{{commit}}")]).trim(),
        injected
    );
    assert!(git(&repo, &["merge-base", "--is-ancestor", &injected, &branch_ref])
        .status
        .success());
    let record = k.worktree(&rec.id).expect("record kept");
    assert_eq!(record.status, WorktreeStatus::Retained);
    assert!(
        record
            .retained_reason
            .as_deref()
            .is_some_and(|r| r.contains("reappeared") && r.contains("unmerged")),
        "{:?}",
        record.retained_reason
    );
    let alerts = k
        .events_since(EventCursor(0))
        .into_iter()
        .filter(|e| {
            matches!(
                &e.event,
                KernelEvent::WorktreeReleased {
                    worktree,
                    task,
                    reclaimed: false,
                    reason: Some(reason),
                } if *worktree == rec.id
                    && *task == rec.task
                    && reason.contains("reappeared")
            )
        })
        .count();
    assert_eq!(alerts, 1, "reconcile must surface one alert event");
    k.shutdown();
    drop(k);
    let _ = std::fs::remove_dir_all(&data);
    let _ = std::fs::remove_dir_all(&repo);
}

/// The shim moves the recreated branch to a new commit between the check and
/// the delete. Expected-tip CAS (`update-ref -d <ref> <tip>`) must refuse and
/// keep the new commit; a plain `branch -D` would destroy it.
#[test]
fn reconcile_branch_cleanup_uses_expected_tip_cas() {
    let _guard = SHIM_ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let (k, ctl, _task, rec, data, repo) = shim_repo("recon-cas");
    let reclaimed = k.reclaim_worktree(&ctl, &rec.id).unwrap();
    assert_eq!(reclaimed.status, WorktreeStatus::Reclaimed);
    recreate_kernel_branch(&repo, &rec.branch, &rec.base_commit, false);
    let branch_ref = format!("refs/heads/{}", rec.branch);
    drop(ctl);
    k.shutdown();
    drop(k);

    let shim_dir = tmpdir("recon-cas-shim");
    let marker = shim_dir.join("injected.sha");
    let real = real_git().replace('\'', "'\\''");
    let script = format!(
        "#!/bin/bash\n\
REAL='{real}'\n\
BRANCH_REF=\"refs/heads/$EB_RECON_BRANCH\"\n\
if [ -n \"$EB_RECON_REPO\" ] && [ \"$2\" = \"$EB_RECON_REPO\" ]; then\n\
  HIT=0\n\
  if [ \"$3\" = \"update-ref\" ] && [ \"$4\" = \"-d\" ] && [ \"$5\" = \"$BRANCH_REF\" ]; then HIT=1; fi\n\
  if [ \"$3\" = \"branch\" ] && [ \"$5\" = \"$EB_RECON_BRANCH\" ]; then\n\
    if [ \"$4\" = \"-D\" ] || [ \"$4\" = \"-d\" ] || [ \"$4\" = \"--delete\" ]; then HIT=1; fi\n\
  fi\n\
  if [ \"$3\" = \"branch\" ] && [ \"$5\" = \"$BRANCH_REF\" ]; then\n\
    if [ \"$4\" = \"-D\" ] || [ \"$4\" = \"-d\" ] || [ \"$4\" = \"--delete\" ]; then HIT=1; fi\n\
  fi\n\
  if [ \"$HIT\" = \"1\" ]; then\n\
    OLD=$(\"$REAL\" -C \"$EB_RECON_REPO\" rev-parse \"$BRANCH_REF\") || exit 1\n\
    TREE=$(\"$REAL\" -C \"$EB_RECON_REPO\" rev-parse \"$OLD^{{tree}}\") || exit 1\n\
    NEW=$(\"$REAL\" -C \"$EB_RECON_REPO\" -c user.email=probe@invalid -c user.name=Probe commit-tree \"$TREE\" -p \"$OLD\" -m injected-during-reconcile) || exit 1\n\
    \"$REAL\" -C \"$EB_RECON_REPO\" update-ref \"$BRANCH_REF\" \"$NEW\" \"$OLD\" || exit 1\n\
    printf '%s' \"$NEW\" > \"$EB_RECON_MARKER\"\n\
  fi\n\
fi\n\
exec \"$REAL\" \"$@\"\n",
        real = real,
    );
    write_shim(&shim_dir, &script);
    let env = ShimEnv::apply(
        &shim_dir,
        &[
            ("EB_RECON_REPO", rec.repo_root.to_string_lossy().into_owned()),
            ("EB_RECON_BRANCH", rec.branch.clone()),
            ("EB_RECON_MARKER", marker.to_string_lossy().into_owned()),
        ],
    );
    let f2 = Arc::new(FakeFactory::new(caps()));
    let k = Kernel::open(&data, vec![f2], config(DirPolicy::Reject)).unwrap();
    drop(env);

    let injected = std::fs::read_to_string(&marker)
        .expect("the shim must have moved the branch during reconcile cleanup")
        .trim()
        .to_string();
    assert!(
        git(&repo, &["show-ref", "--verify", "--quiet", &branch_ref])
            .status
            .success(),
        "a branch moved during reconcile cleanup must survive"
    );
    assert!(
        git(&repo, &["merge-base", "--is-ancestor", &injected, &branch_ref])
            .status
            .success(),
        "injected commit {injected} must stay reachable from {branch_ref}"
    );
    let record = k.worktree(&rec.id).expect("record kept");
    assert_eq!(record.status, WorktreeStatus::Retained);
    assert!(
        record
            .retained_reason
            .as_deref()
            .is_some_and(|r| r.contains("changed after verification")),
        "{:?}",
        record.retained_reason
    );
    assert!(has_event(&k, |e| matches!(
        e,
        KernelEvent::WorktreeReleased { worktree, reclaimed: false, .. } if *worktree == rec.id
    )));
    k.shutdown();
    drop(k);
    let _ = std::fs::remove_dir_all(&data);
    let _ = std::fs::remove_dir_all(&repo);
    let _ = std::fs::remove_dir_all(&shim_dir);
}
