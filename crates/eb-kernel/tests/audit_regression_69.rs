//! Regression tests for issue #69 items 1/2 (§13.15 audit symmetry).
//!
//! Item 1: the accepted `resolve_review` audit line fires only after the
//! verdict has been fully processed and settled (event ordering).
//! Item 2: refused `respond_approval` / `resolve_review` calls leave one
//! `EntryAudited` line each, exactly like accepted ones.

use eb_kernel::*;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

fn tmpdir(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "eb-kernel-a69-{tag}-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    dir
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

fn open(dir: &Path, f: Arc<FakeFactory>) -> Kernel {
    Kernel::open(
        dir,
        vec![f],
        KernelConfig {
            cancel_grace: Duration::from_millis(80),
            ..KernelConfig::default()
        },
    )
    .unwrap()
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

fn unconfirmable() -> Vec<FakeStep> {
    vec![FakeStep::WaitThen { ms: 60_000, on_done: vec![] }]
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

fn audit_lines(k: &Kernel, op: &str) -> Vec<(u64, bool, Option<String>)> {
    k.events_since(EventCursor(0))
        .into_iter()
        .filter_map(|e| match e.event {
            KernelEvent::EntryAudited { op: entry_op, allowed, reason, .. } if entry_op == op => {
                Some((e.seq, allowed, reason))
            }
            _ => None,
        })
        .collect()
}

fn audit_entries(k: &Kernel, op: &str) -> Vec<(String, bool, Option<String>)> {
    k.events_since(EventCursor(0))
        .into_iter()
        .filter_map(|e| match e.event {
            KernelEvent::EntryAudited { op: entry_op, target, allowed, reason, .. }
                if entry_op == op =>
            {
                Some((target, allowed, reason))
            }
            _ => None,
        })
        .collect()
}

#[test]
fn resolve_review_audit_lands_after_the_verdict_is_processed() {
    let data = tmpdir("verdict-data");
    let work = tmpdir("verdict-work");
    let f = Arc::new(FakeFactory::new(caps()));
    f.push_script(unconfirmable());
    let k = open(&data, f);
    let ctl = k.control_session();
    let obs = k.observer_session();
    let run = k.create_run(&ctl, "goal", IdempotencyKey::new("run-69")).unwrap();
    let task = k
        .add_task(&ctl, &run, task_spec(&work), IdempotencyKey::new("t-69"))
        .unwrap();
    let d = k.dispatch(&ctl, &task, IdempotencyKey::new("d-69")).unwrap();
    assert!(wait_for(
        || k.get_dispatch(&d).unwrap().status == DispatchStatus::Running,
        Duration::from_secs(3)
    ));
    k.cancel_dispatch(&ctl, &d).unwrap();
    assert!(wait_for(
        || k.get_dispatch(&d).unwrap().status == DispatchStatus::NeedsReview,
        Duration::from_secs(5)
    ));

    // Refused before the verdict: no dispatch with this id.
    let err = k
        .resolve_review(&obs, &DispatchId::new(), ReviewVerdict::ConfirmedExited)
        .unwrap_err();
    assert!(matches!(err, KernelError::NotFound(_)), "{err}");
    let before_verdict_audits = audit_lines(&k, "resolve_review");
    assert_eq!(before_verdict_audits.len(), 1);
    assert!(!before_verdict_audits[0].1);
    assert!(before_verdict_audits[0].2.is_some());

    // Accepted verdict. The task is Ready afterwards: ConfirmedExited frees
    // the old attempt for a retry under a new DispatchId.
    k.resolve_review(&obs, &d, ReviewVerdict::ConfirmedExited).unwrap();
    assert_eq!(k.task(&task).unwrap().status, TaskStatus::Ready);

    // Refused after the verdict: it is no longer under review.
    let err = k
        .resolve_review(&obs, &d, ReviewVerdict::ConfirmedExited)
        .unwrap_err();
    assert!(matches!(err, KernelError::NotUnderReview { .. }), "{err}");

    let events = k.events_since(EventCursor(0));
    let seq_of = |pred: &dyn Fn(&KernelEvent) -> bool| -> u64 {
        events
            .iter()
            .find(|e| pred(&e.event))
            .unwrap_or_else(|| panic!("expected event missing from log"))
            .seq
    };
    let review_seq = seq_of(&|e| matches!(e, KernelEvent::ReviewResolved { dispatch, .. } if *dispatch == d));
    let settled_seq = seq_of(&|e| matches!(e, KernelEvent::DispatchSettled { dispatch, .. } if *dispatch == d));
    let worker_seq = seq_of(&|e| matches!(e, KernelEvent::WorkerTransition { to: WorkerStatus::Exited, .. }));
    let task_seq = seq_of(&|e| matches!(e, KernelEvent::TaskTransition { task: t, to: TaskStatus::Ready, .. } if *t == task));

    let audits = audit_lines(&k, "resolve_review");
    assert_eq!(audits.len(), 3, "one audit line per call: {audits:?}");
    let accepted = audits
        .iter()
        .find(|(_, allowed, _)| *allowed)
        .expect("the accepted verdict must be audited");
    assert!(accepted.2.is_none(), "an accepted line has no refusal reason");
    assert!(
        accepted.0 > review_seq,
        "audit seq {} must follow ReviewResolved seq {review_seq}",
        accepted.0
    );
    assert!(
        accepted.0 > settled_seq,
        "audit seq {} must follow the settled DispatchSettled seq {settled_seq}",
        accepted.0
    );
    assert!(
        accepted.0 > worker_seq && accepted.0 > task_seq,
        "audit seq {} must follow verdict transition events (worker {worker_seq}, task {task_seq})",
        accepted.0
    );

    let refused: Vec<&(u64, bool, Option<String>)> =
        audits.iter().filter(|(_, allowed, _)| !*allowed).collect();
    assert_eq!(refused.len(), 2, "{audits:?}");
    assert!(refused[0].0 < review_seq, "pre-verdict refusal audited before verdict");
    assert!(refused[1].0 > accepted.0, "post-verdict refusal audited after acceptance");
    assert!(refused.iter().all(|(_, _, reason)| reason.is_some()), "{audits:?}");

    drop(ctl);
    drop(obs);
    k.shutdown();
    std::fs::remove_dir_all(&data).ok();
    std::fs::remove_dir_all(&work).ok();
}

#[test]
fn refused_respond_approval_leaves_one_entry_audited_line_per_call() {
    let data = tmpdir("approval-data");
    let work = tmpdir("approval-work");
    let f = Arc::new(FakeFactory::new(caps()));
    f.push_script(vec![
        FakeStep::Ask(ApprovalScope {
            tool_class: "fs.write".into(),
            path_prefix: None,
            description: "write file".into(),
        }),
        // Hold the attempt open while the approval assertions run; the
        // worker exit below would otherwise invalidate the grant concurrently.
        FakeStep::AskQuestion("hold the attempt open".into()),
        FakeStep::Emit(vec![
            WorkerEvent::Result {
                outcome: DispatchOutcome::Succeeded { output: "wrote".into() },
            },
            WorkerEvent::Exited { code: Some(0) },
        ]),
    ]);
    let k = open(&data, f);
    let ctl = k.control_session();
    let obs = k.observer_session();
    let run = k.create_run(&ctl, "goal", IdempotencyKey::new("run-a69")).unwrap();
    let task = k
        .add_task(&ctl, &run, task_spec(&work), IdempotencyKey::new("t-a69"))
        .unwrap();
    k.dispatch(&ctl, &task, IdempotencyKey::new("d-a69")).unwrap();
    assert!(wait_for(
        || !k.list_pending_approvals(&obs).is_empty(),
        Duration::from_secs(3)
    ));
    let appr = k.list_pending_approvals(&obs)[0].clone();

    // Refusal 1: unknown id.
    let err = k.respond_approval(&obs, &ApprovalId::new(), 0, true).unwrap_err();
    assert!(matches!(err, KernelError::Approval(ApprovalError::NotFound(_))), "{err}");
    let lines = audit_lines(&k, "respond_approval");
    assert_eq!(lines.len(), 1);
    assert!(!lines[0].1);
    assert!(lines[0].2.as_deref().is_some_and(|r| r.contains("not found")), "{lines:?}");
    assert_eq!(
        k.approval(&appr.id).unwrap().status,
        ApprovalStatus::Pending,
        "a refused answer must not mutate the approval"
    );

    // Refusal 2: stale grant version — the approval stays pending.
    let err = k
        .respond_approval(&obs, &appr.id, appr.grant_version + 1, true)
        .unwrap_err();
    assert!(matches!(err, KernelError::Approval(ApprovalError::StaleApproval { .. })), "{err}");
    let lines = audit_lines(&k, "respond_approval");
    assert_eq!(lines.len(), 2);
    assert!(!lines[1].1);
    assert!(
        lines[1].2.as_deref().is_some_and(|r| r.contains("version mismatch")),
        "{lines:?}"
    );
    assert_eq!(k.approval(&appr.id).unwrap().status, ApprovalStatus::Pending);

    // Accepted answer.
    k.respond_approval(&obs, &appr.id, appr.grant_version, true).unwrap();
    assert_eq!(k.approval(&appr.id).unwrap().status, ApprovalStatus::Granted);
    let lines = audit_lines(&k, "respond_approval");
    assert_eq!(lines.len(), 3);
    assert!(lines[2].1, "accepted call audited as allowed");
    assert!(lines[2].2.is_none());

    // Refusal 3: answered exactly once.
    let err = k.respond_approval(&obs, &appr.id, appr.grant_version, true).unwrap_err();
    assert!(matches!(err, KernelError::Approval(ApprovalError::NotPending(_))), "{err}");
    let lines = audit_lines(&k, "respond_approval");
    assert_eq!(lines.len(), 4, "one audit line per call: {lines:?}");
    assert!(!lines[3].1);
    assert!(lines[3].2.is_some());
    // The worker is held open on a question, so the grant stays live; a
    // refusal must never put the approval back into Pending or revoke it.
    assert_eq!(k.approval(&appr.id).unwrap().status, ApprovalStatus::Granted);

    assert!(wait_for(|| !k.open_questions().is_empty(), Duration::from_secs(3)));
    let q = k.open_questions()[0].clone();
    k.answer_question(&ctl, &q.id, q.version, "go").unwrap();

    assert!(wait_for(
        || k.task(&task).map(|t| t.status == TaskStatus::Settled).unwrap_or(false),
        Duration::from_secs(5)
    ));
    drop(ctl);
    drop(obs);
    k.shutdown();
    std::fs::remove_dir_all(&data).ok();
    std::fs::remove_dir_all(&work).ok();
}

/// §13.15: the four entries that only audited their success path now leave
/// one metadata-only `EntryAudited` line for their own errors too.
#[test]
fn run_task_and_resume_entries_audit_their_own_errors() {
    let data = tmpdir("entries-data");
    let work = tmpdir("entries-work");
    let k = open(&data, Arc::new(FakeFactory::new(caps())));
    let ctl = k.control_session();

    let run = k.create_run(&ctl, "goal", IdempotencyKey::new("run-ok")).unwrap();
    assert_eq!(
        k.create_run(&ctl, "goal", IdempotencyKey::new("run-ok")).unwrap(),
        run
    );
    let rows = audit_entries(&k, "create_run");
    assert_eq!(rows.len(), 2, "{rows:?}");
    assert!(
        rows.iter().all(|(target, allowed, reason)| {
            target == run.as_str() && *allowed && reason.is_none()
        }),
        "{rows:?}"
    );

    let task = k
        .add_task(&ctl, &run, task_spec(&work), IdempotencyKey::new("task-ok"))
        .unwrap();
    let err = k
        .create_run(&ctl, "goal", IdempotencyKey::new("task-ok"))
        .unwrap_err();
    assert!(matches!(err, KernelError::IdempotencyConflict { .. }), "{err}");
    let rows = audit_entries(&k, "create_run");
    assert_eq!(rows.len(), 3, "{rows:?}");
    assert!(!rows[2].1, "{rows:?}");
    assert!(
        rows[2].2.as_deref().is_some_and(|reason| reason.contains("conflict")),
        "{rows:?}"
    );

    assert_eq!(
        k.add_task(&ctl, &run, task_spec(&work), IdempotencyKey::new("task-ok"))
            .unwrap(),
        task
    );
    let err = k
        .add_task(&ctl, &run, task_spec(&work), IdempotencyKey::new("run-ok"))
        .unwrap_err();
    assert!(matches!(err, KernelError::IdempotencyConflict { .. }), "{err}");
    let rows = audit_entries(&k, "add_task");
    assert_eq!(rows.len(), 3, "{rows:?}");
    assert!(
        rows[0].1 && rows[1].1 && rows[0].0 == task.as_str() && rows[1].0 == task.as_str(),
        "{rows:?}"
    );
    assert!(!rows[2].1 && rows[2].0 == run.as_str(), "{rows:?}");
    assert!(
        rows[2].2.as_deref().is_some_and(|reason| reason.contains("conflict")),
        "{rows:?}"
    );

    let done = k.create_run(&ctl, "done", IdempotencyKey::new("run-done")).unwrap();
    k.cancel_run(&ctl, &done).unwrap();
    let err = k
        .add_task(&ctl, &done, task_spec(&work), IdempotencyKey::new("task-done"))
        .unwrap_err();
    assert!(matches!(err, KernelError::Forbidden(_)), "{err}");
    let rows = audit_entries(&k, "add_task");
    assert_eq!(rows.len(), 4, "{rows:?}");
    assert!(!rows[3].1 && rows[3].0 == done.as_str(), "{rows:?}");
    assert!(
        rows[3].2.as_deref().is_some_and(|reason| reason.contains("Cancelled")),
        "{rows:?}"
    );

    k.resume_control(&ctl, &run).unwrap();
    let missing = RunId::new();
    let err = k.resume_control(&ctl, &missing).unwrap_err();
    assert!(matches!(err, KernelError::NotFound(_)), "{err}");
    let err = k.resume_control(&ctl, &done).unwrap_err();
    assert!(matches!(err, KernelError::Forbidden(_)), "{err}");
    let rows = audit_entries(&k, "resume_control");
    assert_eq!(rows.len(), 3, "{rows:?}");
    assert!(rows[0].1 && rows[0].0 == run.as_str(), "{rows:?}");
    assert!(!rows[1].1 && rows[1].0 == missing.as_str(), "{rows:?}");
    assert!(
        rows[1].2.as_deref().is_some_and(|reason| reason.contains("not found")),
        "{rows:?}"
    );
    assert!(!rows[2].1 && rows[2].0 == done.as_str(), "{rows:?}");
    assert!(
        rows[2].2.as_deref().is_some_and(|reason| reason.contains("terminal")),
        "{rows:?}"
    );

    k.shutdown();
    let err = k
        .create_run(&ctl, "late", IdempotencyKey::new("run-late"))
        .unwrap_err();
    assert!(matches!(err, KernelError::ShuttingDown(_)), "{err}");
    let err = k
        .add_task(&ctl, &run, task_spec(&work), IdempotencyKey::new("task-late"))
        .unwrap_err();
    assert!(matches!(err, KernelError::ShuttingDown(_)), "{err}");
    let rows = audit_entries(&k, "create_run");
    assert!(!rows.last().unwrap().1, "{rows:?}");
    assert!(
        rows.last().unwrap().2.as_deref().is_some_and(|reason| reason.contains("shutting down")),
        "{rows:?}"
    );
    let rows = audit_entries(&k, "add_task");
    assert!(!rows.last().unwrap().1, "{rows:?}");
    assert!(
        rows.last().unwrap().2.as_deref().is_some_and(|reason| reason.contains("shutting down")),
        "{rows:?}"
    );

    drop(ctl);
    drop(k);
    std::fs::remove_dir_all(&data).ok();
    std::fs::remove_dir_all(&work).ok();
}

#[test]
fn revoke_approval_audits_not_found_and_accepted_replays() {
    let data = tmpdir("revoke-data");
    let work = tmpdir("revoke-work");
    let f = Arc::new(FakeFactory::new(caps()));
    f.push_script(vec![
        FakeStep::Ask(ApprovalScope {
            tool_class: "fs.write".into(),
            path_prefix: None,
            description: "write file".into(),
        }),
        FakeStep::AskQuestion("hold the attempt open".into()),
        FakeStep::Emit(vec![
            WorkerEvent::Result {
                outcome: DispatchOutcome::Succeeded { output: "wrote".into() },
            },
            WorkerEvent::Exited { code: Some(0) },
        ]),
    ]);
    let k = open(&data, f);
    let ctl = k.control_session();
    let obs = k.observer_session();
    let run = k.create_run(&ctl, "goal", IdempotencyKey::new("run-rev")).unwrap();
    let task = k
        .add_task(&ctl, &run, task_spec(&work), IdempotencyKey::new("task-rev"))
        .unwrap();
    k.dispatch(&ctl, &task, IdempotencyKey::new("d-rev")).unwrap();
    assert!(wait_for(
        || !k.list_pending_approvals(&obs).is_empty(),
        Duration::from_secs(3)
    ));
    let appr = k.list_pending_approvals(&obs)[0].clone();

    let missing = ApprovalId::new();
    let err = k.revoke_approval(&ctl, &missing, "missing").unwrap_err();
    assert!(matches!(err, KernelError::Approval(ApprovalError::NotFound(_))), "{err}");
    let rows = audit_entries(&k, "revoke_approval");
    assert_eq!(rows.len(), 1, "{rows:?}");
    assert!(!rows[0].1 && rows[0].0 == missing.as_str(), "{rows:?}");
    assert!(
        rows[0].2.as_deref().is_some_and(|reason| reason.contains("not found")),
        "{rows:?}"
    );

    k.revoke_approval(&ctl, &appr.id, "revoke").unwrap();
    k.revoke_approval(&ctl, &appr.id, "revoke again").unwrap();
    assert_eq!(k.approval(&appr.id).unwrap().status, ApprovalStatus::Invalidated);
    let rows = audit_entries(&k, "revoke_approval");
    assert_eq!(rows.len(), 3, "{rows:?}");
    assert!(rows[1].1 && rows[1].0 == appr.id.as_str(), "{rows:?}");
    assert!(rows[2].1 && rows[2].0 == appr.id.as_str(), "{rows:?}");
    assert!(rows[1].2.is_none() && rows[2].2.is_none(), "{rows:?}");

    assert!(wait_for(|| !k.open_questions().is_empty(), Duration::from_secs(3)));
    let q = k.open_questions()[0].clone();
    k.answer_question(&ctl, &q.id, q.version, "go").unwrap();
    assert!(wait_for(
        || k.task(&task).map(|t| t.status == TaskStatus::Settled).unwrap_or(false),
        Duration::from_secs(5)
    ));
    drop(ctl);
    drop(obs);
    k.shutdown();
    std::fs::remove_dir_all(&data).ok();
    std::fs::remove_dir_all(&work).ok();
}

/// §13.15: `require_run_owner` audits its NotFound refusal like its Forbidden
/// one, while owner/observer acceptance adds no `run_owner` refusal line.
#[test]
fn require_run_owner_audits_not_found_and_accepts_owner_or_observer() {
    let data = tmpdir("owner-data");
    let k = open(&data, Arc::new(FakeFactory::new(caps())));
    let ctl = k.control_session();
    let obs = k.observer_session();

    let owned = k.create_run(&ctl, "owned", IdempotencyKey::new("owned-run")).unwrap();
    k.cancel_run(&ctl, &owned).unwrap();
    assert!(audit_entries(&k, "run_owner").is_empty());
    let cancels = audit_entries(&k, "cancel_run");
    assert_eq!(cancels.len(), 1, "{cancels:?}");
    assert!(cancels[0].1 && cancels[0].0 == owned.as_str(), "{cancels:?}");

    let observed = k
        .create_run(&ctl, "observed", IdempotencyKey::new("observed-run"))
        .unwrap();
    k.cancel_run(&obs, &observed).unwrap();
    let cancels = audit_entries(&k, "cancel_run");
    assert_eq!(cancels.len(), 2, "{cancels:?}");
    assert!(cancels[1].1 && cancels[1].0 == observed.as_str(), "{cancels:?}");
    assert!(audit_entries(&k, "run_owner").is_empty());

    let missing = RunId::new();
    let err = k.cancel_run(&ctl, &missing).unwrap_err();
    assert!(matches!(err, KernelError::NotFound(_)), "{err}");
    let rows = audit_entries(&k, "run_owner");
    assert_eq!(rows.len(), 1, "{rows:?}");
    assert!(!rows[0].1 && rows[0].0 == missing.as_str(), "{rows:?}");
    assert!(
        rows[0].2.as_deref().is_some_and(|reason| reason.contains("not found")),
        "{rows:?}"
    );
    let cancels = audit_entries(&k, "cancel_run");
    assert_eq!(cancels.len(), 3, "{cancels:?}");
    assert!(!cancels[2].1 && cancels[2].0 == missing.as_str(), "{cancels:?}");

    let other = k.control_session();
    let foreign = k
        .create_run(&other, "foreign", IdempotencyKey::new("foreign-run"))
        .unwrap();
    let err = k.cancel_run(&ctl, &foreign).unwrap_err();
    assert!(matches!(err, KernelError::Forbidden(_)), "{err}");
    let rows = audit_entries(&k, "run_owner");
    assert_eq!(rows.len(), 2, "{rows:?}");
    assert!(!rows[1].1 && rows[1].0 == foreign.as_str(), "{rows:?}");

    drop(ctl);
    drop(obs);
    drop(other);
    drop(k);
    std::fs::remove_dir_all(&data).ok();
}
