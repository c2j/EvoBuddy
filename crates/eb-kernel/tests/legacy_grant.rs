//! P0.3 migration semantics: a legacy `AllowPlan` approval becomes a question,
//! never a grant. History may bound what the re-confirmation asks for; it can
//! never authorize anything by itself and never widen what was recorded.

use eb_kernel::*;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

fn tmpdir(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "eb-kernel-grant-{tag}-{}-{}",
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

fn open(dir: &Path) -> (Kernel, Arc<FakeFactory>) {
    let f = Arc::new(FakeFactory::new(caps()));
    let kernel = Kernel::open(
        dir,
        vec![f.clone()],
        KernelConfig { cancel_grace: Duration::from_millis(80), ..KernelConfig::default() },
    )
    .unwrap();
    (kernel, f)
}

fn task_spec(dir: &Path, grant: Option<LegacyGrantId>) -> TaskSpec {
    TaskSpec {
        prompt: "do the thing".into(),
        workdir: dir.to_path_buf(),
        agent_factory: "fake".into(),
        read_only: false,
        requires_approval: true,
        legacy_grant: grant,
        meta: serde_json::Value::Null,
    }
}

fn legacy(workspace: &Path, explicit: Option<ApprovalScope>) -> LegacyPlanGrant {
    LegacyPlanGrant {
        plan_id: "plan-42".into(),
        workspace: workspace.to_path_buf(),
        approved_at_ms: 1_700_000_000_000,
        explicit_scope: explicit,
    }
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

fn ok_steps() -> Vec<FakeStep> {
    vec![FakeStep::Emit(vec![
        WorkerEvent::Result { outcome: DispatchOutcome::Succeeded { output: "done".into() } },
        WorkerEvent::Exited { code: Some(0) },
    ])]
}

fn baseline(workspace: &Path) -> ApprovalScope {
    ApprovalScope {
        tool_class: "*".into(),
        path_prefix: Some(workspace.to_path_buf()),
        description: "re-confirmed".into(),
    }
}

// ---------- migration never authorizes ----------

#[test]
fn a_migrated_plan_grant_authorizes_nothing_until_it_is_reconfirmed() {
    let data = tmpdir("unconfirmed-data");
    let work = tmpdir("unconfirmed-work");
    let (k, _f) = open(&data);
    let ctl = k.control_session();

    let grant = k
        .migrate_legacy_plan_grant(&ctl, legacy(&work, None), IdempotencyKey::new("migrate-1"))
        .unwrap();
    let record = k.legacy_grant(&grant).unwrap();
    assert_eq!(record.status, LegacyGrantStatus::ScopeUnconfirmed);
    assert!(record.confirmed_scope.is_none());
    // The question is the widest thing history recorded, and nothing more.
    assert_eq!(record.baseline_scope.tool_class, "*");

    let run = k.create_run(&ctl, "goal", IdempotencyKey::new("run-1")).unwrap();
    let task = k
        .add_task(&ctl, &run, task_spec(&work, Some(grant.clone())), IdempotencyKey::new("task-1"))
        .unwrap();

    // No authorization exists, so no attempt may start — and nothing is
    // persisted: a refused dispatch leaves no half-attempt behind.
    match k.dispatch(&ctl, &task, IdempotencyKey::new("d-1")) {
        Err(KernelError::LegacyGrantUnconfirmed { grant: g }) => assert_eq!(g, grant),
        other => panic!("expected LegacyGrantUnconfirmed, got {other:?}"),
    }
    assert!(k.list_pending_approvals(&k.observer_session()).is_empty());
    assert!(k.pending_reviews().is_empty());
    assert_eq!(k.task(&task).unwrap().status, TaskStatus::Ready);
    assert_eq!(k.legacy_grant(&grant).unwrap().status, LegacyGrantStatus::ScopeUnconfirmed);

    drop(ctl);
    k.shutdown();
    std::fs::remove_dir_all(&data).ok();
    std::fs::remove_dir_all(&work).ok();
}

#[test]
fn history_alone_never_produces_a_granted_approval() {
    let data = tmpdir("no-grant-data");
    let work = tmpdir("no-grant-work");
    let (k, _f) = open(&data);
    let ctl = k.control_session();
    let obs = k.observer_session();

    let grant = k
        .migrate_legacy_plan_grant(&ctl, legacy(&work, None), IdempotencyKey::new("migrate-1"))
        .unwrap();
    // Migrating is not answering: nothing became answerable, nothing granted.
    assert!(k.list_pending_approvals(&obs).is_empty());
    let events = k.events_since(EventCursor(0));
    assert!(events
        .iter()
        .any(|e| matches!(&e.event, KernelEvent::LegacyGrantMigrated { grant: g, .. } if *g == grant)));
    assert!(!events
        .iter()
        .any(|e| matches!(&e.event, KernelEvent::ApprovalResolved { .. })));

    drop(ctl);
    k.shutdown();
    std::fs::remove_dir_all(&data).ok();
    std::fs::remove_dir_all(&work).ok();
}

// ---------- re-confirmation ----------

#[test]
fn a_reconfirmed_scope_authorizes_exactly_one_dispatch() {
    let data = tmpdir("oneshot-data");
    let work = tmpdir("oneshot-work");
    let (k, f) = open(&data);
    let ctl = k.control_session();
    f.push_script(ok_steps());

    let grant = k
        .migrate_legacy_plan_grant(&ctl, legacy(&work, None), IdempotencyKey::new("migrate-1"))
        .unwrap();
    k.confirm_legacy_grant_scope(&ctl, &grant, 1, baseline(&work)).unwrap();
    assert_eq!(k.legacy_grant(&grant).unwrap().status, LegacyGrantStatus::Confirmed);

    let run = k.create_run(&ctl, "goal", IdempotencyKey::new("run-1")).unwrap();
    let task = k
        .add_task(&ctl, &run, task_spec(&work, Some(grant.clone())), IdempotencyKey::new("task-1"))
        .unwrap();
    let dispatch = k.dispatch(&ctl, &task, IdempotencyKey::new("d-1")).unwrap();

    let record = k.legacy_grant(&grant).unwrap();
    assert_eq!(record.status, LegacyGrantStatus::Consumed);
    assert_eq!(record.consumed_by, Some(dispatch.clone()));

    // The confirmation became this attempt's authorization — bound to it, not
    // to the plan — and the spending is audited.
    let spent_by = k
        .events_since(EventCursor(0))
        .into_iter()
        .find_map(|e| match e.event {
            KernelEvent::LegacyGrantConsumed { grant: g, dispatch: d } if g == grant => Some(d),
            _ => None,
        })
        .expect("consumption is audited");
    assert_eq!(spent_by, dispatch);

    // A second attempt may not spend the same one-shot confirmation.
    let run2 = k.create_run(&ctl, "goal-2", IdempotencyKey::new("run-2")).unwrap();
    let task2 = k
        .add_task(&ctl, &run2, task_spec(&work, Some(grant.clone())), IdempotencyKey::new("task-2"))
        .unwrap();
    match k.dispatch(&ctl, &task2, IdempotencyKey::new("d-2")) {
        Err(KernelError::LegacyGrantState { grant: g, status }) => {
            assert_eq!(g, grant);
            assert_eq!(status, LegacyGrantStatus::Consumed);
        }
        other => panic!("expected LegacyGrantState(Consumed), got {other:?}"),
    }

    drop(ctl);
    k.shutdown();
    std::fs::remove_dir_all(&data).ok();
    std::fs::remove_dir_all(&work).ok();
}

#[test]
fn the_reconfirmed_scope_answers_asks_inside_it_and_leaves_the_rest_pending() {
    let data = tmpdir("reuse-data");
    let work = tmpdir("reuse-work");
    let (k, f) = open(&data);
    let ctl = k.control_session();
    let obs = k.observer_session();

    let grant = k
        .migrate_legacy_plan_grant(&ctl, legacy(&work, None), IdempotencyKey::new("migrate-1"))
        .unwrap();
    k.confirm_legacy_grant_scope(&ctl, &grant, 1, baseline(&work)).unwrap();

    // Inside the confirmed scope: answered by reuse, no new pending record.
    // Outside it (another directory): a fresh approval the user must answer.
    f.push_script(vec![
        FakeStep::Ask(ApprovalScope {
            tool_class: "fs.write".into(),
            path_prefix: Some(work.join("inside")),
            description: "inside".into(),
        }),
        FakeStep::Ask(ApprovalScope {
            tool_class: "fs.write".into(),
            path_prefix: Some(std::env::temp_dir().join("elsewhere")),
            description: "outside".into(),
        }),
        FakeStep::Emit(vec![WorkerEvent::Result {
            outcome: DispatchOutcome::Succeeded { output: "done".into() },
        }]),
    ]);

    let run = k.create_run(&ctl, "goal", IdempotencyKey::new("run-1")).unwrap();
    let task = k
        .add_task(&ctl, &run, task_spec(&work, Some(grant.clone())), IdempotencyKey::new("task-1"))
        .unwrap();
    let dispatch = k.dispatch(&ctl, &task, IdempotencyKey::new("d-1")).unwrap();

    assert!(
        wait_for(|| !k.list_pending_approvals(&obs).is_empty(), Duration::from_secs(5)),
        "the out-of-scope ask must become a pending approval"
    );
    let pending = k.list_pending_approvals(&obs);
    assert_eq!(pending.len(), 1);
    assert_eq!(pending[0].dispatch, dispatch);
    assert_eq!(pending[0].scope.description, "outside");

    let reuse = k.events_since(EventCursor(0)).into_iter().any(|e| {
        matches!(&e.event, KernelEvent::ApprovalResolved { decision, .. } if decision == "scope_reuse")
    });
    assert!(reuse, "the in-scope ask is answered by the confirmed scope");

    // The pending one is answerable like any other approval; denying it lets
    // the worker finish.
    k.respond_approval(&obs, &pending[0].id, pending[0].grant_version, false).unwrap();
    assert!(wait_for(
        || k.get_dispatch(&dispatch).map(|d| d.status.is_terminal()).unwrap_or(false),
        Duration::from_secs(5)
    ));

    drop(ctl);
    k.shutdown();
    std::fs::remove_dir_all(&data).ok();
    std::fs::remove_dir_all(&work).ok();
}

// ---------- no widening ----------

#[test]
fn a_reconfirmation_may_narrow_history_but_never_widen_it() {
    let data = tmpdir("widen-data");
    let work = tmpdir("widen-work");
    let (k, _f) = open(&data);
    let ctl = k.control_session();

    let recorded = ApprovalScope {
        tool_class: "fs.write".into(),
        path_prefix: Some(work.join("sub")),
        description: "recorded".into(),
    };
    let grant = k
        .migrate_legacy_plan_grant(
            &ctl,
            legacy(&work, Some(recorded.clone())),
            IdempotencyKey::new("migrate-1"),
        )
        .unwrap();
    // The migrated baseline is exactly what history recorded — not the
    // workspace wildcard the scopeless path asks for.
    let record = k.legacy_grant(&grant).unwrap();
    assert_eq!(record.baseline_scope.tool_class, "fs.write");

    let wider = ApprovalScope { tool_class: "*".into(), ..recorded.clone() };
    match k.confirm_legacy_grant_scope(&ctl, &grant, 1, wider) {
        Err(KernelError::LegacyGrantWidensScope { grant: g, .. }) => assert_eq!(g, grant),
        other => panic!("expected LegacyGrantWidensScope, got {other:?}"),
    }
    let other_class = ApprovalScope { tool_class: "terminal.exec".into(), ..recorded.clone() };
    assert!(matches!(
        k.confirm_legacy_grant_scope(&ctl, &grant, 1, other_class),
        Err(KernelError::LegacyGrantWidensScope { .. })
    ));
    let unconstrained = ApprovalScope { path_prefix: None, ..recorded.clone() };
    assert!(matches!(
        k.confirm_legacy_grant_scope(&ctl, &grant, 1, unconstrained),
        Err(KernelError::LegacyGrantWidensScope { .. })
    ));
    // A refused answer leaves the grant exactly as it was: still a question.
    assert_eq!(k.legacy_grant(&grant).unwrap().status, LegacyGrantStatus::ScopeUnconfirmed);

    // Narrower than the record is fine.
    let narrower = ApprovalScope {
        tool_class: "fs.write".into(),
        path_prefix: Some(work.join("sub").join("deeper")),
        description: "narrowed".into(),
    };
    k.confirm_legacy_grant_scope(&ctl, &grant, 1, narrower.clone()).unwrap();
    assert_eq!(k.legacy_grant(&grant).unwrap().confirmed_scope, Some(narrower));

    drop(ctl);
    k.shutdown();
    std::fs::remove_dir_all(&data).ok();
    std::fs::remove_dir_all(&work).ok();
}

#[test]
fn a_task_outside_the_confirmed_scope_cannot_be_dispatched() {
    let data = tmpdir("outside-data");
    let work = tmpdir("outside-work");
    let other = tmpdir("outside-other");
    let (k, _f) = open(&data);
    let ctl = k.control_session();

    let grant = k
        .migrate_legacy_plan_grant(&ctl, legacy(&work, None), IdempotencyKey::new("migrate-1"))
        .unwrap();
    k.confirm_legacy_grant_scope(&ctl, &grant, 1, baseline(&work)).unwrap();

    let run = k.create_run(&ctl, "goal", IdempotencyKey::new("run-1")).unwrap();
    let task = k
        .add_task(&ctl, &run, task_spec(&other, Some(grant.clone())), IdempotencyKey::new("task-1"))
        .unwrap();
    match k.dispatch(&ctl, &task, IdempotencyKey::new("d-1")) {
        Err(KernelError::LegacyGrantWidensScope { grant: g, .. }) => assert_eq!(g, grant),
        other => panic!("expected LegacyGrantWidensScope, got {other:?}"),
    }
    // The confirmation was not spent by a refused dispatch.
    assert_eq!(k.legacy_grant(&grant).unwrap().status, LegacyGrantStatus::Confirmed);

    drop(ctl);
    k.shutdown();
    std::fs::remove_dir_all(&data).ok();
    std::fs::remove_dir_all(&work).ok();
    std::fs::remove_dir_all(&other).ok();
}

// ---------- versions, revocation, idempotency, session kinds ----------

#[test]
fn a_revoked_grant_rejects_a_late_confirmation() {
    let data = tmpdir("revoke-data");
    let work = tmpdir("revoke-work");
    let (k, _f) = open(&data);
    let ctl = k.control_session();

    let grant = k
        .migrate_legacy_plan_grant(&ctl, legacy(&work, None), IdempotencyKey::new("migrate-1"))
        .unwrap();
    k.revoke_legacy_grant(&ctl, &grant, "user refused the old plan").unwrap();
    assert_eq!(k.legacy_grant(&grant).unwrap().grant_version, 2);

    match k.confirm_legacy_grant_scope(&ctl, &grant, 1, baseline(&work)) {
        Err(KernelError::LegacyGrantStale { expected, got, .. }) => {
            assert_eq!((expected, got), (2, 1));
        }
        other => panic!("expected LegacyGrantStale, got {other:?}"),
    }
    // Even the current version cannot resurrect a refused grant.
    match k.confirm_legacy_grant_scope(&ctl, &grant, 2, baseline(&work)) {
        Err(KernelError::LegacyGrantState { status, .. }) => {
            assert_eq!(status, LegacyGrantStatus::Rejected)
        }
        other => panic!("expected LegacyGrantState(Rejected), got {other:?}"),
    }
    // Revoking twice is idempotent and does not bump the version again.
    k.revoke_legacy_grant(&ctl, &grant, "again").unwrap();
    assert_eq!(k.legacy_grant(&grant).unwrap().grant_version, 2);

    drop(ctl);
    k.shutdown();
    std::fs::remove_dir_all(&data).ok();
    std::fs::remove_dir_all(&work).ok();
}

#[test]
fn migration_replays_on_its_key_and_conflicts_across_plans() {
    let data = tmpdir("idem-data");
    let work = tmpdir("idem-work");
    let (k, _f) = open(&data);
    let ctl = k.control_session();

    let key = IdempotencyKey::new("migrate-1");
    let first = k.migrate_legacy_plan_grant(&ctl, legacy(&work, None), key.clone()).unwrap();
    let replay = k.migrate_legacy_plan_grant(&ctl, legacy(&work, None), key.clone()).unwrap();
    assert_eq!(first, replay, "a retried migration must not create a second record");

    let mut other_plan = legacy(&work, None);
    other_plan.plan_id = "plan-99".into();
    match k.migrate_legacy_plan_grant(&ctl, other_plan, key) {
        Err(KernelError::IdempotencyConflict { .. }) => {}
        other => panic!("expected IdempotencyConflict, got {other:?}"),
    }
    assert_eq!(k.list_legacy_grants().len(), 1);

    drop(ctl);
    k.shutdown();
    std::fs::remove_dir_all(&data).ok();
    std::fs::remove_dir_all(&work).ok();
}

#[test]
fn an_observer_may_answer_a_migration_but_may_not_start_one() {
    let data = tmpdir("session-data");
    let work = tmpdir("session-work");
    let (k, _f) = open(&data);
    let ctl = k.control_session();
    let obs = k.observer_session();

    match k.migrate_legacy_plan_grant(&obs, legacy(&work, None), IdempotencyKey::new("migrate-1")) {
        Err(KernelError::NeedsControl(_)) => {}
        other => panic!("expected NeedsControl, got {other:?}"),
    }
    let grant = k
        .migrate_legacy_plan_grant(&ctl, legacy(&work, None), IdempotencyKey::new("migrate-2"))
        .unwrap();
    // Answering is an approval answer: any live session may give it.
    k.confirm_legacy_grant_scope(&obs, &grant, 1, baseline(&work)).unwrap();
    assert_eq!(k.legacy_grant(&grant).unwrap().status, LegacyGrantStatus::Confirmed);
    // Revoking is a control action.
    assert!(matches!(
        k.revoke_legacy_grant(&obs, &grant, "nope"),
        Err(KernelError::NeedsControl(_))
    ));

    drop(ctl);
    drop(obs);
    k.shutdown();
    std::fs::remove_dir_all(&data).ok();
    std::fs::remove_dir_all(&work).ok();
}

#[test]
fn a_migrated_grant_survives_a_restart_as_a_question() {
    let data = tmpdir("restart-data");
    let work = tmpdir("restart-work");
    let grant;
    {
        let (k, _f) = open(&data);
        let ctl = k.control_session();
        grant = k
            .migrate_legacy_plan_grant(&ctl, legacy(&work, None), IdempotencyKey::new("migrate-1"))
            .unwrap();
        drop(ctl);
        k.shutdown();
    }
    let (k, _f) = open(&data);
    let record = k.legacy_grant(&grant).expect("the migrated question is durable");
    assert_eq!(record.status, LegacyGrantStatus::ScopeUnconfirmed);
    assert_eq!(record.plan_id, "plan-42");
    assert!(record.confirmed_scope.is_none());
    k.shutdown();
    std::fs::remove_dir_all(&data).ok();
    std::fs::remove_dir_all(&work).ok();
}
