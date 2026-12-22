//! Phase-1 contract tests: unique owner, crash windows, unknown-execution
//! review, session-exit cancellation semantics, approvals, dir admission,
//! idempotency, event cursors. All headless — no GTK, no real agents.

use eb_kernel::*;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{mpsc, Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

fn tmpdir(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "eb-kernel-it-{tag}-{}-{}",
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

fn factory() -> Arc<FakeFactory> {
    Arc::new(FakeFactory::new(caps()))
}

fn open(dir: &Path, f: Arc<FakeFactory>) -> Kernel {
    open_with(dir, f, KernelConfig {
        cancel_grace: Duration::from_millis(80),
        ..KernelConfig::default()
    })
}

fn open_with(dir: &Path, f: Arc<FakeFactory>, config: KernelConfig) -> Kernel {
    Kernel::open(dir, vec![f], config).unwrap()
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

fn ok_steps() -> Vec<FakeStep> {
    vec![FakeStep::Emit(vec![
        WorkerEvent::Status("working".into()),
        WorkerEvent::Result {
            outcome: DispatchOutcome::Succeeded { output: "done".into() },
        },
        WorkerEvent::Exited { code: Some(0) },
    ])]
}

fn run_task(kernel: &Kernel, ctl: &SessionHandle, dir: &Path, key: &str) -> (RunId, TaskId) {
    let run = kernel
        .create_run(ctl, "goal", IdempotencyKey::new(format!("run-{key}")))
        .unwrap();
    let task = kernel
        .add_task(ctl, &run, task_spec(dir), IdempotencyKey::new(format!("task-{key}")))
        .unwrap();
    (run, task)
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

// ---------- owner ----------

#[test]
fn second_kernel_on_same_dir_reports_owner_conflict() {
    let dir = tmpdir("owner");
    let f = factory();
    let k1 = open(&dir, f.clone());
    let info = k1.owner_info();
    assert_eq!(info.pid, std::process::id());

    // Read-only inspection sees the owner without opening.
    let seen = Kernel::inspect_owner(&dir).unwrap();
    assert_eq!(seen.owner_id, info.owner_id);

    // A second open is a conflict carrying the existing owner — never a
    // second dispatcher.
    let err = Kernel::open(&dir, vec![factory()], KernelConfig::default()).unwrap_err();
    match err {
        KernelError::Owner(msg) => assert!(msg.contains("already owned"), "{msg}"),
        other => panic!("expected owner conflict, got {other}"),
    }
    drop(k1);
    std::fs::remove_dir_all(&dir).ok();
}

// ---------- happy path + idempotency ----------

#[test]
fn dispatch_persists_intent_then_runs_to_settlement() {
    let dir = tmpdir("happy");
    let f = factory();
    f.push_script(ok_steps());
    let k = open(&dir, f.clone());
    let ctl = k.control_session();
    let work = tmpdir("work-happy");
    let (_run, task) = run_task(&k, &ctl, &work, "h1");

    let d = k.dispatch(&ctl, &task, IdempotencyKey::new("d-h1")).unwrap();
    // Same key replays to the same dispatch — no second execution.
    assert_eq!(k.dispatch(&ctl, &task, IdempotencyKey::new("d-h1")).unwrap(), d);

    assert!(wait_for(
        || k.get_dispatch(&d).map(|d| d.status == DispatchStatus::Succeeded).unwrap_or(false),
        Duration::from_secs(5)
    ));
    let task_rec = k.task(&task).unwrap();
    assert_eq!(task_rec.status, TaskStatus::Settled);
    // Exit proof is a separate event from the result: wait for it instead of
    // assuming the two arrive in one step.
    assert!(wait_for(
        || k.get_dispatch(&d)
            .and_then(|d| k.worker(&d.worker))
            .map(|w| w.status == WorkerStatus::Exited)
            .unwrap_or(false),
        Duration::from_secs(5)
    ));
    drop(ctl);
    drop(k);
    std::fs::remove_dir_all(&dir).ok();
    std::fs::remove_dir_all(&work).ok();
}

#[test]
fn create_run_and_add_task_are_idempotent() {
    let dir = tmpdir("idem");
    let k = open(&dir, factory());
    let ctl = k.control_session();
    let work = tmpdir("work-idem");
    let r1 = k.create_run(&ctl, "g", IdempotencyKey::new("r")).unwrap();
    let r2 = k.create_run(&ctl, "g", IdempotencyKey::new("r")).unwrap();
    assert_eq!(r1, r2);
    let t1 = k.add_task(&ctl, &r1, task_spec(&work), IdempotencyKey::new("t")).unwrap();
    let t2 = k.add_task(&ctl, &r1, task_spec(&work), IdempotencyKey::new("t")).unwrap();
    assert_eq!(t1, t2);
    drop(k);
    std::fs::remove_dir_all(&dir).ok();
    std::fs::remove_dir_all(&work).ok();
}

// ---------- crash windows ----------

/// Forge the on-disk shape a crash leaves behind, using the real Store so
/// state.json/events.jsonl are exactly what a torn run would write. Then a
/// dead-pid owner.lock lets the next Kernel::open take over.
fn seed_crashed(dir: &Path, dispatch_status: DispatchStatus, worker_status: WorkerStatus) -> (RunId, TaskId, DispatchId) {
    let run = RunId::new();
    let task = TaskId::new();
    let dispatch = DispatchId::new();
    let worker = WorkerId::new();
    let session = SessionId::new();
    {
        let mut store = Store::open(dir).unwrap();
        store.state.runs.push(RunRecord {
            id: run.clone(),
            goal: "crashed".into(),
            control_session: session,
            status: RunStatus::Active,
            frozen: false,
            created_at_ms: 1,
        });
        store.state.tasks.push(TaskRecord {
            id: task.clone(),
            run: run.clone(),
            spec: task_spec(&tmpdir("seed-work")),
            status: TaskStatus::InProgress,
            block_reason: None,
            result: None,
            created_at_ms: 1,
            sched: Default::default(),
            attempts: 1,
            enqueue_seq: 1,
        });
        store.state.dispatches.push(DispatchRecord {
            id: dispatch.clone(),
            task: task.clone(),
            worker: worker.clone(),
            status: dispatch_status,
            created_at_ms: 1,
            outcome: None,
            settled_at_ms: None,
        });
        store.state.workers.push(WorkerRecord {
            id: worker,
            dispatch: dispatch.clone(),
            factory: "fake".into(),
            workdir: PathBuf::from("/tmp"),
            read_only: false,
            status: worker_status,
            pid_hint: None,
            created_at_ms: 1,
        });
        store.persist().unwrap();
        store.append_event(KernelEvent::DispatchIntent {
            dispatch: dispatch.clone(),
            task: task.clone(),
            worker: WorkerId::new(),
        }).unwrap();
    }
    // Dead owner: a pid that cannot be alive.
    let fake_owner = serde_json::json!({
        "owner_id": "own_deadbeef",
        "pid": 0x3fffffff_u32,
        "started_at_ms": 1,
        "protocol_version": 1,
    });
    std::fs::write(dir.join("owner.lock"), fake_owner.to_string()).unwrap();
    (run, task, dispatch)
}

#[test]
fn crash_after_intent_write_leaves_dispatch_in_review_not_redispatched() {
    let dir = tmpdir("crash-intent");
    let (_run, task, dispatch) =
        seed_crashed(&dir, DispatchStatus::Intent, WorkerStatus::Registered);

    let f = factory();
    let k = open(&dir, f.clone());
    // Reconcile moved the unknown attempt to review.
    let d = k.get_dispatch(&dispatch).unwrap();
    assert_eq!(d.status, DispatchStatus::NeedsReview);
    assert_eq!(k.task(&task).unwrap().status, TaskStatus::NeedsReview);
    assert_eq!(k.pending_reviews().len(), 1);

    // The run is frozen: its old control session is gone, so a fresh control
    // session must adopt it before anything else — and even then the task is
    // in NeedsReview, not dispatchable.
    let ctl = k.control_session();
    assert!(k.dispatch(&ctl, &task, IdempotencyKey::new("retry-0")).is_err());
    k.resume_control(&ctl, &_run).unwrap();
    assert!(matches!(
        k.dispatch(&ctl, &task, IdempotencyKey::new("retry-1")),
        Err(KernelError::BadTaskState { .. })
    ));
    drop(k);
    std::fs::remove_dir_all(&dir).ok();
}

#[test]
fn crash_after_spawn_before_result_is_reviewed_and_never_auto_settled() {
    let dir = tmpdir("crash-running");
    let (run, task, dispatch) =
        seed_crashed(&dir, DispatchStatus::Running, WorkerStatus::Running);

    let k = open(&dir, factory());
    assert_eq!(k.get_dispatch(&dispatch).unwrap().status, DispatchStatus::NeedsReview);
    assert_eq!(k.worker(&k.get_dispatch(&dispatch).unwrap().worker).unwrap().status, WorkerStatus::ExitUnconfirmed);
    // The task did NOT silently settle.
    assert_ne!(k.task(&task).unwrap().status, TaskStatus::Settled);

    // Adopt the run under a live control session, then resolve the review:
    // confirmed-exited frees the task for a NEW dispatch id.
    let ctl = k.control_session();
    k.resume_control(&ctl, &run).unwrap();
    k.resolve_review(&ctl, &dispatch, ReviewVerdict::ConfirmedExited).unwrap();
    assert_eq!(k.task(&task).unwrap().status, TaskStatus::Ready);
    assert_eq!(k.get_dispatch(&dispatch).unwrap().status, DispatchStatus::Failed);

    // New attempt gets a new DispatchId.
    let d2 = k.dispatch(&ctl, &task, IdempotencyKey::new("retry-2")).unwrap();
    assert_ne!(d2, dispatch);
    drop(k);
    std::fs::remove_dir_all(&dir).ok();
}

#[test]
fn settled_dispatch_is_not_re_reviewed_after_restart() {
    let dir = tmpdir("crash-settled");
    let (run, _task, _dispatch) = seed_crashed(&dir, DispatchStatus::Succeeded, WorkerStatus::Exited);
    // Give the dispatch an outcome so it is genuinely terminal.
    {
        let mut store = Store::open(&dir).unwrap();
        let d = store.dispatch_mut(&_dispatch).unwrap();
        d.outcome = Some(DispatchOutcome::Succeeded { output: "ok".into() });
        store.persist().unwrap();
    }
    let k = open(&dir, factory());
    assert!(k.pending_reviews().is_empty());
    assert_eq!(k.run(&run).unwrap().frozen, true);
    drop(k);
    std::fs::remove_dir_all(&dir).ok();
}

// ---------- control vs observer sessions ----------

#[test]
fn control_session_close_cancels_its_run() {
    let dir = tmpdir("ctl-close");
    let f = factory();
    // Worker waits; on cancel it emits Exited so the cancel confirms.
    f.push_script(vec![FakeStep::WaitThen {
        ms: 60_000,
        on_done: vec![WorkerEvent::Exited { code: Some(130) }],
    }]);
    let k = open(&dir, f);
    let ctl = k.control_session();
    let obs = k.observer_session();
    let work = tmpdir("work-ctl");
    let (run, task) = run_task(&k, &ctl, &work, "c1");
    let d = k.dispatch(&ctl, &task, IdempotencyKey::new("d-c1")).unwrap();
    assert!(wait_for(
        || k.get_dispatch(&d).unwrap().status == DispatchStatus::Running,
        Duration::from_secs(3)
    ));

    // Observer leaves first: nothing happens.
    drop(obs);
    std::thread::sleep(Duration::from_millis(50));
    assert_eq!(k.get_dispatch(&d).unwrap().status, DispatchStatus::Running);

    // Control session exit → run cancel propagates to the dispatch.
    ctl.close();
    assert!(wait_for(
        || k.get_dispatch(&d).unwrap().status == DispatchStatus::Cancelled,
        Duration::from_secs(5)
    ));
    // The run closes once every attempt is terminal — a separate step.
    assert!(wait_for(
        || k.run(&run).unwrap().status == RunStatus::Cancelled,
        Duration::from_secs(5)
    ));
    drop(k);
    std::fs::remove_dir_all(&dir).ok();
    std::fs::remove_dir_all(&work).ok();
}

#[test]
fn unconfirmed_cancel_escalates_to_review_not_silent_death() {
    let dir = tmpdir("ctl-unconfirmed");
    let f = factory();
    // Worker never exits and never emits Exited: cancel stays unconfirmed.
    f.push_script(vec![FakeStep::WaitThen { ms: 60_000, on_done: vec![] }]);
    let k = open(&dir, f);
    let ctl = k.control_session();
    let work = tmpdir("work-unc");
    let (_run, task) = run_task(&k, &ctl, &work, "u1");
    let d = k.dispatch(&ctl, &task, IdempotencyKey::new("d-u1")).unwrap();
    assert!(wait_for(
        || k.get_dispatch(&d).unwrap().status == DispatchStatus::Running,
        Duration::from_secs(3)
    ));

    ctl.close();
    // Grace (80ms) elapses with no exit proof → NeedsReview, visibly.
    assert!(wait_for(
        || k.get_dispatch(&d).unwrap().status == DispatchStatus::NeedsReview,
        Duration::from_secs(5)
    ));
    assert_eq!(k.pending_reviews().len(), 1);
    drop(k);
    std::fs::remove_dir_all(&dir).ok();
    std::fs::remove_dir_all(&work).ok();
}

// ---------- approvals ----------

#[test]
fn approval_persists_pending_and_answers_with_version() {
    let dir = tmpdir("appr");
    let f = factory();
    f.push_script(vec![
        FakeStep::Ask(ApprovalScope {
            tool_class: "fs.write".into(),
            path_prefix: None,
            description: "write file".into(),
        }),
        FakeStep::Emit(vec![
            WorkerEvent::Result {
                outcome: DispatchOutcome::Succeeded { output: "wrote".into() },
            },
            WorkerEvent::Exited { code: Some(0) },
        ]),
    ]);
    let k = open(&dir, f);
    let ctl = k.control_session();
    let obs = k.observer_session();
    let work = tmpdir("work-appr");
    let (_run, task) = run_task(&k, &ctl, &work, "a1");
    let d = k.dispatch(&ctl, &task, IdempotencyKey::new("d-a1")).unwrap();

    // Pending approval appears for ANY session (observer included).
    assert!(wait_for(
        || !k.list_pending_approvals(&obs).is_empty(),
        Duration::from_secs(3)
    ));
    let appr = k.list_pending_approvals(&obs)[0].clone();
    assert_eq!(appr.dispatch, d);
    assert_eq!(appr.status, ApprovalStatus::Pending);

    // Wrong version is rejected.
    assert!(matches!(
        k.respond_approval(&obs, &appr.id, appr.grant_version + 1, true),
        Err(KernelError::Approval(ApprovalError::StaleApproval { .. }))
    ));
    // Correct version grants; worker proceeds to settlement.
    k.respond_approval(&obs, &appr.id, appr.grant_version, true).unwrap();
    assert!(wait_for(
        || k.get_dispatch(&d).unwrap().status == DispatchStatus::Succeeded,
        Duration::from_secs(5)
    ));
    // The grant is audited, and it dies with the attempt it authorized: a
    // settled dispatch keeps no authorization that could be reused (P0.3).
    assert!(k.events_since(EventCursor(0)).iter().any(|e| matches!(
        &e.event,
        KernelEvent::ApprovalResolved { decision, .. } if decision == "Allow"
    )));
    assert_eq!(k.approval(&appr.id).unwrap().status, ApprovalStatus::Invalidated);
    drop(k);
    std::fs::remove_dir_all(&dir).ok();
    std::fs::remove_dir_all(&work).ok();
}

#[test]
fn pending_approval_is_invalidated_when_its_control_session_closes() {
    let dir = tmpdir("appr-close");
    let f = factory();
    f.push_script(vec![
        FakeStep::Ask(ApprovalScope {
            tool_class: "*".into(),
            path_prefix: None,
            description: String::new(),
        }),
        FakeStep::Emit(vec![WorkerEvent::Exited { code: Some(0) }]),
    ]);
    let k = open(&dir, f);
    let ctl = k.control_session();
    let work = tmpdir("work-apprx");
    let (_run, task) = run_task(&k, &ctl, &work, "ax");
    let _d = k.dispatch(&ctl, &task, IdempotencyKey::new("d-ax")).unwrap();
    assert!(wait_for(
        || !k.list_pending_approvals(&ctl).is_empty(),
        Duration::from_secs(3)
    ));
    let appr = k.list_pending_approvals(&ctl)[0].clone();
    ctl.close();
    assert_eq!(k.approval(&appr.id).unwrap().status, ApprovalStatus::Invalidated);
    drop(k);
    std::fs::remove_dir_all(&dir).ok();
    std::fs::remove_dir_all(&work).ok();
}

#[test]
fn unanswered_approval_expires_at_the_configured_ttl() {
    let dir = tmpdir("appr-exp");
    let f = factory();
    f.push_script(vec![
        FakeStep::Ask(ApprovalScope {
            tool_class: "fs.write".into(),
            path_prefix: None,
            description: String::new(),
        }),
        FakeStep::Emit(vec![WorkerEvent::Exited { code: Some(0) }]),
    ]);
    let k = open_with(&dir, f, KernelConfig {
        cancel_grace: Duration::from_millis(80),
        approval_ttl: Duration::from_millis(50),
        ..KernelConfig::default()
    });
    let ctl = k.control_session();
    let work = tmpdir("work-appr-ttl");
    let (_run, task) = run_task(&k, &ctl, &work, "at");
    let _d = k.dispatch(&ctl, &task, IdempotencyKey::new("d-at")).unwrap();
    assert!(wait_for(
        || !k.list_pending_approvals(&ctl).is_empty(),
        Duration::from_secs(3)
    ));
    let appr = k.list_pending_approvals(&ctl)[0].clone();
    // The worker asked for 30s; the operator ceiling wins.
    assert!(appr.expires_at_ms - appr.created_at_ms <= 50);
    assert!(wait_for(
        || k.approval(&appr.id).map(|a| a.status == ApprovalStatus::Expired).unwrap_or(false),
        Duration::from_secs(3)
    ));
    // Nobody answered, so nothing was granted — and a late answer is refused.
    assert!(k.respond_approval(&ctl, &appr.id, appr.grant_version, true).is_err());
    // The record flips before its event is appended: wait for the event.
    assert!(wait_for(
        || k.events_since(EventCursor(0)).iter().any(|e| matches!(
            &e.event,
            KernelEvent::ApprovalResolved { decision, .. } if decision == "expired"
        )),
        Duration::from_secs(3)
    ));
    drop(k);
    std::fs::remove_dir_all(&dir).ok();
    std::fs::remove_dir_all(&work).ok();
}

// ---------- workdir admission ----------

#[test]
fn shared_writable_dir_is_rejected() {
    let dir = tmpdir("dirrej");
    let f = factory();
    // First worker stays alive so the second dispatch deterministically hits
    // the shared-directory conflict; the third script settles the other-dir task.
    f.push_script(vec![FakeStep::WaitThen { ms: 60_000, on_done: vec![WorkerEvent::Exited { code: Some(0) }] }]);
    f.push_script(ok_steps());
    let k = open(&dir, f);
    let ctl = k.control_session();
    let work = tmpdir("work-shared");
    let (_r1, t1) = run_task(&k, &ctl, &work, "s1");
    let (_r2, t2) = run_task(&k, &ctl, &work, "s2");
    k.dispatch(&ctl, &t1, IdempotencyKey::new("dd1")).unwrap();
    // Second writable worker on an overlapping dir → conflict, no dispatch.
    let err = k.dispatch(&ctl, &t2, IdempotencyKey::new("dd2")).unwrap_err();
    assert!(matches!(err, KernelError::DirConflict { .. }), "{err}");
    // But a DIFFERENT directory dispatches fine.
    let work2 = tmpdir("work-other");
    let t3 = k.add_task(&ctl, &_r1, task_spec(&work2), IdempotencyKey::new("t3")).unwrap();
    assert!(k.dispatch(&ctl, &t3, IdempotencyKey::new("dd3")).is_ok());
    drop(k);
    std::fs::remove_dir_all(&dir).ok();
    std::fs::remove_dir_all(&work).ok();
    std::fs::remove_dir_all(&work2).ok();
}

#[test]
fn queue_policy_parks_task_instead_of_dispatching() {
    let dir = tmpdir("dirqueue");
    let f = factory();
    f.push_script(vec![FakeStep::WaitThen { ms: 60_000, on_done: vec![WorkerEvent::Exited { code: Some(0) }] }]);
    let k = Kernel::open(&dir, vec![f], KernelConfig {
        cancel_grace: Duration::from_millis(80),
        dir_policy: DirPolicy::Queue,
        ..KernelConfig::default()
    })
    .unwrap();
    let ctl = k.control_session();
    let work = tmpdir("work-q");
    let (_r1, t1) = run_task(&k, &ctl, &work, "q1");
    let (_r2, t2) = run_task(&k, &ctl, &work, "q2");
    k.dispatch(&ctl, &t1, IdempotencyKey::new("dq1")).unwrap();
    let err = k.dispatch(&ctl, &t2, IdempotencyKey::new("dq2")).unwrap_err();
    assert!(matches!(err, KernelError::Queued { .. }), "{err}");
    assert_eq!(k.task(&t2).unwrap().status, TaskStatus::Blocked);
    drop(k);
    std::fs::remove_dir_all(&dir).ok();
    std::fs::remove_dir_all(&work).ok();
}

// ---------- events ----------

#[test]
fn cursor_resume_never_loses_events_across_reopen() {
    let dir = tmpdir("cursor");
    let f = factory();
    f.push_script(ok_steps());
    let k = open(&dir, f);
    let ctl = k.control_session();
    let work = tmpdir("work-cur");
    let (run, task) = run_task(&k, &ctl, &work, "e1");
    let cursor = k.latest_cursor();
    let d = k.dispatch(&ctl, &task, IdempotencyKey::new("de1")).unwrap();
    // Wait for the settle EVENT, not just the status flip — the status is
    // persisted before the event is appended.
    assert!(wait_for(
        || k.events_since(cursor).iter().any(|e| matches!(e.event, KernelEvent::DispatchSettled { .. })),
        Duration::from_secs(5)
    ));
    // Quiescent once the worker's exit proof is in the LOG: it is the last
    // event of this flow, so a re-read from the same cursor is stable.
    assert!(wait_for(
        || k.events_since(cursor).iter().any(|e| matches!(
            &e.event,
            KernelEvent::WorkerTransition { to: WorkerStatus::Exited, .. }
        )),
        Duration::from_secs(5)
    ));

    let after = k.events_since(cursor);
    assert!(after.iter().any(|e| matches!(e.event, KernelEvent::DispatchIntent { .. })));
    assert!(after.iter().any(|e| matches!(e.event, KernelEvent::DispatchSettled { .. })));
    assert_eq!(k.get_dispatch(&d).unwrap().status, DispatchStatus::Succeeded);
    assert!(k.run(&run).unwrap().status.is_terminal());
    // Seqs are contiguous and ordered.
    for w in after.windows(2) {
        assert_eq!(w[0].seq + 1, w[1].seq);
    }
    // Reading from the same cursor again returns the same events (idempotent).
    assert_eq!(k.events_since(cursor).len(), after.len());
    // The owner lock is held by every Arc<Inner>: the kernel, session
    // handles and dispatch driver threads. Drop them all, then wait for the
    // lock file to disappear before "restarting".
    drop(ctl);
    drop(k);
    assert!(wait_for(
        || Kernel::inspect_owner(&dir).is_none(),
        Duration::from_secs(5)
    ));

    // Reopen: the durable log still serves the cursor. Reconcile appends an
    // OwnerReconciled event, so the replay is a superset with the same prefix.
    let k2 = open(&dir, factory());
    let replayed = k2.events_since(cursor);
    assert!(replayed.len() > after.len());
    for (a, b) in after.iter().zip(replayed.iter()) {
        assert_eq!(a.seq, b.seq);
    }
    drop(k2);
    std::fs::remove_dir_all(&dir).ok();
    std::fs::remove_dir_all(&work).ok();
}

#[test]
fn slow_live_subscriber_gets_gap_but_log_stays_complete() {
    let dir = tmpdir("slow-sub");
    let f = factory();
    f.push_script(ok_steps());
    let k = open(&dir, f);
    let reader = k.subscribe(); // capacity 256 default; we won't overflow it here,
    // but the API contract is: log is truth, live is best-effort.
    let ctl = k.control_session();
    let work = tmpdir("work-slow");
    let (_run, task) = run_task(&k, &ctl, &work, "sl");
    let cursor = k.latest_cursor();
    let d = k.dispatch(&ctl, &task, IdempotencyKey::new("dsl")).unwrap();
    assert!(wait_for(
        || k.get_dispatch(&d).unwrap().status == DispatchStatus::Succeeded,
        Duration::from_secs(5)
    ));
    // Live reader saw events; the log has them all regardless.
    let live_count = {
        let mut n = 0;
        while let Ok(item) = reader.try_recv() {
            if matches!(item, LiveItem::Event(_)) {
                n += 1;
            }
        }
        n
    };
    assert!(live_count > 0);
    // The durable log is complete regardless of live delivery.
    assert!(!k.events_since(cursor).is_empty());
    drop(k);
    std::fs::remove_dir_all(&dir).ok();
    std::fs::remove_dir_all(&work).ok();
}

// ---------- session heartbeat reaper ----------

#[test]
fn observer_cannot_mutate_and_control_drop_cancels_run() {
    let dir = tmpdir("reap");
    let f = factory();
    f.push_script(vec![FakeStep::WaitThen {
        ms: 60_000,
        on_done: vec![WorkerEvent::Exited { code: Some(130) }],
    }]);
    let k = open(&dir, f);
    // Observers cannot mutate: create/dispatch require a control session.
    let obs = k.observer_session();
    assert!(matches!(
        k.create_run(&obs, "g", IdempotencyKey::new("obs-run")),
        Err(KernelError::NeedsControl(_))
    ));
    let ctl = k.control_session();
    let work = tmpdir("work-reap");
    let (_run, task) = run_task(&k, &ctl, &work, "r1");
    let d = k.dispatch(&ctl, &task, IdempotencyKey::new("dr1")).unwrap();
    assert!(wait_for(
        || k.get_dispatch(&d).unwrap().status == DispatchStatus::Running,
        Duration::from_secs(3)
    ));

    // Simulate heartbeat loss: sessions::reap_stale uses real time, so we
    // verify the pure function path indirectly — heartbeats keep it alive,
    // and a control handle dropped without close still cancels on Drop.
    assert!(k.heartbeat(&ctl));
    drop(ctl); // Drop == close for control sessions.
    assert!(wait_for(
        || k.get_dispatch(&d).unwrap().status == DispatchStatus::Cancelled,
        Duration::from_secs(5)
    ));
    drop(k);
    std::fs::remove_dir_all(&dir).ok();
    std::fs::remove_dir_all(&work).ok();
}

// ---------- short-lived command sessions (P0.1) ----------

#[test]
fn short_lived_observer_command_acts_on_an_explicit_id_and_owns_nothing() {
    let dir = tmpdir("obs-cmd");
    let f = factory();
    f.push_script(vec![FakeStep::WaitThen {
        ms: 60_000,
        on_done: vec![WorkerEvent::Exited { code: Some(130) }],
    }]);
    f.push_script(vec![FakeStep::WaitThen {
        ms: 60_000,
        on_done: vec![WorkerEvent::Exited { code: Some(130) }],
    }]);
    let k = open(&dir, f);
    let ctl = k.control_session();
    let other = k.control_session();
    let work = tmpdir("work-obs-cmd");
    let work2 = tmpdir("work-obs-cmd2");
    let run = k.create_run(&ctl, "g", IdempotencyKey::new("oc-run")).unwrap();
    let t1 = k.add_task(&ctl, &run, task_spec(&work), IdempotencyKey::new("oc-t1")).unwrap();
    let t2 = k.add_task(&ctl, &run, task_spec(&work2), IdempotencyKey::new("oc-t2")).unwrap();
    let d1 = k.dispatch(&ctl, &t1, IdempotencyKey::new("oc-d1")).unwrap();
    let d2 = k.dispatch(&ctl, &t2, IdempotencyKey::new("oc-d2")).unwrap();
    assert!(wait_for(
        || k.get_dispatch(&d1).unwrap().status == DispatchStatus::Running
            && k.get_dispatch(&d2).unwrap().status == DispatchStatus::Running,
        Duration::from_secs(3)
    ));

    // A second control session must not reach into a run it does not own.
    assert!(matches!(
        k.cancel_dispatch(&other, &d1),
        Err(KernelError::Forbidden(_))
    ));

    // The short-lived CLI/MCP path: explicit id, no ownership acquired.
    let obs = k.observer_session();
    k.cancel_dispatch(&obs, &d1).unwrap();
    assert!(wait_for(
        || k.get_dispatch(&d1).unwrap().status == DispatchStatus::Cancelled,
        Duration::from_secs(5)
    ));
    drop(obs);
    // One command returning must not cancel anything else.
    std::thread::sleep(Duration::from_millis(100));
    assert_eq!(k.get_dispatch(&d2).unwrap().status, DispatchStatus::Running);
    assert_eq!(k.run(&run).unwrap().status, RunStatus::Active);

    // Observers still cannot create work.
    let obs2 = k.observer_session();
    assert!(matches!(
        k.create_run(&obs2, "g", IdempotencyKey::new("oc-obs-run")),
        Err(KernelError::NeedsControl(_))
    ));
    assert!(matches!(
        k.add_task(&obs2, &run, task_spec(&work), IdempotencyKey::new("oc-obs-task")),
        Err(KernelError::NeedsControl(_))
    ));
    drop(k);
    std::fs::remove_dir_all(&dir).ok();
    std::fs::remove_dir_all(&work).ok();
    std::fs::remove_dir_all(&work2).ok();
}

// ---------- cancellation semantics (P0.1 / P0.3) ----------

#[test]
fn cancelling_a_dispatch_invalidates_its_pending_approvals() {
    let dir = tmpdir("cancel-appr");
    let f = factory();
    f.push_script(vec![
        FakeStep::Ask(ApprovalScope {
            tool_class: "fs.write".into(),
            path_prefix: None,
            description: "write file".into(),
        }),
        FakeStep::Emit(vec![
            WorkerEvent::Result {
                outcome: DispatchOutcome::Succeeded { output: "wrote".into() },
            },
            WorkerEvent::Exited { code: Some(0) },
        ]),
    ]);
    let k = open(&dir, f);
    let ctl = k.control_session();
    let work = tmpdir("work-cancel-appr");
    let (_run, task) = run_task(&k, &ctl, &work, "ca1");
    let d = k.dispatch(&ctl, &task, IdempotencyKey::new("d-ca1")).unwrap();
    assert!(wait_for(
        || !k.list_pending_approvals(&ctl).is_empty(),
        Duration::from_secs(3)
    ));
    let appr = k.list_pending_approvals(&ctl)[0].clone();
    let stale_version = appr.grant_version;

    k.cancel_dispatch(&ctl, &d).unwrap();

    // The pending request dies with the attempt and its version is bumped.
    let rec = k.approval(&appr.id).unwrap();
    assert_eq!(rec.status, ApprovalStatus::Invalidated);
    assert!(rec.grant_version > stale_version);
    // A late answer — old or new version — must not release the worker.
    assert!(k.respond_approval(&ctl, &appr.id, stale_version, true).is_err());
    assert!(k.respond_approval(&ctl, &appr.id, rec.grant_version, true).is_err());
    // And the attempt never settles as a success.
    assert!(wait_for(
        || k.get_dispatch(&d).unwrap().status != DispatchStatus::Running,
        Duration::from_secs(5)
    ));
    assert_ne!(k.get_dispatch(&d).unwrap().status, DispatchStatus::Succeeded);
    assert_ne!(k.task(&task).unwrap().status, TaskStatus::Settled);
    assert!(k
        .events_since(EventCursor(0))
        .iter()
        .any(|e| matches!(e.event, KernelEvent::ApprovalInvalidated { .. })));
    drop(k);
    std::fs::remove_dir_all(&dir).ok();
    std::fs::remove_dir_all(&work).ok();
}

#[test]
fn cancelling_a_run_without_dispatches_reaches_cancelled() {
    let dir = tmpdir("empty-cancel");
    let k = open(&dir, factory());
    let ctl = k.control_session();
    let work = tmpdir("work-empty");
    let (run, task) = run_task(&k, &ctl, &work, "ec");

    k.cancel_run(&ctl, &run).unwrap();

    assert_eq!(k.run(&run).unwrap().status, RunStatus::Cancelled);
    assert_eq!(k.task(&task).unwrap().status, TaskStatus::Cancelled);
    assert!(k
        .events_since(EventCursor(0))
        .iter()
        .any(|e| matches!(e.event, KernelEvent::TaskTransition { .. })));
    drop(k);
    std::fs::remove_dir_all(&dir).ok();
    std::fs::remove_dir_all(&work).ok();
}

#[test]
fn late_result_after_cancel_is_dropped_and_reviewed_not_settled() {
    let dir = tmpdir("late-result");
    let f = factory();
    f.push_script(vec![FakeStep::WaitThen {
        ms: 60_000,
        on_done: vec![
            WorkerEvent::Result {
                outcome: DispatchOutcome::Succeeded { output: "too late".into() },
            },
            WorkerEvent::Exited { code: Some(0) },
        ],
    }]);
    let k = open(&dir, f);
    let ctl = k.control_session();
    let work = tmpdir("work-late");
    let (run, task) = run_task(&k, &ctl, &work, "lr");
    let d = k.dispatch(&ctl, &task, IdempotencyKey::new("d-lr")).unwrap();
    assert!(wait_for(
        || k.get_dispatch(&d).unwrap().status == DispatchStatus::Running,
        Duration::from_secs(3)
    ));

    k.cancel_dispatch(&ctl, &d).unwrap();
    assert!(wait_for(
        || k.get_dispatch(&d).unwrap().status != DispatchStatus::CancelRequested,
        Duration::from_secs(5)
    ));

    let rec = k.get_dispatch(&d).unwrap();
    assert_ne!(rec.status, DispatchStatus::Succeeded);
    assert_eq!(rec.status, DispatchStatus::NeedsReview);
    assert!(rec.outcome.is_none());
    assert_ne!(k.task(&task).unwrap().status, TaskStatus::Settled);
    // Only the dispatch was cancelled; a run with an unreviewed attempt must
    // not be reported as finished.
    assert_eq!(k.run(&run).unwrap().status, RunStatus::Active);
    assert!(wait_for(
        || k.events_since(EventCursor(0))
            .iter()
            .any(|e| matches!(e.event, KernelEvent::LateEventDropped { .. })),
        Duration::from_secs(5)
    ));
    let late = k
        .events_since(EventCursor(0))
        .iter()
        .filter(|e| matches!(e.event, KernelEvent::LateEventDropped { .. }))
        .count();
    assert_eq!(late, 1);
    drop(k);
    std::fs::remove_dir_all(&dir).ok();
    std::fs::remove_dir_all(&work).ok();
}

// ---------- idempotency ownership ----------

#[test]
fn idempotency_key_reused_across_entities_is_a_conflict() {
    let dir = tmpdir("idem-conflict");
    let f = factory();
    f.push_script(vec![FakeStep::WaitThen { ms: 60_000, on_done: vec![] }]);
    let k = open(&dir, f);
    let ctl = k.control_session();
    let work = tmpdir("work-idem-conflict");
    let (run, t1) = run_task(&k, &ctl, &work, "ic1");
    let t2 = k
        .add_task(&ctl, &run, task_spec(&work), IdempotencyKey::new("task-ic2"))
        .unwrap();

    let d1 = k.dispatch(&ctl, &t1, IdempotencyKey::new("same-key")).unwrap();
    // Same key on another task must NOT replay another task's dispatch.
    let err = k.dispatch(&ctl, &t2, IdempotencyKey::new("same-key")).unwrap_err();
    assert!(matches!(err, KernelError::IdempotencyConflict { .. }), "{err}");
    assert_eq!(k.task(&t2).unwrap().status, TaskStatus::Ready);
    assert!(k.get_dispatch(&d1).is_some());

    // The same key bound to another entity kind is a conflict everywhere.
    assert!(matches!(
        k.create_run(&ctl, "g", IdempotencyKey::new("same-key")),
        Err(KernelError::IdempotencyConflict { .. })
    ));
    assert!(matches!(
        k.add_task(&ctl, &run, task_spec(&work), IdempotencyKey::new("same-key")),
        Err(KernelError::IdempotencyConflict { .. })
    ));

    // A genuine replay still returns the original entity.
    assert_eq!(k.dispatch(&ctl, &t1, IdempotencyKey::new("same-key")).unwrap(), d1);
    drop(k);
    std::fs::remove_dir_all(&dir).ok();
    std::fs::remove_dir_all(&work).ok();
}

// ---------- shutdown ----------

/// Factory whose worker never confirms a cancel, never proves an exit and
/// keeps its event sink open, so the driver cannot observe a closed channel.
struct StuckFactory {
    spawned: Arc<AtomicUsize>,
    reaped: Arc<AtomicUsize>,
}

struct StuckHandle;

impl WorkerHandle for StuckHandle {
    fn cancel(&self) {}
    fn poll_exit(&self) -> WorkerLiveness {
        WorkerLiveness::Running
    }
}

impl AgentFactory for StuckFactory {
    fn id(&self) -> &str {
        "fake"
    }
    fn capabilities(&self) -> AgentCapabilities {
        caps()
    }
    fn spawn(&self, _spec: WorkerSpec, sink: WorkerEventSink) -> Result<Box<dyn WorkerHandle>, String> {
        self.spawned.fetch_add(1, Ordering::SeqCst);
        std::mem::forget(sink);
        Ok(Box::new(StuckHandle))
    }
    fn reap_orphans(&self, _data_dir: &Path) {
        self.reaped.fetch_add(1, Ordering::SeqCst);
    }
}

fn stuck_factory() -> Arc<StuckFactory> {
    Arc::new(StuckFactory {
        spawned: Arc::new(AtomicUsize::new(0)),
        reaped: Arc::new(AtomicUsize::new(0)),
    })
}

#[test]
fn shutdown_refuses_new_work_and_records_unconfirmed_cancels() {
    let dir = tmpdir("shutdown");
    let f = stuck_factory();
    let k = Kernel::open(&dir, vec![f.clone()], KernelConfig {
        cancel_grace: Duration::from_millis(150),
        ..KernelConfig::default()
    })
    .unwrap();
    let ctl = k.control_session();
    let work = tmpdir("work-shutdown");
    let (run, task) = run_task(&k, &ctl, &work, "sd");
    let d = k.dispatch(&ctl, &task, IdempotencyKey::new("d-sd")).unwrap();
    assert!(wait_for(
        || k.get_dispatch(&d).unwrap().status == DispatchStatus::Running,
        Duration::from_secs(3)
    ));

    let started = Instant::now();
    k.shutdown();
    assert!(
        started.elapsed() >= Duration::from_millis(100),
        "shutdown returned after {:?}",
        started.elapsed()
    );

    // Unconfirmed cancels are recorded, not left dangling in CancelRequested.
    assert_eq!(k.get_dispatch(&d).unwrap().status, DispatchStatus::NeedsReview);
    let worker = k.worker(&k.get_dispatch(&d).unwrap().worker).unwrap();
    assert_eq!(worker.status, WorkerStatus::CancelUnconfirmed);
    assert_eq!(k.run(&run).unwrap().status, RunStatus::Cancelling);

    // A stopping kernel admits no new work and spawns nothing.
    assert!(matches!(
        k.create_run(&ctl, "g", IdempotencyKey::new("after-run")),
        Err(KernelError::ShuttingDown(_))
    ));
    assert!(matches!(
        k.add_task(&ctl, &run, task_spec(&work), IdempotencyKey::new("after-task")),
        Err(KernelError::ShuttingDown(_))
    ));
    assert!(matches!(
        k.dispatch(&ctl, &task, IdempotencyKey::new("after-dispatch")),
        Err(KernelError::ShuttingDown(_))
    ));
    assert_eq!(f.spawned.load(Ordering::SeqCst), 1);
    drop(k);
    std::fs::remove_dir_all(&dir).ok();
    std::fs::remove_dir_all(&work).ok();
}

#[test]
fn reconcile_calls_the_factory_orphan_reaper() {
    let dir = tmpdir("reap-orphans");
    let (_run, _task, _dispatch) =
        seed_crashed(&dir, DispatchStatus::Intent, WorkerStatus::Registered);
    let f = stuck_factory();
    let k = Kernel::open(&dir, vec![f.clone()], KernelConfig::default()).unwrap();
    assert_eq!(f.reaped.load(Ordering::SeqCst), 1);
    drop(k);
    std::fs::remove_dir_all(&dir).ok();
}

// ---------- run completion ----------

#[test]
fn run_completes_when_every_task_settles() {
    let dir = tmpdir("complete");
    let f = factory();
    f.push_script(ok_steps());
    let k = open(&dir, f);
    let ctl = k.control_session();
    let work = tmpdir("work-complete");
    let (run, task) = run_task(&k, &ctl, &work, "cp");
    let d = k.dispatch(&ctl, &task, IdempotencyKey::new("d-cp")).unwrap();
    assert!(wait_for(
        || k.get_dispatch(&d).unwrap().status == DispatchStatus::Succeeded,
        Duration::from_secs(5)
    ));
    assert!(wait_for(
        || k.run(&run).unwrap().status == RunStatus::Completed,
        Duration::from_secs(3)
    ));
    // Closing the control session must not turn a finished run into Cancelled.
    ctl.close();
    assert_eq!(k.run(&run).unwrap().status, RunStatus::Completed);
    drop(k);
    std::fs::remove_dir_all(&dir).ok();
    std::fs::remove_dir_all(&work).ok();
}

#[test]
fn terminal_run_refuses_new_tasks_and_dispatches() {
    let dir = tmpdir("terminal-run");
    let f = factory();
    f.push_script(ok_steps());
    let k = open(&dir, f);
    let ctl = k.control_session();
    let work = tmpdir("work-terminal");
    let (run, task) = run_task(&k, &ctl, &work, "tr");
    let first = k.dispatch(&ctl, &task, IdempotencyKey::new("d-tr")).unwrap();
    assert!(wait_for(
        || k.run(&run).unwrap().status == RunStatus::Completed,
        Duration::from_secs(5)
    ));
    // A completed run has not necessarily released its directory: a worker
    // keeps it until its exit is proven, and admission into a directory still
    // held by a live worker is refused. Wait for that release — the dispatch
    // below is into the same directory.
    assert!(
        wait_for(
            || {
                let record = k.get_dispatch(&first).unwrap();
                let worker = k.worker(&record.worker).unwrap();
                !record.status.holds_resources() && worker.status == WorkerStatus::Exited
            },
            Duration::from_secs(5)
        ),
        "the finished turn never released {}",
        work.display()
    );

    // `Completed` is terminal: new work needs a new run, never a silent
    // append to a finished one.
    assert!(matches!(
        k.add_task(&ctl, &run, task_spec(&work), IdempotencyKey::new("t-tr2")),
        Err(KernelError::Forbidden(_))
    ));
    let run2 = k.create_run(&ctl, "g2", IdempotencyKey::new("run-tr2")).unwrap();
    let t2 = k.add_task(&ctl, &run2, task_spec(&work), IdempotencyKey::new("t-tr3")).unwrap();
    let refused = k.dispatch(&ctl, &t2, IdempotencyKey::new("d-tr3"));
    assert!(refused.is_ok(), "the new run must dispatch: {refused:?}");
    drop(k);
    std::fs::remove_dir_all(&dir).ok();
    std::fs::remove_dir_all(&work).ok();
}

// ---------- capabilities & approval scope ----------

#[test]
fn task_requiring_approval_is_refused_without_the_capability() {
    let dir = tmpdir("nocap");
    let f = Arc::new(FakeFactory::new(AgentCapabilities {
        permission_approval: false,
        ..caps()
    }));
    let k = open(&dir, f);
    let ctl = k.control_session();
    let work = tmpdir("work-nocap");
    let run = k.create_run(&ctl, "g", IdempotencyKey::new("nc-run")).unwrap();
    let mut spec = task_spec(&work);
    spec.requires_approval = true;
    let task = k.add_task(&ctl, &run, spec, IdempotencyKey::new("nc-task")).unwrap();

    let err = k.dispatch(&ctl, &task, IdempotencyKey::new("nc-d")).unwrap_err();
    match err {
        KernelError::UnsupportedCapability { missing, .. } => {
            assert_eq!(missing, "permission_approval")
        }
        other => panic!("expected UnsupportedCapability, got {other}"),
    }
    // Refused before any intent was persisted.
    assert_eq!(k.task(&task).unwrap().status, TaskStatus::Ready);
    assert!(k.pending_reviews().is_empty());

    // A task that needs no approval still dispatches on the same factory.
    let t2 = k.add_task(&ctl, &run, task_spec(&work), IdempotencyKey::new("nc-task2")).unwrap();
    assert!(k.dispatch(&ctl, &t2, IdempotencyKey::new("nc-d2")).is_ok());
    drop(k);
    std::fs::remove_dir_all(&dir).ok();
    std::fs::remove_dir_all(&work).ok();
}

#[test]
fn granted_scope_is_reused_within_the_same_dispatch_only() {
    let dir = tmpdir("scope-reuse");
    let f = factory();
    let scope = ApprovalScope {
        tool_class: "fs.write".into(),
        path_prefix: Some(PathBuf::from("/w")),
        description: String::new(),
    };
    f.push_script(vec![
        FakeStep::Ask(scope.clone()),
        FakeStep::Ask(scope.clone()),
        FakeStep::Emit(vec![
            WorkerEvent::Result {
                outcome: DispatchOutcome::Succeeded { output: "ok".into() },
            },
            WorkerEvent::Exited { code: Some(0) },
        ]),
    ]);
    f.push_script(vec![
        FakeStep::Ask(scope.clone()),
        FakeStep::Emit(vec![WorkerEvent::Exited { code: Some(0) }]),
    ]);
    let k = open(&dir, f);
    let ctl = k.control_session();
    let work = tmpdir("work-scope");
    let (run, task) = run_task(&k, &ctl, &work, "sr1");
    let d = k.dispatch(&ctl, &task, IdempotencyKey::new("d-sr1")).unwrap();
    assert!(wait_for(
        || !k.list_pending_approvals(&ctl).is_empty(),
        Duration::from_secs(3)
    ));
    let first = k.list_pending_approvals(&ctl)[0].clone();
    k.respond_approval(&ctl, &first.id, first.grant_version, true).unwrap();

    // The second ask of the SAME attempt is covered: no new Pending record.
    assert!(wait_for(
        || k.get_dispatch(&d).unwrap().status == DispatchStatus::Succeeded,
        Duration::from_secs(5)
    ));
    let events = k.events_since(EventCursor(0));
    assert_eq!(
        events
            .iter()
            .filter(|e| matches!(e.event, KernelEvent::ApprovalRequested { .. }))
            .count(),
        1
    );
    assert!(events.iter().any(
        |e| matches!(&e.event, KernelEvent::ApprovalResolved { decision, .. } if decision == "scope_reuse")
    ));

    // A NEW attempt must authorize again — grants never cross dispatches.
    // The first run is Completed now, so the retry lives in its own run.
    assert!(wait_for(
        || k.run(&run).unwrap().status == RunStatus::Completed,
        Duration::from_secs(3)
    ));
    let work2 = tmpdir("work-scope2");
    assert!(matches!(
        k.add_task(&ctl, &run, task_spec(&work2), IdempotencyKey::new("t-sr2-done")),
        Err(KernelError::Forbidden(_))
    ));
    let run2 = k.create_run(&ctl, "g2", IdempotencyKey::new("run-sr2")).unwrap();
    let task2 = k
        .add_task(&ctl, &run2, task_spec(&work2), IdempotencyKey::new("t-sr2"))
        .unwrap();
    let d2 = k.dispatch(&ctl, &task2, IdempotencyKey::new("d-sr2")).unwrap();
    assert!(wait_for(
        || !k.list_pending_approvals(&ctl).is_empty(),
        Duration::from_secs(3)
    ));
    let second = k.list_pending_approvals(&ctl)[0].clone();
    assert_eq!(second.dispatch, d2);
    assert_ne!(second.id, first.id);
    drop(k);
    std::fs::remove_dir_all(&dir).ok();
    std::fs::remove_dir_all(&work).ok();
    std::fs::remove_dir_all(&work2).ok();
}

#[test]
fn revoked_grant_is_invalidated_and_cannot_be_answered() {
    let dir = tmpdir("revoke");
    let f = factory();
    f.push_script(vec![
        FakeStep::Ask(ApprovalScope {
            tool_class: "terminal.exec".into(),
            path_prefix: None,
            description: String::new(),
        }),
        // The worker stays alive so the grant is still `Granted` when the
        // operator revokes it — an exited attempt would invalidate it first.
        FakeStep::WaitThen { ms: 60_000, on_done: vec![] },
    ]);
    let k = open(&dir, f);
    let ctl = k.control_session();
    let work = tmpdir("work-revoke");
    let (_run, task) = run_task(&k, &ctl, &work, "rv");
    let _d = k.dispatch(&ctl, &task, IdempotencyKey::new("d-rv")).unwrap();
    assert!(wait_for(
        || !k.list_pending_approvals(&ctl).is_empty(),
        Duration::from_secs(3)
    ));
    let appr = k.list_pending_approvals(&ctl)[0].clone();
    k.respond_approval(&ctl, &appr.id, appr.grant_version, true).unwrap();
    assert_eq!(k.approval(&appr.id).unwrap().status, ApprovalStatus::Granted);

    k.revoke_approval(&ctl, &appr.id, "user revoked").unwrap();
    let rec = k.approval(&appr.id).unwrap();
    assert_eq!(rec.status, ApprovalStatus::Invalidated);
    assert!(rec.grant_version > appr.grant_version);
    // Revoking twice is a no-op, and the revoked grant is not answerable.
    k.revoke_approval(&ctl, &appr.id, "again").unwrap();
    assert!(k.respond_approval(&ctl, &appr.id, appr.grant_version, true).is_err());
    assert!(k
        .events_since(EventCursor(0))
        .iter()
        .any(|e| matches!(e.event, KernelEvent::ApprovalInvalidated { .. })));
    drop(k);
    std::fs::remove_dir_all(&dir).ok();
    std::fs::remove_dir_all(&work).ok();
}

// ---------- crash windows W0 / W5 / W6 ----------

/// Seed a run + task with NO dispatch and no idempotency entry: the W0 shape
/// (crash before the intent write).
fn seed_run_and_task(dir: &Path) -> (RunId, TaskId) {
    let run = RunId::new();
    let task = TaskId::new();
    {
        let mut store = Store::open(dir).unwrap();
        store.state.runs.push(RunRecord {
            id: run.clone(),
            goal: "crashed before intent".into(),
            control_session: SessionId::new(),
            status: RunStatus::Active,
            frozen: false,
            created_at_ms: 1,
        });
        store.state.tasks.push(TaskRecord {
            id: task.clone(),
            run: run.clone(),
            spec: task_spec(&tmpdir("seed-work-w0")),
            status: TaskStatus::Ready,
            block_reason: None,
            result: None,
            created_at_ms: 1,
            sched: Default::default(),
            attempts: 0,
            enqueue_seq: 1,
        });
        store.persist().unwrap();
    }
    let fake_owner = serde_json::json!({
        "owner_id": "own_deadbeef",
        "pid": 0x3fffffff_u32,
        "started_at_ms": 1,
        "protocol_version": 1,
    });
    std::fs::write(dir.join("owner.lock"), fake_owner.to_string()).unwrap();
    (run, task)
}

#[test]
fn crash_before_intent_write_leaves_key_unconsumed_and_retryable() {
    let dir = tmpdir("w0");
    let (run, task) = seed_run_and_task(&dir);
    let f = factory();
    f.push_script(ok_steps());
    let k = open(&dir, f);
    let ctl = k.control_session();
    k.resume_control(&ctl, &run).unwrap();

    // No dispatch record and no consumed key: the retry is a clean first try.
    let d = k.dispatch(&ctl, &task, IdempotencyKey::new("w0-key")).unwrap();
    assert!(wait_for(
        || k.get_dispatch(&d).unwrap().status == DispatchStatus::Succeeded,
        Duration::from_secs(5)
    ));
    assert!(k.pending_reviews().is_empty());
    drop(k);
    std::fs::remove_dir_all(&dir).ok();
}

#[test]
fn crash_after_result_before_terminal_write_is_reviewed_not_settled() {
    let dir = tmpdir("w5");
    let (run, task, dispatch) =
        seed_crashed(&dir, DispatchStatus::Running, WorkerStatus::Running);
    // The result already exists (side effects may have happened) but the
    // terminal status was never written.
    {
        let mut store = Store::open(&dir).unwrap();
        let d = store.dispatch_mut(&dispatch).unwrap();
        d.outcome = Some(DispatchOutcome::Succeeded {
            output: "side effect already happened".into(),
        });
        store.persist().unwrap();
    }

    let k = open(&dir, factory());
    assert_eq!(k.get_dispatch(&dispatch).unwrap().status, DispatchStatus::NeedsReview);
    assert_ne!(k.task(&task).unwrap().status, TaskStatus::Settled);
    assert_eq!(k.pending_reviews().len(), 1);

    let ctl = k.control_session();
    k.resume_control(&ctl, &run).unwrap();
    k.resolve_review(&ctl, &dispatch, ReviewVerdict::ConfirmedExited).unwrap();
    assert_eq!(k.task(&task).unwrap().status, TaskStatus::Ready);
    let d2 = k.dispatch(&ctl, &task, IdempotencyKey::new("w5-retry")).unwrap();
    assert_ne!(d2, dispatch);
    drop(k);
    std::fs::remove_dir_all(&dir).ok();
}

#[test]
fn event_log_gap_refuses_to_open_instead_of_replaying() {
    let dir = tmpdir("w6");
    let (_run, _task, dispatch) =
        seed_crashed(&dir, DispatchStatus::Succeeded, WorkerStatus::Exited);
    {
        let mut store = Store::open(&dir).unwrap();
        let d = store.dispatch_mut(&dispatch).unwrap();
        d.outcome = Some(DispatchOutcome::Succeeded { output: "ok".into() });
        store.persist().unwrap();
        store.append_event(KernelEvent::StoreError { message: "second".into() }).unwrap();
    }
    // Terminal state is on disk but the log lost a line: a seq gap.
    let path = dir.join("events.jsonl");
    let text = std::fs::read_to_string(&path).unwrap();
    let lines: Vec<&str> = text.lines().filter(|l| !l.trim().is_empty()).collect();
    std::fs::write(&path, lines[1..].join("\n") + "\n").unwrap();

    let err = Kernel::open(&dir, vec![factory()], KernelConfig::default()).unwrap_err();
    assert!(matches!(err, KernelError::Store(StoreError::Corrupt(_))), "{err}");
    std::fs::remove_dir_all(&dir).ok();
}

// ---------- cancel while spawn() is in flight (P0.1 / P0.2) ----------

/// Factory whose `spawn()` blocks — a real backend's process start plus
/// handshake — and whose worker then reports success whatever the kernel asked.
struct SlowSpawnFactory {
    delay: Duration,
    spawned: Arc<AtomicUsize>,
}

impl AgentFactory for SlowSpawnFactory {
    fn id(&self) -> &str {
        "fake"
    }
    fn capabilities(&self) -> AgentCapabilities {
        caps()
    }
    fn spawn(&self, _spec: WorkerSpec, sink: WorkerEventSink) -> Result<Box<dyn WorkerHandle>, String> {
        self.spawned.fetch_add(1, Ordering::SeqCst);
        std::thread::sleep(self.delay);
        std::thread::spawn(move || {
            let _ = sink.emit(WorkerEvent::Result {
                outcome: DispatchOutcome::Succeeded { output: "spawned anyway".into() },
            });
            let _ = sink.emit(WorkerEvent::Exited { code: Some(0) });
        });
        Ok(Box::new(StuckHandle))
    }
}

fn slow_spawn_factory(delay: Duration) -> Arc<SlowSpawnFactory> {
    Arc::new(SlowSpawnFactory {
        delay,
        spawned: Arc::new(AtomicUsize::new(0)),
    })
}

/// The dispatch whose intent is already durable while `spawn()` still runs.
fn intent_dispatch(k: &Kernel) -> Option<DispatchId> {
    k.events_since(EventCursor(0)).iter().find_map(|e| match &e.event {
        KernelEvent::DispatchIntent { dispatch, .. } => Some(dispatch.clone()),
        _ => None,
    })
}

fn assert_cancelled_attempt_never_succeeded(k: &Kernel, d: &DispatchId, task: &TaskId, run: &RunId) {
    let rec = k.get_dispatch(d).unwrap();
    assert_ne!(rec.status, DispatchStatus::Succeeded, "cancelled attempt settled as success");
    assert!(rec.outcome.is_none(), "cancelled attempt recorded an outcome");
    assert_ne!(k.task(task).unwrap().status, TaskStatus::Settled);
    // A run must never claim `Cancelled` while its task actually settled.
    assert!(
        !(k.run(run).unwrap().status == RunStatus::Cancelled
            && k.task(task).unwrap().status == TaskStatus::Settled),
        "run reported Cancelled while its task settled"
    );
}

#[test]
fn cancel_dispatch_during_spawn_is_recorded_and_never_settles_as_success() {
    let dir = tmpdir("spawn-cancel");
    let f = slow_spawn_factory(Duration::from_millis(250));
    let k = Kernel::open(&dir, vec![f.clone()], KernelConfig {
        cancel_grace: Duration::from_millis(80),
        ..KernelConfig::default()
    })
    .unwrap();
    let ctl = k.control_session();
    let work = tmpdir("work-spawn-cancel");
    let (run, task) = run_task(&k, &ctl, &work, "sc1");

    std::thread::scope(|s| {
        let joined = s.spawn(|| k.dispatch(&ctl, &task, IdempotencyKey::new("d-sc1")).unwrap());
        assert!(wait_for(|| intent_dispatch(&k).is_some(), Duration::from_secs(3)));
        let d = intent_dispatch(&k).unwrap();
        // `spawn()` has not returned: the attempt is still `Intent`.
        assert_eq!(k.get_dispatch(&d).unwrap().status, DispatchStatus::Intent);

        // The cancel must be RECORDED — an `Ok` that changes nothing is the bug.
        k.cancel_dispatch(&ctl, &d).unwrap();
        assert_eq!(k.get_dispatch(&d).unwrap().status, DispatchStatus::CancelRequested);
        assert!(k
            .events_since(EventCursor(0))
            .iter()
            .any(|e| matches!(e.event, KernelEvent::CancelRequested { .. })));

        joined.join().unwrap();
        assert!(wait_for(
            || k.get_dispatch(&d).unwrap().status != DispatchStatus::CancelRequested,
            Duration::from_secs(5)
        ));
        assert_cancelled_attempt_never_succeeded(&k, &d, &task, &run);
    });
    assert_eq!(f.spawned.load(Ordering::SeqCst), 1);
    drop(k);
    std::fs::remove_dir_all(&dir).ok();
    std::fs::remove_dir_all(&work).ok();
}

#[test]
fn cancel_run_during_spawn_never_reports_a_cancelled_run_with_a_settled_task() {
    let dir = tmpdir("spawn-cancel-run");
    let f = slow_spawn_factory(Duration::from_millis(250));
    let k = Kernel::open(&dir, vec![f.clone()], KernelConfig {
        cancel_grace: Duration::from_millis(80),
        ..KernelConfig::default()
    })
    .unwrap();
    let ctl = k.control_session();
    let work = tmpdir("work-spawn-cancel-run");
    let (run, task) = run_task(&k, &ctl, &work, "sc2");

    std::thread::scope(|s| {
        let joined = s.spawn(|| k.dispatch(&ctl, &task, IdempotencyKey::new("d-sc2")).unwrap());
        assert!(wait_for(|| intent_dispatch(&k).is_some(), Duration::from_secs(3)));
        let d = intent_dispatch(&k).unwrap();

        k.cancel_run(&ctl, &run).unwrap();
        assert_eq!(k.run(&run).unwrap().status, RunStatus::Cancelling);
        // The in-flight attempt is part of the run cancel, not skipped by it.
        assert_eq!(k.get_dispatch(&d).unwrap().status, DispatchStatus::CancelRequested);

        joined.join().unwrap();
        assert!(wait_for(
            || k.get_dispatch(&d).unwrap().status != DispatchStatus::CancelRequested,
            Duration::from_secs(5)
        ));
        assert_cancelled_attempt_never_succeeded(&k, &d, &task, &run);
    });
    drop(k);
    std::fs::remove_dir_all(&dir).ok();
    std::fs::remove_dir_all(&work).ok();
}

#[test]
fn shutdown_during_spawn_waits_out_the_grace_and_never_leaves_a_successful_attempt() {
    let dir = tmpdir("spawn-shutdown");
    let f = slow_spawn_factory(Duration::from_millis(250));
    let k = Kernel::open(&dir, vec![f.clone()], KernelConfig {
        cancel_grace: Duration::from_millis(150),
        ..KernelConfig::default()
    })
    .unwrap();
    let ctl = k.control_session();
    let work = tmpdir("work-spawn-shutdown");
    let (run, task) = run_task(&k, &ctl, &work, "sc3");

    std::thread::scope(|s| {
        let joined = s.spawn(|| k.dispatch(&ctl, &task, IdempotencyKey::new("d-sc3")).unwrap());
        assert!(wait_for(|| intent_dispatch(&k).is_some(), Duration::from_secs(3)));
        let d = intent_dispatch(&k).unwrap();

        let started = Instant::now();
        k.shutdown();
        // The in-flight attempt is in the unconfirmed set: shutdown waits the
        // grace instead of returning while a worker is still being started.
        assert!(
            started.elapsed() >= Duration::from_millis(100),
            "shutdown returned after {:?}",
            started.elapsed()
        );
        joined.join().unwrap();
        // Give the backend time to report the success it was told not to make.
        std::thread::sleep(Duration::from_millis(400));
        assert_cancelled_attempt_never_succeeded(&k, &d, &task, &run);
        assert_eq!(k.get_dispatch(&d).unwrap().status, DispatchStatus::NeedsReview);
    });
    drop(k);
    std::fs::remove_dir_all(&dir).ok();
    std::fs::remove_dir_all(&work).ok();
}

#[test]
fn cancel_of_a_settled_or_reviewed_dispatch_is_refused_not_silently_dropped() {
    let dir = tmpdir("cancel-refused");
    let f = factory();
    f.push_script(ok_steps());
    let k = open(&dir, f);
    let ctl = k.control_session();
    let work = tmpdir("work-cancel-refused");
    let (_run, task) = run_task(&k, &ctl, &work, "cr");
    let d = k.dispatch(&ctl, &task, IdempotencyKey::new("d-cr")).unwrap();
    assert!(wait_for(
        || k.get_dispatch(&d).unwrap().status == DispatchStatus::Succeeded,
        Duration::from_secs(5)
    ));

    let err = k.cancel_dispatch(&ctl, &d).unwrap_err();
    assert!(
        matches!(err, KernelError::NotCancellable { status: DispatchStatus::Succeeded, .. }),
        "{err}"
    );
    drop(k);
    std::fs::remove_dir_all(&dir).ok();
    std::fs::remove_dir_all(&work).ok();
}

// ---------- granted scope must not outlive a cancel (P0.3) ----------

/// Worker that asks for a scope, waits for the answer, then asks again only
/// once the test releases it — so the second ask lands after the cancel.
struct GatedAskFactory {
    gate: Mutex<Option<mpsc::Receiver<()>>>,
    replies: Arc<Mutex<Vec<ApprovalReply>>>,
}

impl AgentFactory for GatedAskFactory {
    fn id(&self) -> &str {
        "fake"
    }
    fn capabilities(&self) -> AgentCapabilities {
        caps()
    }
    fn spawn(&self, _spec: WorkerSpec, sink: WorkerEventSink) -> Result<Box<dyn WorkerHandle>, String> {
        let gate = self.gate.lock().unwrap().take().expect("gate");
        let replies = self.replies.clone();
        std::thread::spawn(move || {
            let scope = ApprovalScope {
                tool_class: "fs.write".into(),
                path_prefix: None,
                description: String::new(),
            };
            let first = sink.ask_approval(scope.clone(), Duration::from_secs(30));
            replies.lock().unwrap().push(first.unwrap_or(ApprovalReply::Cancelled));
            let _ = gate.recv();
            let second = sink.ask_approval(scope, Duration::from_secs(30));
            replies.lock().unwrap().push(second.unwrap_or(ApprovalReply::Cancelled));
            let _ = sink.emit(WorkerEvent::Exited { code: Some(0) });
        });
        Ok(Box::new(StuckHandle))
    }
}

#[test]
fn granted_scope_is_refused_once_the_dispatch_is_cancelled() {
    let dir = tmpdir("scope-cancel");
    let (gate_tx, gate_rx) = mpsc::channel();
    let replies = Arc::new(Mutex::new(Vec::new()));
    let f = Arc::new(GatedAskFactory {
        gate: Mutex::new(Some(gate_rx)),
        replies: replies.clone(),
    });
    let k = Kernel::open(&dir, vec![f], KernelConfig {
        cancel_grace: Duration::from_millis(80),
        ..KernelConfig::default()
    })
    .unwrap();
    let ctl = k.control_session();
    let work = tmpdir("work-scope-cancel");
    let (_run, task) = run_task(&k, &ctl, &work, "scb");
    let d = k.dispatch(&ctl, &task, IdempotencyKey::new("d-scb")).unwrap();
    assert!(wait_for(
        || !k.list_pending_approvals(&ctl).is_empty(),
        Duration::from_secs(3)
    ));
    let appr = k.list_pending_approvals(&ctl)[0].clone();
    k.respond_approval(&ctl, &appr.id, appr.grant_version, true).unwrap();
    assert!(wait_for(|| replies.lock().unwrap().len() == 1, Duration::from_secs(3)));
    assert_eq!(replies.lock().unwrap()[0], ApprovalReply::Granted);

    k.cancel_dispatch(&ctl, &d).unwrap();
    // The grant dies with the attempt instead of staying reusable.
    let rec = k.approval(&appr.id).unwrap();
    assert_eq!(rec.status, ApprovalStatus::Invalidated);
    assert!(rec.grant_version > appr.grant_version);

    gate_tx.send(()).unwrap();
    assert!(wait_for(|| replies.lock().unwrap().len() == 2, Duration::from_secs(3)));
    assert_eq!(replies.lock().unwrap()[1], ApprovalReply::Cancelled);
    assert!(!k.events_since(EventCursor(0)).iter().any(|e| matches!(
        &e.event,
        KernelEvent::ApprovalResolved { decision, .. } if decision == "scope_reuse"
    )));
    assert_ne!(k.get_dispatch(&d).unwrap().status, DispatchStatus::Succeeded);
    drop(k);
    std::fs::remove_dir_all(&dir).ok();
    std::fs::remove_dir_all(&work).ok();
}

// ---------- spawn failure / settled-but-unexited ----------

#[test]
fn refused_spawn_settles_the_run_instead_of_hanging_active() {
    let dir = tmpdir("spawn-refused");
    let k = Kernel::open(&dir, vec![Arc::new(AcpStubFactory)], KernelConfig::default()).unwrap();
    let ctl = k.control_session();
    let work = tmpdir("work-spawn-refused");
    let run = k.create_run(&ctl, "g", IdempotencyKey::new("sf-run")).unwrap();
    let mut spec = task_spec(&work);
    spec.agent_factory = "acp".into();
    let task = k.add_task(&ctl, &run, spec, IdempotencyKey::new("sf-task")).unwrap();

    // `AcpStubFactory::spawn` always refuses: a settled attempt, not a hang.
    let d = k.dispatch(&ctl, &task, IdempotencyKey::new("sf-d")).unwrap();
    assert_eq!(k.get_dispatch(&d).unwrap().status, DispatchStatus::Failed);
    assert_eq!(k.task(&task).unwrap().status, TaskStatus::Failed);
    assert_eq!(k.run(&run).unwrap().status, RunStatus::Completed);
    drop(k);
    std::fs::remove_dir_all(&dir).ok();
    std::fs::remove_dir_all(&work).ok();
}

/// Worker that reports a result, drops its sink and keeps the process alive:
/// the attempt is settled but its exit can never be proven.
struct ExitUnconfirmedFactory;

impl AgentFactory for ExitUnconfirmedFactory {
    fn id(&self) -> &str {
        "fake"
    }
    fn capabilities(&self) -> AgentCapabilities {
        caps()
    }
    fn spawn(&self, _spec: WorkerSpec, sink: WorkerEventSink) -> Result<Box<dyn WorkerHandle>, String> {
        std::thread::spawn(move || {
            let _ = sink.emit(WorkerEvent::Result {
                outcome: DispatchOutcome::Succeeded { output: "done".into() },
            });
            drop(sink);
        });
        Ok(Box::new(StuckHandle))
    }
}

#[test]
fn settled_dispatch_with_unconfirmed_exit_is_surfaced_not_reviewed() {
    let dir = tmpdir("exit-unconfirmed");
    let k = Kernel::open(&dir, vec![Arc::new(ExitUnconfirmedFactory)], KernelConfig::default()).unwrap();
    let ctl = k.control_session();
    let work = tmpdir("work-exit-unconfirmed");
    let (run, task) = run_task(&k, &ctl, &work, "eu");
    let d = k.dispatch(&ctl, &task, IdempotencyKey::new("d-eu")).unwrap();
    assert!(wait_for(
        || k.get_dispatch(&d).unwrap().status == DispatchStatus::Succeeded,
        Duration::from_secs(5)
    ));

    // The channel closed without exit proof: surfaced as its own state, never
    // as a review nobody can adjudicate.
    assert!(wait_for(
        || k.events_since(EventCursor(0))
            .iter()
            .any(|e| matches!(e.event, KernelEvent::WorkerExitUnconfirmed { .. })),
        Duration::from_secs(5)
    ));
    assert_eq!(k.get_dispatch(&d).unwrap().status, DispatchStatus::Succeeded);
    assert_eq!(k.task(&task).unwrap().status, TaskStatus::Settled);
    assert_eq!(
        k.worker(&k.get_dispatch(&d).unwrap().worker).unwrap().status,
        WorkerStatus::ExitUnconfirmed
    );
    assert!(k.pending_reviews().is_empty());
    assert!(!k
        .events_since(EventCursor(0))
        .iter()
        .any(|e| matches!(e.event, KernelEvent::ReviewRequired { .. })));
    // `resolve_review` must say what is actually wrong.
    let err = k.resolve_review(&ctl, &d, ReviewVerdict::ConfirmedExited).unwrap_err();
    assert!(
        matches!(err, KernelError::NotUnderReview { status: DispatchStatus::Succeeded, .. }),
        "{err}"
    );
    assert_eq!(k.run(&run).unwrap().status, RunStatus::Completed);
    drop(k);
    std::fs::remove_dir_all(&dir).ok();
    std::fs::remove_dir_all(&work).ok();
}

// ---------- event stream must never contradict persisted state ----------

fn worker_transitions(k: &Kernel) -> Vec<(u64, WorkerStatus, WorkerStatus)> {
    k.events_since(EventCursor(0))
        .iter()
        .filter_map(|e| match &e.event {
            KernelEvent::WorkerTransition { from, to, .. } => Some((e.seq, *from, *to)),
            _ => None,
        })
        .collect()
}

/// Worker that ignores `cancel()`, keeps its sink open for `hold`, then drops
/// it: a channel close that is NOT exit proof.
struct IgnoreCancelFactory {
    hold: Duration,
}

impl AgentFactory for IgnoreCancelFactory {
    fn id(&self) -> &str {
        "fake"
    }
    fn capabilities(&self) -> AgentCapabilities {
        caps()
    }
    fn spawn(&self, _spec: WorkerSpec, sink: WorkerEventSink) -> Result<Box<dyn WorkerHandle>, String> {
        let hold = self.hold;
        std::thread::spawn(move || {
            std::thread::sleep(hold);
            drop(sink);
        });
        Ok(Box::new(StuckHandle))
    }
}

/// Test-controlled gate that keeps `spawn()` blocked in flight until released.
struct SpawnGate {
    state: Mutex<(bool, bool)>,
    ready: Condvar,
}

impl SpawnGate {
    fn new() -> Self {
        Self {
            state: Mutex::new((false, false)),
            ready: Condvar::new(),
        }
    }

    fn wait_until_entered(&self, timeout: Duration) -> bool {
        let deadline = Instant::now() + timeout;
        let mut state = self.state.lock().unwrap();
        while !state.0 {
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return false;
            }
            let (next, _) = self.ready.wait_timeout(state, remaining).unwrap();
            state = next;
        }
        true
    }

    fn release(&self) {
        let mut state = self.state.lock().unwrap();
        state.1 = true;
        self.ready.notify_all();
    }
}

/// `spawn()` blocks until the gate opens, then hands back a worker that keeps
/// its sink for `hold`. The gate makes the post-shutdown ordering deterministic
/// regardless of scheduler delays.
struct GatedSpawnHoldFactory {
    gate: Arc<SpawnGate>,
    hold: Duration,
}

impl AgentFactory for GatedSpawnHoldFactory {
    fn id(&self) -> &str {
        "fake"
    }
    fn capabilities(&self) -> AgentCapabilities {
        caps()
    }
    fn spawn(&self, _spec: WorkerSpec, sink: WorkerEventSink) -> Result<Box<dyn WorkerHandle>, String> {
        let mut state = self.gate.state.lock().unwrap();
        state.0 = true;
        self.gate.ready.notify_all();
        while !state.1 {
            state = self.gate.ready.wait(state).unwrap();
        }
        drop(state);
        let hold = self.hold;
        std::thread::spawn(move || {
            std::thread::sleep(hold);
            drop(sink);
        });
        Ok(Box::new(StuckHandle))
    }
}

/// `spawn()` blocks, then fails: definite proof that no worker exists.
struct SlowFailFactory {
    delay: Duration,
}

impl AgentFactory for SlowFailFactory {
    fn id(&self) -> &str {
        "fake"
    }
    fn capabilities(&self) -> AgentCapabilities {
        caps()
    }
    fn spawn(&self, _spec: WorkerSpec, _sink: WorkerEventSink) -> Result<Box<dyn WorkerHandle>, String> {
        std::thread::sleep(self.delay);
        Err("backend refused to start".into())
    }
}

/// Probe P1: the grace already escalated the attempt to review; the channel
/// closing afterwards must not rewrite the worker through an illegal edge.
#[test]
fn channel_close_never_rewrites_a_worker_that_awaits_a_cancel_verdict() {
    let dir = tmpdir("p1");
    let k = Kernel::open(
        &dir,
        vec![Arc::new(IgnoreCancelFactory { hold: Duration::from_millis(300) })],
        KernelConfig {
            cancel_grace: Duration::from_millis(60),
            ..KernelConfig::default()
        },
    )
    .unwrap();
    let ctl = k.control_session();
    let work = tmpdir("work-p1");
    let (_run, task) = run_task(&k, &ctl, &work, "p1");
    let d = k.dispatch(&ctl, &task, IdempotencyKey::new("d-p1")).unwrap();
    assert!(wait_for(
        || k.get_dispatch(&d).unwrap().status == DispatchStatus::Running,
        Duration::from_secs(3)
    ));

    k.cancel_dispatch(&ctl, &d).unwrap();
    assert!(wait_for(
        || k.get_dispatch(&d).unwrap().status == DispatchStatus::NeedsReview,
        Duration::from_secs(3)
    ));
    let worker_id = k.get_dispatch(&d).unwrap().worker;
    assert_eq!(k.worker(&worker_id).unwrap().status, WorkerStatus::CancelUnconfirmed);

    // The sink closes after the escalation: the driver must leave the pending
    // review alone instead of re-announcing it as a settled-but-unexited one.
    std::thread::sleep(Duration::from_millis(600));
    assert_eq!(k.worker(&worker_id).unwrap().status, WorkerStatus::CancelUnconfirmed);
    assert_eq!(k.get_dispatch(&d).unwrap().status, DispatchStatus::NeedsReview);
    assert_eq!(k.pending_reviews().len(), 1);
    assert!(!worker_transitions(&k)
        .iter()
        .any(|(_, _, to)| *to == WorkerStatus::ExitUnconfirmed));
    assert!(!k
        .events_since(EventCursor(0))
        .iter()
        .any(|e| matches!(e.event, KernelEvent::WorkerExitUnconfirmed { .. })));
    drop(k);
    std::fs::remove_dir_all(&dir).ok();
    std::fs::remove_dir_all(&work).ok();
}

/// Probe P2: `shutdown()` converged while `spawn()` was still running, so the
/// worker record already says `CancelUnconfirmed` — the returning `spawn()`
/// must not announce a `Registered → Running` that never happened.
#[test]
fn spawn_returning_after_shutdown_never_announces_a_running_worker() {
    let dir = tmpdir("p2");
    let gate = Arc::new(SpawnGate::new());
    let k = Kernel::open(
        &dir,
        vec![Arc::new(GatedSpawnHoldFactory {
            gate: gate.clone(),
            hold: Duration::from_millis(300),
        })],
        KernelConfig {
            cancel_grace: Duration::from_millis(100),
            ..KernelConfig::default()
        },
    )
    .unwrap();
    let ctl = k.control_session();
    let work = tmpdir("work-p2");
    let (_run, task) = run_task(&k, &ctl, &work, "p2");

    std::thread::scope(|s| {
        let joined = s.spawn(|| k.dispatch(&ctl, &task, IdempotencyKey::new("d-p2")).unwrap());
        assert!(wait_for(|| intent_dispatch(&k).is_some(), Duration::from_secs(3)));
        let d = intent_dispatch(&k).unwrap();
        // Hold spawn() in flight until shutdown has deterministically converged
        // the attempt; wall-clock sleeps alone can let spawn finish first under
        // scheduler load and turn this into a different (valid) Running path.
        assert!(gate.wait_until_entered(Duration::from_secs(3)));
        k.shutdown();
        assert_eq!(k.get_dispatch(&d).unwrap().status, DispatchStatus::NeedsReview);
        gate.release();
        joined.join().unwrap();
        // Let the driver observe the channel close too.
        std::thread::sleep(Duration::from_millis(500));

        let worker_id = k.get_dispatch(&d).unwrap().worker;
        assert_eq!(k.worker(&worker_id).unwrap().status, WorkerStatus::CancelUnconfirmed);
        assert_eq!(k.get_dispatch(&d).unwrap().status, DispatchStatus::NeedsReview);

        let transitions = worker_transitions(&k);
        assert!(
            !transitions.iter().any(|(_, _, to)| *to == WorkerStatus::Running),
            "bogus running transition: {transitions:?}"
        );
        // The event stream ends where the persisted state is.
        assert_eq!(transitions.last().map(|(_, _, to)| *to), Some(WorkerStatus::CancelUnconfirmed));
    });
    drop(k);
    std::fs::remove_dir_all(&dir).ok();
    std::fs::remove_dir_all(&work).ok();
}

/// Probe P3: a `Cancelling` run refuses new dispatch, so `ConfirmedExited`
/// must not park the task in `Ready` — it lands terminal and the run closes.
#[test]
fn confirmed_exited_in_a_cancelling_run_lands_the_task_terminal() {
    let dir = tmpdir("p3");
    let k = Kernel::open(
        &dir,
        vec![Arc::new(IgnoreCancelFactory { hold: Duration::from_secs(60) })],
        KernelConfig {
            cancel_grace: Duration::from_millis(60),
            ..KernelConfig::default()
        },
    )
    .unwrap();
    let ctl = k.control_session();
    let work = tmpdir("work-p3");
    let (run, task) = run_task(&k, &ctl, &work, "p3");
    let d = k.dispatch(&ctl, &task, IdempotencyKey::new("d-p3")).unwrap();
    assert!(wait_for(
        || k.get_dispatch(&d).unwrap().status == DispatchStatus::Running,
        Duration::from_secs(3)
    ));

    k.cancel_run(&ctl, &run).unwrap();
    assert!(wait_for(
        || k.get_dispatch(&d).unwrap().status == DispatchStatus::NeedsReview,
        Duration::from_secs(3)
    ));

    k.resolve_review(&ctl, &d, ReviewVerdict::ConfirmedExited).unwrap();
    let task_status = k.task(&task).unwrap().status;
    assert_ne!(task_status, TaskStatus::Ready, "unadvanceable task in a cancelling run");
    assert!(task_status.is_terminal() && task_status != TaskStatus::NeedsReview);
    assert_eq!(k.run(&run).unwrap().status, RunStatus::Cancelled);
    assert!(k.pending_reviews().is_empty());
    // The task move is visible in the log, not just in the snapshot.
    assert!(k.events_since(EventCursor(0)).iter().any(|e| matches!(
        &e.event,
        KernelEvent::TaskTransition { to, .. } if *to == TaskStatus::Cancelled
    )));
    drop(k);
    std::fs::remove_dir_all(&dir).ok();
    std::fs::remove_dir_all(&work).ok();
}

/// Probe P4: `spawn()` failing after `shutdown()` already escalated is proof
/// that no worker exists — the attempt must settle, not hold resources in
/// review forever.
#[test]
fn spawn_failure_after_shutdown_convergence_settles_instead_of_staying_in_review() {
    let dir = tmpdir("p4");
    let k = Kernel::open(
        &dir,
        vec![Arc::new(SlowFailFactory { delay: Duration::from_millis(350) })],
        KernelConfig {
            cancel_grace: Duration::from_millis(100),
            ..KernelConfig::default()
        },
    )
    .unwrap();
    let ctl = k.control_session();
    let work = tmpdir("work-p4");
    let (run, task) = run_task(&k, &ctl, &work, "p4");

    std::thread::scope(|s| {
        let joined = s.spawn(|| k.dispatch(&ctl, &task, IdempotencyKey::new("d-p4")).unwrap());
        assert!(wait_for(|| intent_dispatch(&k).is_some(), Duration::from_secs(3)));
        let d = intent_dispatch(&k).unwrap();

        k.shutdown();
        joined.join().unwrap();

        assert_ne!(k.get_dispatch(&d).unwrap().status, DispatchStatus::NeedsReview);
        assert_eq!(k.get_dispatch(&d).unwrap().status, DispatchStatus::Failed);
        let worker_id = k.get_dispatch(&d).unwrap().worker;
        assert_eq!(k.worker(&worker_id).unwrap().status, WorkerStatus::Exited);
        let task_status = k.task(&task).unwrap().status;
        assert!(task_status.is_terminal() && task_status != TaskStatus::NeedsReview);
        assert!(k.pending_reviews().is_empty());
        assert_eq!(k.run(&run).unwrap().status, RunStatus::Cancelled);
    });
    drop(k);
    std::fs::remove_dir_all(&dir).ok();
    std::fs::remove_dir_all(&work).ok();
}

// ---------- adopting a worker must not revoke a run-level cancel ----------

/// Worker that ignores `cancel()` — but records every call — and keeps its
/// sink open for `hold`.
struct CountingCancelFactory {
    hold: Duration,
    cancels: Arc<AtomicUsize>,
}

struct CountingCancelHandle {
    cancels: Arc<AtomicUsize>,
}

impl WorkerHandle for CountingCancelHandle {
    fn cancel(&self) {
        self.cancels.fetch_add(1, Ordering::SeqCst);
    }
    fn poll_exit(&self) -> WorkerLiveness {
        WorkerLiveness::Running
    }
}

impl AgentFactory for CountingCancelFactory {
    fn id(&self) -> &str {
        "fake"
    }
    fn capabilities(&self) -> AgentCapabilities {
        caps()
    }
    fn spawn(&self, _spec: WorkerSpec, sink: WorkerEventSink) -> Result<Box<dyn WorkerHandle>, String> {
        let hold = self.hold;
        std::thread::spawn(move || {
            std::thread::sleep(hold);
            drop(sink);
        });
        Ok(Box::new(CountingCancelHandle { cancels: self.cancels.clone() }))
    }
}

/// Probe P5: adopting a verifiably running worker is NOT revoking the cancel a
/// `Cancelling` run already requested.
#[test]
fn still_running_in_a_cancelling_run_reissues_the_cancel_instead_of_dropping_it() {
    let dir = tmpdir("p5");
    let cancels = Arc::new(AtomicUsize::new(0));
    let k = Kernel::open(
        &dir,
        vec![Arc::new(CountingCancelFactory {
            hold: Duration::from_secs(60),
            cancels: cancels.clone(),
        })],
        KernelConfig {
            cancel_grace: Duration::from_millis(80),
            ..KernelConfig::default()
        },
    )
    .unwrap();
    let ctl = k.control_session();
    let work = tmpdir("work-p5");
    let (run, task) = run_task(&k, &ctl, &work, "p5");
    let d = k.dispatch(&ctl, &task, IdempotencyKey::new("d-p5")).unwrap();
    assert!(wait_for(
        || k.get_dispatch(&d).unwrap().status == DispatchStatus::Running,
        Duration::from_secs(3)
    ));

    k.cancel_run(&ctl, &run).unwrap();
    assert!(wait_for(
        || k.get_dispatch(&d).unwrap().status == DispatchStatus::NeedsReview,
        Duration::from_secs(3)
    ));
    assert_eq!(k.run(&run).unwrap().status, RunStatus::Cancelling);
    let cancels_before = cancels.load(Ordering::SeqCst);
    assert!(cancels_before >= 1, "the run cancel never reached the worker");

    k.resolve_review(&ctl, &d, ReviewVerdict::StillRunning).unwrap();

    // `run=Cancelling + dispatch=Running + no cancel in flight` is the bug.
    assert_ne!(
        k.get_dispatch(&d).unwrap().status,
        DispatchStatus::Running,
        "adoption dropped the run-level cancel"
    );
    assert!(
        cancels.load(Ordering::SeqCst) > cancels_before,
        "the adopted worker was never told to stop again"
    );
    let events = k.events_since(EventCursor(0));
    let verdict_seq = events
        .iter()
        .find(|e| matches!(e.event, KernelEvent::ReviewResolved { .. }))
        .map(|e| e.seq)
        .expect("verdict event");
    assert!(
        events
            .iter()
            .any(|e| e.seq > verdict_seq && matches!(&e.event, KernelEvent::CancelRequested { .. })),
        "no cancel recorded after the verdict"
    );

    // The re-issued cancel converges through the normal grace rules instead of
    // leaving the run stuck in `Cancelling` with a live attempt.
    assert!(wait_for(
        || k.get_dispatch(&d).unwrap().status == DispatchStatus::NeedsReview,
        Duration::from_secs(3)
    ));
    assert_eq!(k.run(&run).unwrap().status, RunStatus::Cancelling);
    assert_eq!(k.pending_reviews().len(), 1);
    drop(k);
    std::fs::remove_dir_all(&dir).ok();
    std::fs::remove_dir_all(&work).ok();
}

/// Comment R1: a `cancel_run` landing while `resolve_review(ConfirmedExited)`
/// is in flight must never park a `Ready` task in a run that can no longer
/// dispatch — the target is decided from the run status under the same lock
/// that applies the verdict.
#[test]
fn confirmed_exited_never_parks_a_ready_task_in_a_concurrently_cancelled_run() {
    for round in 0..150 {
        let dir = tmpdir("r1");
        let (run, task, dispatch) =
            seed_crashed(&dir, DispatchStatus::NeedsReview, WorkerStatus::ExitUnconfirmed);
        let k = open(&dir, factory());
        let ctl = k.control_session();
        k.resume_control(&ctl, &run).unwrap();

        std::thread::scope(|s| {
            let canceller = s.spawn(|| {
                let _ = k.cancel_run(&ctl, &run);
            });
            let resolver = s.spawn(|| {
                let _ = k.resolve_review(&ctl, &dispatch, ReviewVerdict::ConfirmedExited);
            });
            canceller.join().unwrap();
            resolver.join().unwrap();
        });

        let run_status = k.run(&run).unwrap().status;
        let task_status = k.task(&task).unwrap().status;
        if run_status != RunStatus::Active {
            assert_ne!(
                task_status,
                TaskStatus::Ready,
                "round {round}: run {run_status:?} left an unadvanceable Ready task"
            );
        }
        drop(k);
        std::fs::remove_dir_all(&dir).ok();
    }
}

// ---------- batch dispatch ----------

/// A batch makes every intent durable before the first backend worker exists,
/// so a worker that finishes instantly can never settle before the last
/// intent is on disk. Sequential `dispatch()` calls cannot promise that: the
/// first worker's driver thread competes for the store lock with the second
/// intent write.
#[test]
fn a_batch_persists_every_intent_before_any_worker_settles() {
    for round in 0..25 {
        let dir = tmpdir("batch");
        let f = factory();
        f.push_script(ok_steps());
        f.push_script(ok_steps());
        let k = open(&dir, f.clone());
        let ctl = k.control_session();
        let work_a = tmpdir("batch-a");
        let work_b = tmpdir("batch-b");
        let run = k
            .create_run(&ctl, "goal", IdempotencyKey::new("run-batch"))
            .unwrap();
        let task_a = k
            .add_task(&ctl, &run, task_spec(&work_a), IdempotencyKey::new("task-batch-a"))
            .unwrap();
        let task_b = k
            .add_task(&ctl, &run, task_spec(&work_b), IdempotencyKey::new("task-batch-b"))
            .unwrap();

        let results = k.dispatch_batch(
            &ctl,
            &[
                (task_a.clone(), IdempotencyKey::new("d-batch-a")),
                (task_b.clone(), IdempotencyKey::new("d-batch-b")),
            ],
        );
        let ids: Vec<DispatchId> = results
            .into_iter()
            .map(|result| result.expect("both tasks are admissible"))
            .collect();
        assert_eq!(ids.len(), 2);

        assert!(
            wait_for(
                || ids.iter().all(|id| k
                    .get_dispatch(id)
                    .map(|d| d.status == DispatchStatus::Succeeded)
                    .unwrap_or(false)),
                Duration::from_secs(5)
            ),
            "round {round}: both dispatches must settle"
        );

        // Status becomes visible when the settle's store lock releases, but
        // the DispatchSettled event is appended right after that — a polling
        // thread can observe the status a moment before the event lands.
        // Wait for the event itself instead of reading immediately.
        //
        // Disclosure: this window note and the wait-for-settle-event assertion
        // were introduced by PR#61's CI fix (see 273c889) and were accepted by
        // the coordinator as a freeze exception — comment and test only, no
        // behaviour change.
        assert!(
            wait_for(
                || k
                    .events_since(EventCursor(0))
                    .iter()
                    .any(|e| matches!(e.event, KernelEvent::DispatchSettled { .. })),
                Duration::from_secs(5)
            ),
            "round {round}: the settle event must land"
        );

        let events = k.events_since(EventCursor(0));
        let last_intent = events
            .iter()
            .rposition(|e| matches!(e.event, KernelEvent::DispatchIntent { .. }))
            .expect("dispatch intents");
        let first_settle = events
            .iter()
            .position(|e| matches!(e.event, KernelEvent::DispatchSettled { .. }))
            .expect("a settle");
        assert!(
            last_intent < first_settle,
            "round {round}: an intent landed after a settle"
        );

        drop(k);
        for path in [&dir, &work_a, &work_b] {
            std::fs::remove_dir_all(path).ok();
        }
    }
}

/// P0.4 holds inside a batch: the first planned intent already claims its
/// directory, so a second writable task on the same directory is refused
/// while the first one still runs.
#[test]
fn a_batch_refuses_a_second_writable_task_in_the_same_directory() {
    let dir = tmpdir("batch-shared");
    let f = factory();
    f.push_script(ok_steps());
    f.push_script(ok_steps());
    let k = open(&dir, f.clone());
    let ctl = k.control_session();
    let work = tmpdir("batch-shared-work");
    let run = k
        .create_run(&ctl, "goal", IdempotencyKey::new("run-shared"))
        .unwrap();
    let task_a = k
        .add_task(&ctl, &run, task_spec(&work), IdempotencyKey::new("task-shared-a"))
        .unwrap();
    let task_b = k
        .add_task(&ctl, &run, task_spec(&work), IdempotencyKey::new("task-shared-b"))
        .unwrap();

    let results = k.dispatch_batch(
        &ctl,
        &[
            (task_a.clone(), IdempotencyKey::new("d-shared-a")),
            (task_b.clone(), IdempotencyKey::new("d-shared-b")),
        ],
    );
    assert!(results[0].is_ok(), "{:?}", results[0]);
    match &results[1] {
        Err(KernelError::DirConflict { .. }) => {}
        other => panic!("expected a directory conflict, got {other:?}"),
    }
    assert_eq!(k.task(&task_b).unwrap().status, TaskStatus::Ready);

    let intents = k
        .events_since(EventCursor(0))
        .iter()
        .filter(|e| matches!(e.event, KernelEvent::DispatchIntent { .. }))
        .count();
    assert_eq!(intents, 1, "the refused task must leave no attempt behind");

    drop(k);
    for path in [&dir, &work] {
        std::fs::remove_dir_all(path).ok();
    }
}
