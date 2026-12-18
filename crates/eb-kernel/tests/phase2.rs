//! Phase-2 contract tests (FEAT#55 P2): persistent mailbox, questions and
//! answers, concurrency quota with an explicit queue rule, dependency
//! scheduling, and cross-entry audit. Headless — no GTK, no real agents.

use eb_kernel::*;
use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

fn tmpdir(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "eb-kernel-p2-{tag}-{}-{}",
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

fn config() -> KernelConfig {
    KernelConfig {
        cancel_grace: Duration::from_millis(80),
        ..KernelConfig::default()
    }
}

fn open(dir: &Path, f: Arc<FakeFactory>) -> Kernel {
    Kernel::open(dir, vec![f], config()).unwrap()
}

fn open_with(dir: &Path, f: Arc<FakeFactory>, config: KernelConfig, limits: ConcurrencyLimits) -> Kernel {
    Kernel::open_with_limits(dir, vec![f], config, limits).unwrap()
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

fn ok_steps_with(output: &str) -> Vec<FakeStep> {
    vec![FakeStep::Emit(vec![
        WorkerEvent::Result {
            outcome: DispatchOutcome::Succeeded { output: output.into() },
        },
        WorkerEvent::Exited { code: Some(0) },
    ])]
}

/// A worker that stays alive until cancelled, then proves its exit.
fn long_running() -> Vec<FakeStep> {
    vec![FakeStep::WaitThen {
        ms: 60_000,
        on_done: vec![WorkerEvent::Exited { code: Some(0) }],
    }]
}

/// A worker that stays alive and never proves its exit, even after a cancel.
fn unconfirmable() -> Vec<FakeStep> {
    vec![FakeStep::WaitThen { ms: 60_000, on_done: vec![] }]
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

fn has_event(k: &Kernel, pred: impl Fn(&KernelEvent) -> bool) -> bool {
    k.events_since(EventCursor(0)).iter().any(|e| pred(&e.event))
}

/// A backend that cannot take follow-up messages: the default
/// `WorkerHandle::deliver_message` refusal.
struct DeafFactory;

struct DeafHandle;

impl WorkerHandle for DeafHandle {
    fn cancel(&self) {}
}

impl AgentFactory for DeafFactory {
    fn id(&self) -> &str {
        "deaf"
    }
    fn capabilities(&self) -> AgentCapabilities {
        caps()
    }
    fn spawn(&self, _spec: WorkerSpec, sink: WorkerEventSink) -> Result<Box<dyn WorkerHandle>, String> {
        std::thread::spawn(move || {
            let _ = sink.emit(WorkerEvent::Status("up".into()));
            std::thread::sleep(Duration::from_secs(5));
        });
        Ok(Box::new(DeafHandle))
    }
}

fn deaf_spec(dir: &Path) -> TaskSpec {
    TaskSpec {
        agent_factory: "deaf".into(),
        ..task_spec(dir)
    }
}

// ---------- mailbox ----------

#[test]
fn an_instruction_reaches_a_live_attempt_and_its_four_acks_stay_separate() {
    let dir = tmpdir("mb-acks");
    let f = factory();
    // The worker records the delivery but does not acknowledge handling, so
    // every ack below is the coordinator's own.
    f.set_auto_ack(false);
    f.push_script(long_running());
    let k = open(&dir, f.clone());
    let ctl = k.control_session();
    let work = tmpdir("work-mb-acks");
    let (run, task) = run_task(&k, &ctl, &work, "mb1");
    let d = k.dispatch(&ctl, &task, IdempotencyKey::new("d-mb1")).unwrap();
    assert!(wait_for(
        || k.get_dispatch(&d).unwrap().status == DispatchStatus::Running,
        Duration::from_secs(3)
    ));

    let id = k
        .send_message(
            &ctl,
            MessageDraft::to_dispatch(&run, &d, MessageKind::Instruction, "also update the README"),
            IdempotencyKey::new("m-mb1"),
        )
        .unwrap();
    let m = k.message(&id).unwrap();
    assert_eq!(m.state, MessageState::Queued);
    assert_eq!(m.sender.role, SenderRole::Coordinator);
    assert_eq!(m.sender.session.as_ref(), Some(&ctl.id));
    assert_eq!(m.dispatch.as_ref(), Some(&d));
    assert!(m.delivered_at_ms.is_none() && m.read_at_ms.is_none());
    assert!(m.handled_at_ms.is_none() && m.settled_at_ms.is_none());

    let delivered = k
        .deliver_messages(&ctl, Recipient::Dispatch { dispatch: d.clone() }, 10)
        .unwrap();
    assert_eq!(delivered.len(), 1);
    let m = k.message(&id).unwrap();
    assert_eq!(m.state, MessageState::Delivered);
    assert!(m.delivered_at_ms.is_some());
    assert!(m.read_at_ms.is_none(), "delivery is not a read");
    assert_eq!(f.deliveries().len(), 1);
    assert_eq!(f.deliveries()[0].body, "also update the README");

    // At-least-once: an unacknowledged message is handed out again.
    let again = k
        .deliver_messages(&ctl, Recipient::Dispatch { dispatch: d.clone() }, 10)
        .unwrap();
    assert_eq!(again.len(), 1);
    assert_eq!(k.message(&id).unwrap().delivery_attempts, 2);

    assert_eq!(k.ack_read(&ctl, &[id.clone()]).unwrap(), 1);
    let m = k.message(&id).unwrap();
    assert_eq!(m.state, MessageState::Read);
    assert!(m.read_at_ms.is_some() && m.handled_at_ms.is_none());

    k.mark_handled(&ctl, &id).unwrap();
    k.mark_handled(&ctl, &id).unwrap(); // idempotent
    let m = k.message(&id).unwrap();
    assert_eq!(m.state, MessageState::Handled);
    assert!(m.handled_at_ms.is_some() && m.settled_at_ms.is_none());

    // A handled message is deduped by its durable record: no redelivery.
    assert!(k
        .deliver_messages(&ctl, Recipient::Dispatch { dispatch: d.clone() }, 10)
        .unwrap()
        .is_empty());

    k.settle_message(&ctl, &id).unwrap();
    k.settle_message(&ctl, &id).unwrap(); // idempotent
    let m = k.message(&id).unwrap();
    assert_eq!(m.state, MessageState::Settled);
    assert!(m.settled_at_ms.is_some());

    // Each ack is its own event.
    assert!(has_event(&k, |e| matches!(
        e,
        KernelEvent::MessageQueued { message, run: r, kind: MessageKind::Instruction, recipient }
            if *message == id && *r == run && recipient == &format!("dispatch {d}")
    )));
    assert!(has_event(&k, |e| matches!(e, KernelEvent::MessageDelivered { message, .. } if *message == id)));
    assert!(has_event(&k, |e| matches!(e, KernelEvent::MessageRead { message } if *message == id)));
    assert!(has_event(&k, |e| matches!(e, KernelEvent::MessageHandled { message } if *message == id)));
    assert!(has_event(&k, |e| matches!(e, KernelEvent::MessageSettled { message } if *message == id)));

    drop(k);
    std::fs::remove_dir_all(&dir).ok();
    std::fs::remove_dir_all(&work).ok();
}

#[test]
fn a_worker_acknowledges_handling_and_the_kernel_records_it() {
    let dir = tmpdir("mb-worker-ack");
    let f = factory();
    f.push_script(long_running());
    let k = open(&dir, f.clone());
    let ctl = k.control_session();
    let work = tmpdir("work-mb-worker-ack");
    let (run, task) = run_task(&k, &ctl, &work, "mb2");
    let d = k.dispatch(&ctl, &task, IdempotencyKey::new("d-mb2")).unwrap();
    assert!(wait_for(
        || k.get_dispatch(&d).unwrap().status == DispatchStatus::Running,
        Duration::from_secs(3)
    ));

    let id = k
        .send_message(
            &ctl,
            MessageDraft::to_dispatch(&run, &d, MessageKind::Instruction, "keep going"),
            IdempotencyKey::new("m-mb2"),
        )
        .unwrap();
    k.deliver_messages(&ctl, Recipient::Dispatch { dispatch: d.clone() }, 10)
        .unwrap();
    assert!(wait_for(
        || k.message(&id).unwrap().state == MessageState::Handled,
        Duration::from_secs(3)
    ));
    assert!(k.message(&id).unwrap().handled_at_ms.is_some());
    assert_eq!(f.deliveries().len(), 1);

    drop(k);
    std::fs::remove_dir_all(&dir).ok();
    std::fs::remove_dir_all(&work).ok();
}

#[test]
fn a_repeated_send_key_replays_and_a_different_body_conflicts() {
    let dir = tmpdir("mb-dup");
    let f = factory();
    f.push_script(long_running());
    let k = open(&dir, f);
    let ctl = k.control_session();
    let work = tmpdir("work-mb-dup");
    let (run, task) = run_task(&k, &ctl, &work, "mb3");
    let d = k.dispatch(&ctl, &task, IdempotencyKey::new("d-mb3")).unwrap();
    assert!(wait_for(
        || k.get_dispatch(&d).unwrap().status == DispatchStatus::Running,
        Duration::from_secs(3)
    ));

    let draft = MessageDraft::to_dispatch(&run, &d, MessageKind::Instruction, "same body");
    let a = k.send_message(&ctl, draft.clone(), IdempotencyKey::new("m-dup")).unwrap();
    let b = k.send_message(&ctl, draft, IdempotencyKey::new("m-dup")).unwrap();
    assert_eq!(a, b, "a replayed request causes no second message");
    assert_eq!(k.messages_of_run(&run).len(), 1);

    let other = MessageDraft::to_dispatch(&run, &d, MessageKind::Instruction, "different body");
    let err = k.send_message(&ctl, other, IdempotencyKey::new("m-dup")).unwrap_err();
    assert!(matches!(err, KernelError::IdempotencyConflict { .. }), "{err}");
    assert_eq!(k.messages_of_run(&run).len(), 1);

    drop(k);
    std::fs::remove_dir_all(&dir).ok();
    std::fs::remove_dir_all(&work).ok();
}

#[test]
fn a_cancelled_run_takes_no_instruction_and_a_settled_attempt_is_refused() {
    let dir = tmpdir("mb-late");
    let f = factory();
    f.push_script(ok_steps());
    let k = open(&dir, f);
    let ctl = k.control_session();
    let work = tmpdir("work-mb-late");
    let (run, task) = run_task(&k, &ctl, &work, "mb4");
    let d = k.dispatch(&ctl, &task, IdempotencyKey::new("d-mb4")).unwrap();
    assert!(wait_for(
        || k.get_dispatch(&d).unwrap().status.is_terminal(),
        Duration::from_secs(5)
    ));

    // The attempt is over: an instruction to it is refused, never queued.
    let err = k
        .send_message(
            &ctl,
            MessageDraft::to_dispatch(&run, &d, MessageKind::Instruction, "too late"),
            IdempotencyKey::new("m-late"),
        )
        .unwrap_err();
    assert!(matches!(err, KernelError::RecipientUnavailable { .. }), "{err}");

    k.cancel_run(&ctl, &run).unwrap();
    let err = k
        .send_message(
            &ctl,
            MessageDraft::to_coordinator(&run, MessageKind::Status, "after cancel"),
            IdempotencyKey::new("m-after-cancel"),
        )
        .unwrap_err();
    assert!(matches!(err, KernelError::RunNotActive { .. }), "{err}");
    assert!(k.messages_of_run(&run).iter().all(|m| m.kind != MessageKind::Status));

    drop(k);
    std::fs::remove_dir_all(&dir).ok();
    std::fs::remove_dir_all(&work).ok();
}

#[test]
fn an_attempt_that_cannot_receive_is_never_claimed_as_delivered() {
    let dir = tmpdir("mb-deaf");
    let k = Kernel::open(&dir, vec![Arc::new(DeafFactory)], config()).unwrap();
    let ctl = k.control_session();
    let work = tmpdir("work-mb-deaf");
    let run = k.create_run(&ctl, "goal", IdempotencyKey::new("run-deaf")).unwrap();
    let task = k
        .add_task(&ctl, &run, deaf_spec(&work), IdempotencyKey::new("task-deaf"))
        .unwrap();
    let d = k.dispatch(&ctl, &task, IdempotencyKey::new("d-deaf")).unwrap();
    assert!(wait_for(
        || k.get_dispatch(&d).unwrap().status == DispatchStatus::Running,
        Duration::from_secs(3)
    ));

    let id = k
        .send_message(
            &ctl,
            MessageDraft::to_dispatch(&run, &d, MessageKind::Instruction, "follow up"),
            IdempotencyKey::new("m-deaf"),
        )
        .unwrap();
    let err = k
        .deliver_messages(&ctl, Recipient::Dispatch { dispatch: d.clone() }, 10)
        .unwrap_err();
    assert!(matches!(err, KernelError::DeliveryUnsupported { .. }), "{err}");
    let m = k.message(&id).unwrap();
    assert_eq!(m.state, MessageState::Queued, "an undeliverable message stays unclaimed");
    assert_eq!(m.delivery_attempts, 0);

    drop(k);
    std::fs::remove_dir_all(&dir).ok();
    std::fs::remove_dir_all(&work).ok();
}

#[test]
fn the_completion_report_settles_with_its_attempt_and_is_not_redelivered() {
    let dir = tmpdir("mb-result");
    let f = factory();
    f.push_script(ok_steps_with("42"));
    let k = open(&dir, f);
    let ctl = k.control_session();
    let work = tmpdir("work-mb-result");
    let (run, task) = run_task(&k, &ctl, &work, "mb5");
    let d = k.dispatch(&ctl, &task, IdempotencyKey::new("d-mb5")).unwrap();
    assert!(wait_for(
        || k.get_dispatch(&d).unwrap().status == DispatchStatus::Succeeded,
        Duration::from_secs(5)
    ));

    let results: Vec<MessageRecord> = k
        .messages_of_run(&run)
        .into_iter()
        .filter(|m| m.kind == MessageKind::Result)
        .collect();
    assert_eq!(results.len(), 1, "exactly one completion report per attempt");
    let report = &results[0];
    assert_eq!(report.dispatch.as_ref(), Some(&d));
    assert_eq!(report.sender.role, SenderRole::Worker);
    assert!(report.body.contains("42"));
    // The report exists because the settlement does — and it is NOT acked
    // before the coordinator durably records that it handled it.
    assert_eq!(report.state, MessageState::Queued);
    assert!(report.settled_at_ms.is_none());

    let delivered = k
        .deliver_messages(&ctl, Recipient::Coordinator { run: run.clone() }, 10)
        .unwrap();
    assert_eq!(delivered.len(), 1);
    let id = delivered[0].id.clone();
    k.mark_handled(&ctl, &id).unwrap();
    k.settle_message(&ctl, &id).unwrap();
    assert_eq!(k.message(&id).unwrap().state, MessageState::Settled);

    // A settled report is never handed out again.
    assert!(k
        .deliver_messages(&ctl, Recipient::Coordinator { run: run.clone() }, 10)
        .unwrap()
        .is_empty());

    drop(k);
    std::fs::remove_dir_all(&dir).ok();
    std::fs::remove_dir_all(&work).ok();
}

#[test]
fn unprocessed_coordinator_mail_survives_an_owner_restart_and_is_handled_once() {
    let dir = tmpdir("mb-restart");
    let f = factory();
    f.push_script(vec![
        FakeStep::Emit(vec![WorkerEvent::Mailbox {
            kind: MessageKind::Status,
            body: "halfway".into(),
        }]),
        FakeStep::Emit(vec![
            WorkerEvent::Result {
                outcome: DispatchOutcome::Succeeded { output: "done".into() },
            },
            WorkerEvent::Exited { code: Some(0) },
        ]),
    ]);
    let k = open(&dir, f);
    let ctl = k.control_session();
    let work = tmpdir("work-mb-restart");
    let (run, task) = run_task(&k, &ctl, &work, "mb6");
    let d = k.dispatch(&ctl, &task, IdempotencyKey::new("d-mb6")).unwrap();
    assert!(wait_for(
        || k.messages_of_run(&run).iter().any(|m| m.kind == MessageKind::Status),
        Duration::from_secs(3)
    ));
    assert!(wait_for(
        || k.get_dispatch(&d).unwrap().status.is_terminal(),
        Duration::from_secs(5)
    ));

    k.shutdown();
    // The session handle keeps the owner alive: a coordinator that goes away
    // closes its session before the next owner takes the directory.
    ctl.close();
    drop(k);

    // The new owner may still be holding the lock through a drive thread.
    let mut reopened = None;
    for _ in 0..200 {
        if let Ok(kernel) = Kernel::open(&dir, vec![factory()], config()) {
            reopened = Some(kernel);
            break;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    let k2 = reopened.expect("the new owner can take the directory");

    // Both the worker's status mail and the completion report were never
    // handled: a restart loses nothing.
    let unprocessed = k2.unprocessed_messages(&Recipient::Coordinator { run: run.clone() });
    assert_eq!(unprocessed.len(), 2, "{unprocessed:?}");
    assert!(unprocessed.iter().any(|m| m.body == "halfway"));

    // An observer command addresses the run explicitly and re-fetches it.
    let obs = k2.observer_session();
    let delivered = k2
        .deliver_messages(&obs, Recipient::Coordinator { run: run.clone() }, 10)
        .unwrap();
    assert_eq!(delivered.len(), 2);
    for message in &delivered {
        k2.mark_handled(&obs, &message.id).unwrap();
    }
    assert!(k2
        .deliver_messages(&obs, Recipient::Coordinator { run: run.clone() }, 10)
        .unwrap()
        .is_empty());
    assert!(k2.unprocessed_messages(&Recipient::Coordinator { run: run.clone() }).is_empty());

    drop(k2);
    std::fs::remove_dir_all(&dir).ok();
    std::fs::remove_dir_all(&work).ok();
}

#[test]
fn a_wake_never_dispatches_and_a_repeated_wake_replays() {
    let dir = tmpdir("mb-wake");
    let f = factory();
    let k = open(&dir, f);
    let ctl = k.control_session();
    let work = tmpdir("work-mb-wake");
    let (run, task) = run_task(&k, &ctl, &work, "mb7");

    k.send_message(
        &ctl,
        MessageDraft::to_coordinator(&run, MessageKind::Status, "something happened"),
        IdempotencyKey::new("m-wake-src"),
    )
    .unwrap();

    let first = k
        .wake_coordinator(&ctl, &run, "mail", IdempotencyKey::new("wake-1"))
        .unwrap();
    assert!(first.is_some());
    let replay = k
        .wake_coordinator(&ctl, &run, "mail", IdempotencyKey::new("wake-1"))
        .unwrap();
    assert_eq!(first, replay, "a repeated wake is one wake");
    let before = k.messages_of_run(&run).len();

    // A distinct wake is still only a wake.
    k.wake_coordinator(&ctl, &run, "mail", IdempotencyKey::new("wake-2"))
        .unwrap();
    assert_eq!(k.messages_of_run(&run).len(), before + 1);

    // Nothing was dispatched: the task is untouched.
    assert_eq!(k.task(&task).unwrap().status, TaskStatus::Ready);
    assert_eq!(k.task(&task).unwrap().attempts, 0);
    assert!(!has_event(&k, |e| matches!(e, KernelEvent::DispatchIntent { .. })));

    drop(k);
    std::fs::remove_dir_all(&dir).ok();
    std::fs::remove_dir_all(&work).ok();
}

#[test]
fn a_cancelled_run_is_never_woken() {
    let dir = tmpdir("mb-wake-cancel");
    let f = factory();
    let k = open(&dir, f);
    let ctl = k.control_session();
    let work = tmpdir("work-mb-wake-cancel");
    let (run, _task) = run_task(&k, &ctl, &work, "mb8");
    k.cancel_run(&ctl, &run).unwrap();

    let woken = k
        .wake_coordinator(&ctl, &run, "mail", IdempotencyKey::new("wake-cancel"))
        .unwrap();
    assert_eq!(woken, None);

    drop(k);
    std::fs::remove_dir_all(&dir).ok();
    std::fs::remove_dir_all(&work).ok();
}

// ---------- questions ----------

#[test]
fn a_worker_question_is_durable_and_an_answer_resumes_the_attempt() {
    let dir = tmpdir("q-flow");
    let f = factory();
    f.push_script(vec![
        FakeStep::AskQuestion("which file?".into()),
        FakeStep::Emit(vec![
            WorkerEvent::Result {
                outcome: DispatchOutcome::Succeeded { output: "edited".into() },
            },
            WorkerEvent::Exited { code: Some(0) },
        ]),
    ]);
    let k = open(&dir, f);
    let ctl = k.control_session();
    let work = tmpdir("work-q-flow");
    let (run, task) = run_task(&k, &ctl, &work, "q1");
    let d = k.dispatch(&ctl, &task, IdempotencyKey::new("d-q1")).unwrap();

    assert!(wait_for(|| !k.open_questions().is_empty(), Duration::from_secs(3)));
    let q = k.open_questions()[0].clone();
    assert_eq!(q.dispatch.as_ref(), Some(&d));
    assert_eq!(q.status, QuestionStatus::Open);
    assert_eq!(q.version, 1);

    // The coordinator sees the question as durable mail.
    let question_mail: Vec<MessageRecord> = k
        .messages_of_run(&run)
        .into_iter()
        .filter(|m| m.kind == MessageKind::Question)
        .collect();
    assert_eq!(question_mail.len(), 1);
    assert_eq!(question_mail[0].question.as_ref(), Some(&q.id));
    assert_eq!(question_mail[0].body, "which file?");

    k.answer_question(&ctl, &q.id, q.version, "src/main.rs").unwrap();
    let answered = k.question(&q.id).unwrap();
    assert_eq!(answered.status, QuestionStatus::Answered);
    assert_eq!(answered.answer.as_deref(), Some("src/main.rs"));

    // The answer is durable mail addressed to the attempt that asked.
    assert!(k
        .messages_of_run(&run)
        .iter()
        .any(|m| m.kind == MessageKind::Answer && m.dispatch.as_ref() == Some(&d)));

    assert!(wait_for(
        || k.get_dispatch(&d).unwrap().status == DispatchStatus::Succeeded,
        Duration::from_secs(5)
    ));

    drop(k);
    std::fs::remove_dir_all(&dir).ok();
    std::fs::remove_dir_all(&work).ok();
}

#[test]
fn an_answer_that_arrives_after_a_cancel_is_audited_and_never_resumes() {
    let dir = tmpdir("q-late");
    let f = factory();
    f.push_script(vec![
        FakeStep::AskQuestion("which file?".into()),
        FakeStep::Emit(vec![
            WorkerEvent::Result {
                outcome: DispatchOutcome::Succeeded { output: "should not count".into() },
            },
            WorkerEvent::Exited { code: Some(0) },
        ]),
    ]);
    let k = open(&dir, f);
    let ctl = k.control_session();
    let work = tmpdir("work-q-late");
    let (_run, task) = run_task(&k, &ctl, &work, "q2");
    let d = k.dispatch(&ctl, &task, IdempotencyKey::new("d-q2")).unwrap();
    assert!(wait_for(|| !k.open_questions().is_empty(), Duration::from_secs(3)));
    let q = k.open_questions()[0].clone();

    k.cancel_dispatch(&ctl, &d).unwrap();
    let after = k.question(&q.id).unwrap();
    assert_eq!(after.status, QuestionStatus::Invalidated);
    assert_eq!(after.version, q.version + 1, "invalidation makes a held answer stale");

    // The coordinator answers with the version it was holding.
    let err = k.answer_question(&ctl, &q.id, q.version, "src/main.rs").unwrap_err();
    assert!(matches!(err, KernelError::Question(_)), "{err}");
    // Even the current version cannot resurrect it.
    let err = k.answer_question(&ctl, &q.id, after.version, "src/main.rs").unwrap_err();
    assert!(matches!(err, KernelError::Question(_)), "{err}");

    assert!(has_event(&k, |e| matches!(
        e,
        KernelEvent::LateAnswerDropped { question, .. } if *question == q.id
    )));
    assert!(!has_event(&k, |e| matches!(e, KernelEvent::TurnResumed { .. })));
    let final_q = k.question(&q.id).unwrap();
    assert_eq!(final_q.status, QuestionStatus::Invalidated);
    assert!(final_q.answer.is_none(), "a late answer is never applied");
    assert!(k
        .messages_of_run(&final_q.run)
        .iter()
        .all(|m| m.kind != MessageKind::Answer));

    drop(k);
    std::fs::remove_dir_all(&dir).ok();
    std::fs::remove_dir_all(&work).ok();
}

#[test]
fn an_answer_after_a_run_cancel_never_resumes_the_attempt() {
    let dir = tmpdir("q-runcancel");
    let f = factory();
    f.push_script(long_running());
    let k = open(&dir, f);
    let ctl = k.control_session();
    let work = tmpdir("work-q-runcancel");
    let (run, task) = run_task(&k, &ctl, &work, "q3");
    let d = k.dispatch(&ctl, &task, IdempotencyKey::new("d-q3")).unwrap();
    assert!(wait_for(
        || k.get_dispatch(&d).unwrap().status == DispatchStatus::Running,
        Duration::from_secs(3)
    ));

    let qid = k
        .ask_question(
            &ctl,
            &d,
            "may I delete it?",
            Duration::from_secs(30),
            IdempotencyKey::new("q-runcancel"),
        )
        .unwrap();
    k.cancel_run(&ctl, &run).unwrap();

    let q = k.question(&qid).unwrap();
    assert_eq!(q.status, QuestionStatus::Invalidated);
    let err = k.answer_question(&ctl, &qid, q.version, "yes").unwrap_err();
    assert!(matches!(err, KernelError::Question(_)), "{err}");
    assert!(k.question(&qid).unwrap().answer.is_none());

    drop(k);
    std::fs::remove_dir_all(&dir).ok();
    std::fs::remove_dir_all(&work).ok();
}

#[test]
fn an_unanswered_question_expires_and_its_late_answer_is_refused() {
    let dir = tmpdir("q-expire");
    let f = factory();
    f.push_script(long_running());
    let k = open(&dir, f);
    let ctl = k.control_session();
    let work = tmpdir("work-q-expire");
    let (_run, task) = run_task(&k, &ctl, &work, "q4");
    let d = k.dispatch(&ctl, &task, IdempotencyKey::new("d-q4")).unwrap();
    assert!(wait_for(
        || k.get_dispatch(&d).unwrap().status == DispatchStatus::Running,
        Duration::from_secs(3)
    ));

    let qid = k
        .ask_question(
            &ctl,
            &d,
            "still there?",
            Duration::from_millis(1),
            IdempotencyKey::new("q-expire"),
        )
        .unwrap();
    k.sweep_questions();
    assert!(wait_for(
        || k.question(&qid).unwrap().status == QuestionStatus::Expired,
        Duration::from_secs(3)
    ));
    let q = k.question(&qid).unwrap();
    let err = k.answer_question(&ctl, &qid, q.version, "yes").unwrap_err();
    assert!(matches!(err, KernelError::Question(_)), "{err}");
    assert!(has_event(&k, |e| matches!(
        e,
        KernelEvent::LateAnswerDropped { question, .. } if *question == qid
    )));

    drop(k);
    std::fs::remove_dir_all(&dir).ok();
    std::fs::remove_dir_all(&work).ok();
}

#[test]
fn a_repeated_ask_key_replays_one_question() {
    let dir = tmpdir("q-dup");
    let f = factory();
    f.push_script(long_running());
    let k = open(&dir, f);
    let ctl = k.control_session();
    let work = tmpdir("work-q-dup");
    let (_run, task) = run_task(&k, &ctl, &work, "q5");
    let d = k.dispatch(&ctl, &task, IdempotencyKey::new("d-q5")).unwrap();
    assert!(wait_for(
        || k.get_dispatch(&d).unwrap().status == DispatchStatus::Running,
        Duration::from_secs(3)
    ));

    let a = k
        .ask_question(&ctl, &d, "which?", Duration::from_secs(30), IdempotencyKey::new("q-dup"))
        .unwrap();
    let b = k
        .ask_question(&ctl, &d, "which?", Duration::from_secs(30), IdempotencyKey::new("q-dup"))
        .unwrap();
    assert_eq!(a, b);
    assert_eq!(k.open_questions().len(), 1);

    drop(k);
    std::fs::remove_dir_all(&dir).ok();
    std::fs::remove_dir_all(&work).ok();
}

// ---------- quota, queue order, dependencies ----------

#[test]
fn the_global_quota_refuses_the_next_candidate_and_names_its_holders() {
    let dir = tmpdir("quota-global");
    let f = factory();
    for _ in 0..3 {
        f.push_script(long_running());
    }
    let k = open_with(
        &dir,
        f,
        config(),
        ConcurrencyLimits { global: Some(2), ..Default::default() },
    );
    let ctl = k.control_session();
    let run = k.create_run(&ctl, "goal", IdempotencyKey::new("run-quota")).unwrap();
    let mut tasks = Vec::new();
    for i in 0..3 {
        let work = tmpdir(&format!("work-quota-{i}"));
        tasks.push(
            k.add_task(
                &ctl,
                &run,
                task_spec(&work),
                IdempotencyKey::new(format!("task-quota-{i}")),
            )
            .unwrap(),
        );
    }

    let report = k.schedule_run(&ctl, &run).unwrap();
    assert_eq!(report.started.len(), 2, "the ceiling admits two attempts");
    assert_eq!(report.skipped.len(), 1, "the third candidate is refused, not hidden");
    let (refused, error) = &report.skipped[0];
    assert!(tasks.contains(refused));
    assert!(
        matches!(error, KernelError::QuotaExceeded { limit: 2, .. }),
        "{error}"
    );
    assert!(has_event(&k, |e| matches!(
        e,
        KernelEvent::QuotaRefused { task, limit: 2, .. } if task == refused
    )));

    drop(k);
    std::fs::remove_dir_all(&dir).ok();
}

#[test]
fn a_per_workdir_ceiling_keeps_two_attempts_out_of_one_directory() {
    let dir = tmpdir("quota-workdir");
    let f = factory();
    f.push_script(long_running());
    f.push_script(long_running());
    let k = open_with(
        &dir,
        f,
        config(),
        ConcurrencyLimits { per_workdir: Some(1), ..Default::default() },
    );
    let ctl = k.control_session();
    let run = k.create_run(&ctl, "goal", IdempotencyKey::new("run-wd")).unwrap();
    let shared = tmpdir("work-shared");
    let other = tmpdir("work-other");
    let a = k
        .add_task(&ctl, &run, task_spec(&shared), IdempotencyKey::new("t-wd-a"))
        .unwrap();
    let b = k
        .add_task(&ctl, &run, task_spec(&shared), IdempotencyKey::new("t-wd-b"))
        .unwrap();
    let c = k
        .add_task(&ctl, &run, task_spec(&other), IdempotencyKey::new("t-wd-c"))
        .unwrap();

    let report = k.schedule_run(&ctl, &run).unwrap();
    assert_eq!(report.started.len(), 2, "an unrelated directory is still admitted");
    let refused: Vec<&TaskId> = report.skipped.iter().map(|(t, _)| t).collect();
    assert_eq!(refused, vec![&b]);
    let (_, error) = &report.skipped[0];
    assert!(
        matches!(error, KernelError::QuotaExceeded { scope, .. } if scope.starts_with("workdir")),
        "{error}"
    );
    // The two admitted attempts are in different directories.
    let dirs: HashSet<PathBuf> = report
        .started
        .iter()
        .map(|d| k.get_dispatch(d).unwrap().task)
        .map(|t| k.task(&t).unwrap().spec.workdir)
        .collect();
    assert_eq!(dirs.len(), 2);
    assert!(k.task(&a).unwrap().status != TaskStatus::Blocked);
    assert!(k.task(&c).unwrap().status != TaskStatus::Blocked);

    drop(k);
    std::fs::remove_dir_all(&dir).ok();
}

#[test]
fn a_backend_declared_ceiling_is_enforced_when_no_explicit_limit_exists() {
    let dir = tmpdir("quota-factory");
    let f = Arc::new(FakeFactory::new(AgentCapabilities { max_concurrent: Some(1), ..caps() }));
    f.push_script(long_running());
    f.push_script(long_running());
    let k = Kernel::open(&dir, vec![f], config()).unwrap();
    let ctl = k.control_session();
    let run = k.create_run(&ctl, "goal", IdempotencyKey::new("run-fc")).unwrap();
    for i in 0..2 {
        let work = tmpdir(&format!("work-fc-{i}"));
        k.add_task(&ctl, &run, task_spec(&work), IdempotencyKey::new(format!("t-fc-{i}")))
            .unwrap();
    }
    let report = k.schedule_run(&ctl, &run).unwrap();
    assert_eq!(report.started.len(), 1);
    assert!(
        matches!(&report.skipped[0].1, KernelError::QuotaExceeded { scope, .. } if scope.starts_with("factory")),
        "{:?}",
        report.skipped[0].1
    );

    drop(k);
    std::fs::remove_dir_all(&dir).ok();
}

#[test]
fn the_queue_admits_by_class_then_priority_then_enqueue_never_by_array_order() {
    let dir = tmpdir("queue-order");
    let f = factory();
    for _ in 0..3 {
        f.push_script(ok_steps());
    }
    let k = open_with(
        &dir,
        f,
        config(),
        ConcurrencyLimits { global: Some(1), ..Default::default() },
    );
    let ctl = k.control_session();
    let run = k.create_run(&ctl, "goal", IdempotencyKey::new("run-order")).unwrap();

    // Added in the order a caller would never want: scheduled, team, chat.
    let scheduled = k
        .add_task_with(
            &ctl,
            &run,
            task_spec(&tmpdir("work-sched")),
            TaskScheduling { class: QueueClass::Scheduled, ..Default::default() },
            IdempotencyKey::new("t-sched"),
        )
        .unwrap();
    let team = k
        .add_task_with(
            &ctl,
            &run,
            task_spec(&tmpdir("work-team")),
            TaskScheduling { class: QueueClass::Team, ..Default::default() },
            IdempotencyKey::new("t-team"),
        )
        .unwrap();
    let chat = k
        .add_task_with(
            &ctl,
            &run,
            task_spec(&tmpdir("work-chat")),
            TaskScheduling { class: QueueClass::Chat, ..Default::default() },
            IdempotencyKey::new("t-chat"),
        )
        .unwrap();

    let mut admitted = Vec::new();
    for _ in 0..3 {
        let report = k.schedule_run(&ctl, &run).unwrap();
        if report.started.is_empty() {
            break;
        }
        let started = k.get_dispatch(&report.started[0]).unwrap();
        admitted.push(started.task.clone());
        // Wait for the whole attempt, worker exit included: an attempt whose
        // exit is unproven keeps its quota slot (design §4.4).
        assert!(wait_for(
            || {
                let d = k.get_dispatch(&started.id).unwrap();
                d.status.is_terminal()
                    && k.worker(&d.worker)
                        .map(|w| w.status == WorkerStatus::Exited)
                        .unwrap_or(false)
            },
            Duration::from_secs(5)
        ));
    }
    assert_eq!(admitted, vec![chat, team, scheduled], "class rank decides, not insertion");

    drop(k);
    std::fs::remove_dir_all(&dir).ok();
}

#[test]
fn a_starved_scheduled_task_is_promoted_by_the_fairness_window() {
    let dir = tmpdir("queue-fair");
    let f = factory();
    f.push_script(ok_steps());
    f.push_script(ok_steps());
    let k = open_with(
        &dir,
        f,
        config(),
        ConcurrencyLimits { global: Some(1), fairness_window_ms: Some(0), ..Default::default() },
    );
    let ctl = k.control_session();
    let run = k.create_run(&ctl, "goal", IdempotencyKey::new("run-fair")).unwrap();
    let scheduled = k
        .add_task_with(
            &ctl,
            &run,
            task_spec(&tmpdir("work-fair-sched")),
            TaskScheduling { class: QueueClass::Scheduled, ..Default::default() },
            IdempotencyKey::new("t-fair-sched"),
        )
        .unwrap();
    k.add_task_with(
        &ctl,
        &run,
        task_spec(&tmpdir("work-fair-chat")),
        TaskScheduling { class: QueueClass::Chat, ..Default::default() },
        IdempotencyKey::new("t-fair-chat"),
    )
    .unwrap();

    // Everything waited at least a full (zero-length) window: the oldest item
    // goes first even though it is the lowest class.
    let report = k.schedule_run(&ctl, &run).unwrap();
    assert_eq!(report.started.len(), 1);
    assert_eq!(k.get_dispatch(&report.started[0]).unwrap().task, scheduled);

    drop(k);
    std::fs::remove_dir_all(&dir).ok();
}

#[test]
fn a_dependent_task_waits_until_its_dependency_settles() {
    let dir = tmpdir("deps");
    let f = factory();
    f.push_script(ok_steps());
    f.push_script(ok_steps());
    let k = open(&dir, f);
    let ctl = k.control_session();
    let run = k.create_run(&ctl, "goal", IdempotencyKey::new("run-deps")).unwrap();
    let a = k
        .add_task(&ctl, &run, task_spec(&tmpdir("work-dep-a")), IdempotencyKey::new("t-dep-a"))
        .unwrap();
    let b = k
        .add_task_with(
            &ctl,
            &run,
            task_spec(&tmpdir("work-dep-b")),
            TaskScheduling::with_deps(vec![a.clone()]),
            IdempotencyKey::new("t-dep-b"),
        )
        .unwrap();
    assert_eq!(k.task(&b).unwrap().status, TaskStatus::Pending);

    // A pending task cannot be dispatched directly.
    let err = k.dispatch(&ctl, &b, IdempotencyKey::new("d-dep-b")).unwrap_err();
    assert!(matches!(err, KernelError::BadTaskState { .. }), "{err}");

    let report = k.schedule_run(&ctl, &run).unwrap();
    assert_eq!(report.started.len(), 1);
    assert_eq!(k.get_dispatch(&report.started[0]).unwrap().task, a);

    // The dependency settles → the dependent becomes schedulable.
    assert!(wait_for(
        || k.task(&b).unwrap().status == TaskStatus::Ready,
        Duration::from_secs(5)
    ));
    let report = k.schedule_run(&ctl, &run).unwrap();
    assert_eq!(report.started.len(), 1);
    assert_eq!(k.get_dispatch(&report.started[0]).unwrap().task, b);

    drop(k);
    std::fs::remove_dir_all(&dir).ok();
}

#[test]
fn a_failed_dependency_blocks_its_dependent_and_a_retry_uses_a_new_dispatch() {
    let dir = tmpdir("deps-fail");
    let f = factory();
    f.push_script(vec![FakeStep::Emit(vec![
        WorkerEvent::Result {
            outcome: DispatchOutcome::Failed { reason: "boom".into() },
        },
        WorkerEvent::Exited { code: Some(1) },
    ])]);
    f.push_script(ok_steps());
    let k = open(&dir, f);
    let ctl = k.control_session();
    let run = k.create_run(&ctl, "goal", IdempotencyKey::new("run-depfail")).unwrap();
    let a = k
        .add_task_with(
            &ctl,
            &run,
            task_spec(&tmpdir("work-depfail-a")),
            TaskScheduling { max_attempts: 2, ..Default::default() },
            IdempotencyKey::new("t-depfail-a"),
        )
        .unwrap();
    let b = k
        .add_task_with(
            &ctl,
            &run,
            task_spec(&tmpdir("work-depfail-b")),
            TaskScheduling::with_deps(vec![a.clone()]),
            IdempotencyKey::new("t-depfail-b"),
        )
        .unwrap();

    let report = k.schedule_run(&ctl, &run).unwrap();
    let first = report.started[0].clone();
    assert!(wait_for(
        || k.task(&a).unwrap().status == TaskStatus::Failed,
        Duration::from_secs(5)
    ));

    // The dependent is re-evaluated once the dependency's outcome is durable.
    assert!(wait_for(
        || k.task(&b).unwrap().status == TaskStatus::Blocked,
        Duration::from_secs(5)
    ));
    let blocked = k.task(&b).unwrap();
    assert!(
        blocked
            .block_reason
            .as_deref()
            .map(|r| r.starts_with("deps:"))
            .unwrap_or(false),
        "{:?}",
        blocked.block_reason
    );
    assert!(wait_for(
        || has_event(&k, |e| matches!(
            e,
            KernelEvent::DependencyBlocked { task, .. } if *task == b
        )),
        Duration::from_secs(3)
    ));
    // The run stays open: a retryable failure is a decision, not an ending.
    assert_ne!(k.run(&run).unwrap().status, RunStatus::Completed);

    // A retry reuses the task's directory, so the old attempt must have
    // proven its exit first: an unconfirmed exit keeps the directory (P0.2).
    assert!(wait_for(
        || {
            let d = k.get_dispatch(&first).unwrap();
            d.status.is_terminal()
                && k.worker(&d.worker)
                    .map(|w| w.status == WorkerStatus::Exited)
                    .unwrap_or(false)
        },
        Duration::from_secs(5)
    ));

    let second = k.retry_task(&ctl, &a, IdempotencyKey::new("retry-a")).unwrap();
    assert_ne!(second, first, "a retry is a NEW attempt, never a resurrection");
    assert!(has_event(&k, |e| matches!(
        e,
        KernelEvent::TaskRetryRequested { task, attempt: 2 } if *task == a
    )));
    assert!(wait_for(
        || k.task(&a).unwrap().status == TaskStatus::Settled,
        Duration::from_secs(5)
    ));
    assert!(wait_for(
        || k.task(&b).unwrap().status == TaskStatus::Ready,
        Duration::from_secs(5)
    ));

    // The budget is spent: a settled task is not retryable.
    let err = k.retry_task(&ctl, &a, IdempotencyKey::new("retry-a-again")).unwrap_err();
    assert!(matches!(err, KernelError::NotRetryable { .. }), "{err}");

    drop(k);
    std::fs::remove_dir_all(&dir).ok();
}

#[test]
fn a_shared_writable_dir_is_parked_and_admitted_only_after_the_holder_exits() {
    let dir = tmpdir("dir-queue");
    let f = factory();
    f.push_script(vec![
        FakeStep::WaitThen {
            ms: 300,
            on_done: vec![
                WorkerEvent::Result {
                    outcome: DispatchOutcome::Succeeded { output: "first".into() },
                },
                WorkerEvent::Exited { code: Some(0) },
            ],
        },
    ]);
    f.push_script(ok_steps());
    let k = open_with(
        &dir,
        f,
        KernelConfig { dir_policy: DirPolicy::Queue, ..config() },
        ConcurrencyLimits::default(),
    );
    let ctl = k.control_session();
    let work = tmpdir("work-dir-queue");
    let run = k.create_run(&ctl, "goal", IdempotencyKey::new("run-dirq")).unwrap();
    let first = k
        .add_task(&ctl, &run, task_spec(&work), IdempotencyKey::new("t-dirq-1"))
        .unwrap();
    let second = k
        .add_task(&ctl, &run, task_spec(&work), IdempotencyKey::new("t-dirq-2"))
        .unwrap();

    let report = k.schedule_run(&ctl, &run).unwrap();
    assert_eq!(report.started.len(), 1);
    assert_eq!(k.get_dispatch(&report.started[0]).unwrap().task, first);
    // The second task never runs in parallel on the shared writable directory.
    let parked = k.task(&second).unwrap();
    assert_eq!(parked.status, TaskStatus::Blocked);
    assert!(parked
        .block_reason
        .as_deref()
        .map(|r| r.starts_with("dir:"))
        .unwrap_or(false));
    assert_ne!(parked.status, TaskStatus::InProgress);

    // Once the holder proves its exit, the parked task is admitted by the rule.
    assert!(wait_for(
        || k.task(&second).unwrap().status == TaskStatus::Ready,
        Duration::from_secs(5)
    ));
    let report = k.schedule_run(&ctl, &run).unwrap();
    assert_eq!(report.started.len(), 1);
    assert_eq!(k.get_dispatch(&report.started[0]).unwrap().task, second);

    drop(k);
    std::fs::remove_dir_all(&dir).ok();
    std::fs::remove_dir_all(&work).ok();
}

#[test]
fn an_unconfirmed_cancel_keeps_its_directory_and_quota_slot() {
    let dir = tmpdir("cancel-holds");
    let f = factory();
    f.push_script(unconfirmable());
    f.push_script(long_running());
    let k = open(&dir, f);
    let ctl = k.control_session();
    let work = tmpdir("work-cancel-holds");
    let (run_a, task_a) = run_task(&k, &ctl, &work, "ch-a");
    let d = k.dispatch(&ctl, &task_a, IdempotencyKey::new("d-ch-a")).unwrap();
    assert!(wait_for(
        || k.get_dispatch(&d).unwrap().status == DispatchStatus::Running,
        Duration::from_secs(3)
    ));
    k.cancel_dispatch(&ctl, &d).unwrap();
    assert!(wait_for(
        || k.get_dispatch(&d).unwrap().status == DispatchStatus::NeedsReview,
        Duration::from_secs(5)
    ));

    // A different run may still dispatch — but not into the directory whose
    // holder never proved its exit.
    let run_b = k.create_run(&ctl, "other goal", IdempotencyKey::new("run-ch-b")).unwrap();
    let task_b = k
        .add_task(&ctl, &run_b, task_spec(&work), IdempotencyKey::new("t-ch-b"))
        .unwrap();
    let err = k.dispatch(&ctl, &task_b, IdempotencyKey::new("d-ch-b")).unwrap_err();
    assert!(matches!(err, KernelError::DirConflict { .. }), "{err}");

    let _ = run_a;
    drop(k);
    std::fs::remove_dir_all(&dir).ok();
    std::fs::remove_dir_all(&work).ok();
}

// ---------- coordinator test double ----------

#[test]
fn a_test_double_coordinator_dispatches_answers_and_aggregates_results() {
    let dir = tmpdir("coordinator");
    let f = factory();
    f.push_script(vec![
        FakeStep::AskQuestion("which file?".into()),
        FakeStep::Emit(vec![
            WorkerEvent::Result {
                outcome: DispatchOutcome::Succeeded { output: "alpha".into() },
            },
            WorkerEvent::Exited { code: Some(0) },
        ]),
    ]);
    f.push_script(ok_steps_with("beta"));
    let k = open(&dir, f);
    let ctl = k.control_session();
    let run = k.create_run(&ctl, "goal", IdempotencyKey::new("run-coord")).unwrap();
    let first = k
        .add_task(&ctl, &run, task_spec(&tmpdir("work-coord-1")), IdempotencyKey::new("t-coord-1"))
        .unwrap();
    let second = k
        .add_task(&ctl, &run, task_spec(&tmpdir("work-coord-2")), IdempotencyKey::new("t-coord-2"))
        .unwrap();

    let mut outputs: Vec<String> = Vec::new();
    let mut handled: HashSet<MessageId> = HashSet::new();
    let mut scheduled = false;
    let deadline = Instant::now() + Duration::from_secs(10);
    while Instant::now() < deadline {
        if !scheduled {
            k.schedule_run(&ctl, &run).unwrap();
            scheduled = true;
        }
        // Read the mailbox the way a coordinator would.
        for message in k
            .deliver_messages(&ctl, Recipient::Coordinator { run: run.clone() }, 50)
            .unwrap()
        {
            if !handled.insert(message.id.clone()) {
                continue;
            }
            match message.kind {
                MessageKind::Question => {
                    let qid = message.question.clone().expect("a question mail names its question");
                    let q = k.question(&qid).unwrap();
                    if q.status == QuestionStatus::Open {
                        k.answer_question(&ctl, &qid, q.version, "src/main.rs").unwrap();
                    }
                }
                MessageKind::Result => outputs.push(message.body.clone()),
                _ => {}
            }
            // A message the kernel invalidated in the meantime has no effect
            // left to record; everything else is handled durably.
            if k.message(&message.id).unwrap().state != MessageState::Dropped {
                k.mark_handled(&ctl, &message.id).unwrap();
            }
        }
        // Finished means: every task settled AND the mailbox is drained — a
        // report may land a moment after the settlement it describes.
        let settled = [first.clone(), second.clone()]
            .iter()
            .all(|t| k.task(t).unwrap().status == TaskStatus::Settled);
        let drained = k
            .unprocessed_messages(&Recipient::Coordinator { run: run.clone() })
            .is_empty();
        if settled && drained {
            break;
        }
        std::thread::sleep(Duration::from_millis(20));
    }

    assert_eq!(k.task(&first).unwrap().status, TaskStatus::Settled);
    assert_eq!(k.task(&second).unwrap().status, TaskStatus::Settled);
    assert_eq!(k.task(&first).unwrap().attempts, 1, "no duplicate dispatch");
    assert_eq!(k.task(&second).unwrap().attempts, 1, "no duplicate dispatch");
    outputs.sort();
    assert_eq!(outputs.len(), 2, "each attempt reports exactly once: {outputs:?}");
    assert!(outputs[0].contains("alpha") && outputs[1].contains("beta"));
    assert!(k.open_questions().is_empty());
    assert!(k.unprocessed_messages(&Recipient::Coordinator { run: run.clone() }).is_empty());

    drop(k);
    std::fs::remove_dir_all(&dir).ok();
}

// ---------- cross-entry audit ----------

#[test]
fn every_entry_point_records_its_identity_and_its_refusals() {
    let dir = tmpdir("audit");
    let f = factory();
    let k = open(&dir, f);
    let ctl = k.control_session();
    let obs = k.observer_session();
    let other = k.control_session();
    let work = tmpdir("work-audit");
    let (run, _task) = run_task(&k, &ctl, &work, "audit");

    // Refused: an observer may not create work.
    let err = k
        .add_task(&obs, &run, task_spec(&work), IdempotencyKey::new("t-audit-obs"))
        .unwrap_err();
    assert!(matches!(err, KernelError::NeedsControl(_)), "{err}");

    // Refused: another control session does not own this run.
    let err = k
        .send_message(
            &other,
            MessageDraft::to_coordinator(&run, MessageKind::Status, "not mine"),
            IdempotencyKey::new("m-audit-other"),
        )
        .unwrap_err();
    assert!(matches!(err, KernelError::Forbidden(_)), "{err}");

    // Allowed.
    k.send_message(
        &ctl,
        MessageDraft::to_coordinator(&run, MessageKind::Status, "mine"),
        IdempotencyKey::new("m-audit-ok"),
    )
    .unwrap();

    let audits: Vec<(String, SessionId, String, bool, Option<String>)> = k
        .events_since(EventCursor(0))
        .iter()
        .filter_map(|e| match &e.event {
            KernelEvent::EntryAudited { op, session, kind, allowed, reason, .. } => {
                Some((op.clone(), session.clone(), kind.clone(), *allowed, reason.clone()))
            }
            _ => None,
        })
        .collect();

    assert!(audits.iter().any(|(op, session, kind, allowed, reason)| {
        op == "add_task" && *session == obs.id && kind == "observer" && !*allowed && reason.is_some()
    }));
    assert!(audits.iter().any(|(op, session, kind, allowed, _)| {
        op == "send_message" && *session == ctl.id && kind == "control" && *allowed
    }));
    assert!(audits.iter().any(|(op, session, _, allowed, reason)| {
        op == "run_owner" && *session == other.id && !*allowed && reason.is_some()
    }));

    drop(k);
    std::fs::remove_dir_all(&dir).ok();
    std::fs::remove_dir_all(&work).ok();
}

/// §13.15: a refused answer is as visible in the durable log as an accepted
/// one — one `EntryAudited` line per call, whichever way the kernel decided.
#[test]
fn a_refused_approval_answer_is_audited_like_an_accepted_one() {
    let dir = tmpdir("audit-approval");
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
    let work = tmpdir("work-audit-approval");
    let (_run, task) = run_task(&k, &ctl, &work, "audit-approval");
    k.dispatch(&ctl, &task, IdempotencyKey::new("d-audit-approval")).unwrap();
    assert!(wait_for(
        || !k.list_pending_approvals(&obs).is_empty(),
        Duration::from_secs(3)
    ));
    let appr = k.list_pending_approvals(&obs)[0].clone();

    // Refused: a stale version cannot resurrect a grant.
    let err = k
        .respond_approval(&obs, &appr.id, appr.grant_version + 1, true)
        .unwrap_err();
    assert!(matches!(err, KernelError::Approval(ApprovalError::StaleApproval { .. })), "{err}");
    // Refused: an id that was never persisted.
    let err = k.respond_approval(&obs, &ApprovalId::new(), 0, true).unwrap_err();
    assert!(matches!(err, KernelError::Approval(ApprovalError::NotFound(_))), "{err}");
    // Allowed.
    k.respond_approval(&obs, &appr.id, appr.grant_version, true).unwrap();
    // Refused: an approval is answered exactly once.
    let err = k
        .respond_approval(&obs, &appr.id, appr.grant_version, true)
        .unwrap_err();
    assert!(matches!(err, KernelError::Approval(ApprovalError::NotPending(_))), "{err}");

    let audits: Vec<(bool, Option<String>)> = k
        .events_since(EventCursor(0))
        .iter()
        .filter_map(|e| match &e.event {
            KernelEvent::EntryAudited { op, allowed, reason, .. } if op == "respond_approval" => {
                Some((*allowed, reason.clone()))
            }
            _ => None,
        })
        .collect();
    assert_eq!(audits.len(), 4, "one audit line per call: {audits:?}");
    assert_eq!(audits.iter().filter(|(allowed, _)| *allowed).count(), 1);
    let refused: Vec<&(bool, Option<String>)> = audits.iter().filter(|(allowed, _)| !*allowed).collect();
    assert_eq!(refused.len(), 3, "{audits:?}");
    assert!(refused.iter().all(|(_, reason)| reason.is_some()), "{audits:?}");
    assert!(
        refused.iter().any(|(_, reason)| reason
            .as_deref()
            .is_some_and(|reason| reason.contains("version mismatch"))),
        "{audits:?}"
    );

    drop(k);
    std::fs::remove_dir_all(&dir).ok();
    std::fs::remove_dir_all(&work).ok();
}

/// §13.15: the verdict's audit line follows the verdict. A line written before
/// the verdict is applied would record an acceptance the log may never show.
#[test]
fn a_review_verdict_is_audited_after_it_is_durable_and_refusals_are_audited_too() {
    let dir = tmpdir("audit-review");
    let f = factory();
    f.push_script(unconfirmable());
    let k = open(&dir, f);
    let ctl = k.control_session();
    let obs = k.observer_session();
    let work = tmpdir("work-audit-review");
    let (_run, task) = run_task(&k, &ctl, &work, "audit-review");
    let d = k.dispatch(&ctl, &task, IdempotencyKey::new("d-audit-review")).unwrap();
    assert!(wait_for(
        || k.get_dispatch(&d).unwrap().status == DispatchStatus::Running,
        Duration::from_secs(3)
    ));
    k.cancel_dispatch(&ctl, &d).unwrap();
    assert!(wait_for(
        || k.get_dispatch(&d).unwrap().status == DispatchStatus::NeedsReview,
        Duration::from_secs(5)
    ));

    // Refused: no such dispatch.
    let err = k
        .resolve_review(&obs, &DispatchId::new(), ReviewVerdict::ConfirmedExited)
        .unwrap_err();
    assert!(matches!(err, KernelError::NotFound(_)), "{err}");
    // Allowed: an observer records the verdict on a run it does not own.
    k.resolve_review(&obs, &d, ReviewVerdict::ConfirmedExited).unwrap();
    // Refused: the verdict is already recorded.
    let err = k.resolve_review(&obs, &d, ReviewVerdict::ConfirmedExited).unwrap_err();
    assert!(matches!(err, KernelError::NotUnderReview { .. }), "{err}");

    let events = k.events_since(EventCursor(0));
    let verdict_seq = events
        .iter()
        .find(|e| matches!(&e.event, KernelEvent::ReviewResolved { dispatch, .. } if *dispatch == d))
        .expect("the verdict must be in the log")
        .seq;
    let audits: Vec<(u64, bool, Option<String>)> = events
        .iter()
        .filter_map(|e| match &e.event {
            KernelEvent::EntryAudited { op, allowed, reason, .. } if op == "resolve_review" => {
                Some((e.seq, *allowed, reason.clone()))
            }
            _ => None,
        })
        .collect();
    assert_eq!(audits.len(), 3, "one audit line per call: {audits:?}");
    let accepted = audits
        .iter()
        .find(|(_, allowed, _)| *allowed)
        .expect("the accepted verdict is audited");
    assert!(
        accepted.0 > verdict_seq,
        "the audit line must follow the verdict: audit {} vs verdict {verdict_seq}",
        accepted.0
    );
    let refused: Vec<&(u64, bool, Option<String>)> =
        audits.iter().filter(|(_, allowed, _)| !*allowed).collect();
    assert_eq!(refused.len(), 2, "{audits:?}");
    assert!(refused.iter().all(|(_, _, reason)| reason.is_some()), "{audits:?}");

    drop(k);
    std::fs::remove_dir_all(&dir).ok();
    std::fs::remove_dir_all(&work).ok();
}

// ---------- one question takes exactly one answer ----------

#[test]
fn concurrent_answers_take_effect_exactly_once() {
    let dir = tmpdir("q-race");
    let f = factory();
    f.push_script(long_running());
    let k = open(&dir, f);
    let ctl = k.control_session();
    let work = tmpdir("work-q-race");
    let (run, task) = run_task(&k, &ctl, &work, "q-race");
    let d = k.dispatch(&ctl, &task, IdempotencyKey::new("d-q-race")).unwrap();
    assert!(wait_for(
        || k.get_dispatch(&d).unwrap().status == DispatchStatus::Running,
        Duration::from_secs(3)
    ));

    // Many questions, each answered by several racers at the same instant: the
    // validity check has to sit inside the write, or a racing pair both takes
    // effect and the attempt receives two conflicting answers.
    const RACES: usize = 16;
    const RACERS: usize = 4;
    for round in 0..RACES {
        let q = k
            .ask_question(
                &ctl,
                &d,
                &format!("which file? {round}"),
                Duration::from_secs(30),
                IdempotencyKey::new(format!("ask-race-{round}")),
            )
            .unwrap();
        let version = k.question(&q).unwrap().version;

        // A spin gate, not a barrier: a futex wake hands the threads out one by
        // one, which would let the first answer finish before the next even
        // starts and hide a check that sits outside the write.
        let ready = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let go = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let mut threads = Vec::new();
        for body in ["answer-1", "answer-2", "answer-3", "answer-4"] {
            let kernel = k.clone();
            let session = k.observer_session();
            let question = q.clone();
            let ready = ready.clone();
            let go = go.clone();
            threads.push(std::thread::spawn(move || {
                ready.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                while !go.load(std::sync::atomic::Ordering::SeqCst) {
                    std::hint::spin_loop();
                }
                (body, kernel.answer_question(&session, &question, version, body))
            }));
        }
        while ready.load(std::sync::atomic::Ordering::SeqCst) < RACERS {
            std::hint::spin_loop();
        }
        go.store(true, std::sync::atomic::Ordering::SeqCst);
        let results: Vec<(&str, Result<(), KernelError>)> =
            threads.into_iter().map(|t| t.join().expect("answer thread")).collect();

        let accepted: Vec<&str> = results
            .iter()
            .filter(|(_, r)| r.is_ok())
            .map(|(body, _)| *body)
            .collect();
        let refused: Vec<&KernelError> = results.iter().filter_map(|(_, r)| r.as_ref().err()).collect();
        assert_eq!(accepted.len(), 1, "round {round}: one answer takes effect: {results:?}");
        assert_eq!(
            refused.len(),
            RACERS - 1,
            "round {round}: every racing answer is refused: {results:?}"
        );
        assert!(
            refused
                .iter()
                .all(|e| matches!(e, KernelError::Question(QuestionError::NotOpen(_)))),
            "round {round}: {refused:?}"
        );

        let record = k.question(&q).unwrap();
        assert_eq!(record.status, QuestionStatus::Answered);
        assert_eq!(record.answer.as_deref(), Some(accepted[0]), "round {round}");
    }

    // One answer per question reached the attempt — never two.
    let answers: Vec<MessageRecord> = k
        .messages_of_run(&run)
        .into_iter()
        .filter(|m| m.kind == MessageKind::Answer)
        .collect();
    assert_eq!(answers.len(), RACES, "one answer per question, never two");
    let mut answered: HashSet<QuestionId> = HashSet::new();
    for message in &answers {
        assert_eq!(message.dispatch.as_ref(), Some(&d));
        let question = message.question.clone().expect("an answer names its question");
        assert!(answered.insert(question), "a question carries exactly one answer");
    }
    assert_eq!(answered.len(), RACES);

    // Every refusal stays queryable.
    let refusals = RACES * (RACERS - 1);
    let late = k
        .events_since(EventCursor(0))
        .iter()
        .filter(|e| matches!(&e.event, KernelEvent::LateAnswerDropped { .. }))
        .count();
    assert_eq!(late, refusals, "each losing answer is audited as late");
    let denied = k
        .events_since(EventCursor(0))
        .iter()
        .filter(|e| {
            matches!(
                &e.event,
                KernelEvent::EntryAudited { op, allowed, .. } if op == "answer_question" && !*allowed
            )
        })
        .count();
    assert_eq!(denied, refusals, "each losing answer is audited as refused");

    drop(k);
    std::fs::remove_dir_all(&dir).ok();
    std::fs::remove_dir_all(&work).ok();
}

// ---------- turn boundary ----------

#[test]
fn an_instruction_delivered_to_a_waiting_attempt_resumes_its_turn() {
    let dir = tmpdir("turn-resume");
    let f = factory();
    f.push_script(vec![
        // Let the attempt reach Running before its turn ends.
        FakeStep::WaitThen { ms: 150, on_done: vec![] },
        FakeStep::Emit(vec![WorkerEvent::TurnEnded]),
        FakeStep::WaitThen {
            ms: 60_000,
            on_done: vec![
                WorkerEvent::Result {
                    outcome: DispatchOutcome::Succeeded { output: "resumed".into() },
                },
                WorkerEvent::Exited { code: Some(0) },
            ],
        },
    ]);
    let k = open(&dir, f.clone());
    let ctl = k.control_session();
    let work = tmpdir("work-turn-resume");
    let (run, task) = run_task(&k, &ctl, &work, "turn");
    let d = k.dispatch(&ctl, &task, IdempotencyKey::new("d-turn")).unwrap();
    assert!(wait_for(
        || k.get_dispatch(&d).unwrap().status == DispatchStatus::AwaitingInput,
        Duration::from_secs(5)
    ));
    assert_eq!(k.task(&task).unwrap().status, TaskStatus::AwaitingInput);

    k.send_message(
        &ctl,
        MessageDraft::to_dispatch(&run, &d, MessageKind::Instruction, "carry on"),
        IdempotencyKey::new("m-turn"),
    )
    .unwrap();
    let delivered = k
        .deliver_messages(&ctl, Recipient::Dispatch { dispatch: d.clone() }, 10)
        .unwrap();
    assert_eq!(delivered.len(), 1);

    // Delivering an instruction to a waiting attempt resumes its turn.
    assert_eq!(k.get_dispatch(&d).unwrap().status, DispatchStatus::Running);
    assert_eq!(k.task(&task).unwrap().status, TaskStatus::InProgress);
    assert!(has_event(&k, |e| matches!(
        e,
        KernelEvent::TurnResumed { dispatch } if *dispatch == d
    )));
    assert_eq!(f.deliveries().len(), 1);
    assert_eq!(f.deliveries()[0].body, "carry on");

    drop(k);
    std::fs::remove_dir_all(&dir).ok();
    std::fs::remove_dir_all(&work).ok();
}

// ---------- entry-layer audit (§13.16) ----------

/// §13.16: an entry that makes a call no mutating kernel entry point audited —
/// a read-only query, or a refusal the entry itself made — records exactly one
/// line through `audit_entry`. The role in the line is derived from the
/// session, never supplied by the caller, and the line is durable across a
/// restart of the same data directory.
#[test]
fn an_entry_layer_audit_line_takes_its_identity_from_the_session_and_survives_a_restart() {
    let dir = tmpdir("audit-entry");
    let f = factory();
    let k = open(&dir, f);
    let obs = k.observer_session();
    let ctl = k.control_session();
    let obs_id = obs.id.clone();
    let ctl_id = ctl.id.clone();

    let before = k.latest_cursor();
    k.audit_entry(&obs, "mcp_tool_call", "kernel_status", true, None)
        .unwrap();
    k.audit_entry(
        &ctl,
        "mcp_tool_call",
        "kernel_approve appr_1",
        false,
        Some("no valid MCP session".into()),
    )
    .unwrap();

    let lines: Vec<(String, String, SessionId, String, bool, Option<String>)> = k
        .events_since(before)
        .iter()
        .filter_map(|e| match &e.event {
            KernelEvent::EntryAudited {
                op,
                target,
                session,
                kind,
                allowed,
                reason,
            } => Some((
                op.clone(),
                target.clone(),
                session.clone(),
                kind.clone(),
                *allowed,
                reason.clone(),
            )),
            _ => None,
        })
        .collect();
    assert_eq!(lines.len(), 2, "{lines:?}");
    assert_eq!(lines[0].0, "mcp_tool_call");
    assert_eq!(lines[0].1, "kernel_status");
    assert_eq!(lines[0].2, obs_id);
    assert_eq!(lines[0].3, "observer");
    assert!(lines[0].4);
    assert_eq!(lines[0].5, None);
    assert_eq!(lines[1].0, "mcp_tool_call");
    assert_eq!(lines[1].1, "kernel_approve appr_1");
    assert_eq!(lines[1].2, ctl_id);
    assert_eq!(lines[1].3, "control");
    assert!(!lines[1].4);
    assert_eq!(lines[1].5.as_deref(), Some("no valid MCP session"));

    k.shutdown();
    obs.close();
    ctl.close();
    drop(k);
    assert!(wait_for(
        || Kernel::inspect_owner(&dir).is_none(),
        Duration::from_secs(5)
    ));

    // Same data directory, new owner: both lines are still there, in order.
    let k2 = open(&dir, factory());
    let again: Vec<(String, SessionId, String, bool, Option<String>)> = k2
        .events_since(EventCursor(0))
        .iter()
        .filter_map(|e| match &e.event {
            KernelEvent::EntryAudited {
                op,
                target,
                session,
                kind,
                allowed,
                reason,
            } if op == "mcp_tool_call" => Some((
                target.clone(),
                session.clone(),
                kind.clone(),
                *allowed,
                reason.clone(),
            )),
            _ => None,
        })
        .collect();
    assert_eq!(again.len(), 2, "{again:?}");
    assert_eq!(again[0].0, "kernel_status");
    assert_eq!(again[0].1, obs_id);
    assert_eq!(again[0].2, "observer");
    assert!(again[0].3);
    assert_eq!(again[1].0, "kernel_approve appr_1");
    assert_eq!(again[1].1, ctl_id);
    assert_eq!(again[1].2, "control");
    assert!(!again[1].3);
    assert_eq!(again[1].4.as_deref(), Some("no valid MCP session"));

    drop(k2);
    std::fs::remove_dir_all(&dir).ok();

}


/// A gate the test opens once the worker's `handled` ack is durable.
struct EagerGate {
    open: std::sync::Mutex<bool>,
    changed: std::sync::Condvar,
}

impl EagerGate {
    fn new() -> Self {
        Self {
            open: std::sync::Mutex::new(false),
            changed: std::sync::Condvar::new(),
        }
    }

    fn wait(&self) {
        let mut open = self.open.lock().unwrap();
        while !*open {
            open = self.changed.wait(open).unwrap();
        }
    }

    fn release(&self) {
        *self.open.lock().unwrap() = true;
        self.changed.notify_all();
    }
}

/// A backend that acknowledges handling *inside* the hand-off and only returns
/// once the test releases it, so the kernel's event pump is guaranteed to
/// apply the worker's ack before the delivering thread records its own.
struct EagerFactory {
    gate: Arc<EagerGate>,
}

struct EagerHandle {
    sink: WorkerEventSink,
    gate: Arc<EagerGate>,
}

impl WorkerHandle for EagerHandle {
    fn cancel(&self) {}
    fn deliver_message(&self, message: &MessageId, _body: &str) -> Result<(), String> {
        self.sink
            .emit(WorkerEvent::MessageHandled { message: message.clone() })
            .map_err(|_| "worker event channel closed".to_string())?;
        self.gate.wait();
        Ok(())
    }
}

impl AgentFactory for EagerFactory {
    fn id(&self) -> &str {
        "eager"
    }
    fn capabilities(&self) -> AgentCapabilities {
        caps()
    }
    fn spawn(&self, _spec: WorkerSpec, sink: WorkerEventSink) -> Result<Box<dyn WorkerHandle>, String> {
        let handle_sink = sink.clone();
        std::thread::spawn(move || {
            let _ = sink.emit(WorkerEvent::Status("up".into()));
            std::thread::sleep(Duration::from_secs(5));
        });
        Ok(Box::new(EagerHandle { sink: handle_sink, gate: self.gate.clone() }))
    }
}

fn eager_spec(dir: &Path) -> TaskSpec {
    TaskSpec {
        agent_factory: "eager".into(),
        ..task_spec(dir)
    }
}

#[test]
fn a_message_the_backend_handled_during_the_hand_off_is_still_reported_as_delivered() {
    let dir = tmpdir("mb-eager");
    let gate = Arc::new(EagerGate::new());
    let k = Kernel::open(&dir, vec![Arc::new(EagerFactory { gate: gate.clone() })], config()).unwrap();
    let ctl = k.control_session();
    let work = tmpdir("work-mb-eager");
    let run = k.create_run(&ctl, "goal", IdempotencyKey::new("run-eager")).unwrap();
    let task = k.add_task(&ctl, &run, eager_spec(&work), IdempotencyKey::new("task-eager")).unwrap();
    let d = k.dispatch(&ctl, &task, IdempotencyKey::new("d-eager")).unwrap();
    assert!(wait_for(
        || k.get_dispatch(&d).unwrap().status == DispatchStatus::Running,
        Duration::from_secs(3)
    ));

    let id = k
        .send_message(
            &ctl,
            MessageDraft::to_dispatch(&run, &d, MessageKind::Instruction, "keep going"),
            IdempotencyKey::new("m-eager"),
        )
        .unwrap();

    // The hand-off blocks until the worker's own ack is durable, so the record
    // is already terminal when the delivering thread takes the store lock.
    let deliver_thread = {
        let kernel = k.clone();
        let dispatch = d.clone();
        std::thread::spawn(move || {
            let session = kernel.observer_session();
            kernel.deliver_messages(&session, Recipient::Dispatch { dispatch }, 10).unwrap()
        })
    };
    let pump_won = wait_for(
        || k.message(&id).unwrap().state == MessageState::Handled,
        Duration::from_secs(3),
    );
    gate.release();
    let delivered = deliver_thread.join().unwrap();
    assert!(pump_won, "the pump must apply the worker's ack during the hand-off");

    // The message did reach the backend, so the caller is told — a lost
    // hand-off report is not a failed delivery.
    assert_eq!(delivered.len(), 1);
    assert_eq!(delivered[0].id, id);
    let m = k.message(&id).unwrap();
    assert_eq!(m.state, MessageState::Handled, "an ack that was recorded is never walked back");
    assert!(m.delivered_at_ms.is_some(), "delivery stays separately queryable");
    assert_eq!(m.delivery_attempts, 1);
    assert!(has_event(&k, |e| matches!(
        e,
        KernelEvent::MessageDelivered { message, attempts: 1 } if *message == id
    )));

    // A handled message is still deduped: it is never handed out again.
    assert!(k
        .deliver_messages(&ctl, Recipient::Dispatch { dispatch: d.clone() }, 10)
        .unwrap()
        .is_empty());

    drop(k);
    std::fs::remove_dir_all(&dir).ok();
    std::fs::remove_dir_all(&work).ok();
}