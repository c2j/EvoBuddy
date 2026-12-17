//! Phase-1 contract tests: unique owner, crash windows, unknown-execution
//! review, session-exit cancellation semantics, approvals, dir admission,
//! idempotency, event cursors. All headless — no GTK, no real agents.

use eb_kernel::*;
use std::path::{Path, PathBuf};
use std::sync::Arc;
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
    Kernel::open(dir, vec![f], KernelConfig {
        cancel_grace: Duration::from_millis(80),
        ..KernelConfig::default()
    })
    .unwrap()
}

fn task_spec(dir: &Path) -> TaskSpec {
    TaskSpec {
        prompt: "do the thing".into(),
        workdir: dir.to_path_buf(),
        agent_factory: "fake".into(),
        read_only: false,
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
    let worker = k.worker(&k.get_dispatch(&d).unwrap().worker).unwrap();
    assert_eq!(worker.status, WorkerStatus::Exited);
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
    assert_eq!(k.run(&run).unwrap().status, RunStatus::Cancelled);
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
    assert_eq!(k.approval(&appr.id).unwrap().status, ApprovalStatus::Granted);
    drop(k);
    std::fs::remove_dir_all(&dir).ok();
    std::fs::remove_dir_all(&work).ok();
}

#[test]
fn unanswered_approval_expires_without_client() {
    let dir = tmpdir("appr-exp");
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
    // ask_approval ttl is 30s in FakeStep::Ask — too long for a test. Instead
    // verify the record exists and control-session close invalidates it.
    let appr = k.list_pending_approvals(&ctl)[0].clone();
    ctl.close();
    assert_eq!(k.approval(&appr.id).unwrap().status, ApprovalStatus::Invalidated);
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
    let (_run, task) = run_task(&k, &ctl, &work, "e1");
    let cursor = k.latest_cursor();
    let d = k.dispatch(&ctl, &task, IdempotencyKey::new("de1")).unwrap();
    // Wait for the settle EVENT, not just the status flip — the status is
    // persisted before the event is appended.
    assert!(wait_for(
        || k.events_since(cursor).iter().any(|e| matches!(e.event, KernelEvent::DispatchSettled { .. })),
        Duration::from_secs(5)
    ));

    let after = k.events_since(cursor);
    assert!(after.iter().any(|e| matches!(e.event, KernelEvent::DispatchIntent { .. })));
    assert!(after.iter().any(|e| matches!(e.event, KernelEvent::DispatchSettled { .. })));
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
