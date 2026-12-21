//! End-to-end tests for the operator entries (docs §13.1): an observer session
//! that addresses an existing run, answers an approval, redelivers mail, wakes
//! a coordinator and reads the cross-entry audit — both from a standalone
//! invocation and from the console of a live run.

use eb_kernel::*;
use eb_kernel_cli::{run, Io};
use serde_json::Value;
use std::io::{self, BufRead, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, Receiver};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

fn tmpdir(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "eb-kernel-operator-{tag}-{}-{}",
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

fn scope() -> ApprovalScope {
    ApprovalScope {
        tool_class: "fs.write".into(),
        path_prefix: Some(PathBuf::from("/tmp/operator-scope")),
        description: "operator test ask".into(),
    }
}

/// stdout that a feeder thread can read while the invocation is still running.
#[derive(Clone)]
struct SharedOut(Arc<Mutex<Vec<u8>>>);

impl Write for SharedOut {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(buf);
        Ok(buf.len())
    }
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

/// stdin fed line by line from another thread.
struct PipeReader {
    lines: Receiver<String>,
    pending: Vec<u8>,
    pos: usize,
}

impl PipeReader {
    fn new(lines: Receiver<String>) -> Self {
        Self { lines, pending: Vec::new(), pos: 0 }
    }
    fn refill(&mut self) -> io::Result<usize> {
        match self.lines.recv() {
            Ok(line) => {
                self.pending = line.into_bytes();
                self.pos = 0;
                Ok(self.pending.len())
            }
            Err(_) => Ok(0),
        }
    }
}

impl Read for PipeReader {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if self.pos >= self.pending.len() && self.refill()? == 0 {
            return Ok(0);
        }
        let n = buf.len().min(self.pending.len() - self.pos);
        buf[..n].copy_from_slice(&self.pending[self.pos..self.pos + n]);
        self.pos += n;
        Ok(n)
    }
}

impl BufRead for PipeReader {
    fn fill_buf(&mut self) -> io::Result<&[u8]> {
        if self.pos >= self.pending.len() && self.refill()? == 0 {
            return Ok(&[]);
        }
        Ok(&self.pending[self.pos..])
    }
    fn consume(&mut self, amount: usize) {
        self.pos += amount;
    }
}

fn text_of(out: &Arc<Mutex<Vec<u8>>>) -> String {
    String::from_utf8_lossy(&out.lock().unwrap()).to_string()
}

/// The value of `"<key>":"<prefix>…"` in a JSON line, e.g. `("approval", "appr_")`.
fn extract(text: &str, key: &str, prefix: &str) -> Option<String> {
    let needle = format!("\"{key}\":\"");
    let mut from = 0usize;
    while let Some(found) = text[from..].find(&needle) {
        let start = from + found + needle.len();
        let end = text[start..].find('"')? + start;
        let value = &text[start..end];
        if value.starts_with(prefix) {
            return Some(value.to_string());
        }
        from = end;
    }
    None
}

fn lines(text: &str) -> Vec<Value> {
    text.lines()
        .filter(|line| !line.trim().is_empty())
        .map(|line| serde_json::from_str::<Value>(line).unwrap_or_else(|e| panic!("not JSON: {line}: {e}")))
        .collect()
}

fn notes(text: &str) -> Vec<String> {
    lines(text)
        .into_iter()
        .filter(|value| value["cli"] == "note")
        .map(|value| value["detail"].as_str().unwrap_or_default().to_string())
        .collect()
}

fn operator_args(data: &Path, command: &str, extra: &[&str]) -> Vec<String> {
    let mut args: Vec<String> = vec![
        command.into(),
        "--data-dir".into(),
        data.to_string_lossy().to_string(),
    ];
    args.extend(extra.iter().map(|value| value.to_string()));
    args
}

fn invoke_operator(args: &[String]) -> (i32, String) {
    let mut out: Vec<u8> = Vec::new();
    let code = run(
        args,
        Io { out: &mut out, input: &mut "".as_bytes(), factories: Vec::new() },
    )
    .expect("an operator invocation must not fail on configuration");
    (code, String::from_utf8_lossy(&out).to_string())
}

// ---------- the console of a live run ----------

/// Create → mailbox query → approval answer → audit, all against one live run:
/// the control session runs the work, the operator console answers the ask on
/// a second, observer session, and the durable log shows both entries.
#[test]
fn an_operator_console_answers_a_live_ask_and_both_entries_are_audited() {
    let data = tmpdir("console-data");
    let work = tmpdir("console-work");
    let out = Arc::new(Mutex::new(Vec::new()));
    let (stdin_tx, stdin_rx) = mpsc::channel::<String>();

    let feeder = {
        let out = out.clone();
        std::thread::spawn(move || {
            let deadline = Instant::now() + Duration::from_secs(20);
            let (mut approval, mut run) = (None, None);
            while Instant::now() < deadline && (approval.is_none() || run.is_none()) {
                let text = text_of(&out);
                approval = approval.or_else(|| extract(&text, "approval", "appr_"));
                run = run.or_else(|| extract(&text, "run", "run_"));
                std::thread::sleep(Duration::from_millis(10));
            }
            let (Some(approval), Some(run)) = (approval, run) else {
                return;
            };
            for command in [
                "mailbox".to_string(),
                "audit --op create_run".to_string(),
                format!("approve --approval {approval} --verdict allow"),
                // A second answer must be refused: an approval is answered once.
                format!("approve --approval {approval} --verdict allow"),
                "audit --op respond_approval".to_string(),
                format!("wake --run {run} --reason console"),
            ] {
                let _ = stdin_tx.send(format!("{command}\n"));
            }
        })
    };

    let factory = Arc::new(FakeFactory::new(caps()));
    factory.push_script(vec![
        FakeStep::Emit(vec![WorkerEvent::Mailbox {
            kind: MessageKind::Status,
            body: "worker note for the coordinator".into(),
        }]),
        FakeStep::Ask(scope()),
        FakeStep::Emit(vec![
            WorkerEvent::Result {
                outcome: DispatchOutcome::Succeeded { output: "done".into() },
            },
            WorkerEvent::Exited { code: Some(0) },
        ]),
    ]);

    let mut writer = SharedOut(out.clone());
    let mut reader = PipeReader::new(stdin_rx);
    let args: Vec<String> = [
        "--data-dir",
        data.to_str().unwrap(),
        "--workdir",
        work.to_str().unwrap(),
        "--prompt",
        "do the thing",
        "--factory",
        "fake",
        "--requires-approval",
        "--operator-stdin",
        "--cancel-grace-ms",
        "300",
        "--timeout-ms",
        "20000",
    ]
    .iter()
    .map(|value| value.to_string())
    .collect();
    let code = run(
        &args,
        Io { out: &mut writer, input: &mut reader, factories: vec![factory] },
    )
    .expect("the run must not fail on configuration");
    feeder.join().unwrap();

    let text = text_of(&out);
    assert_eq!(code, 0, "{text}");
    assert!(text.contains("\"decision\":\"Allow\""), "the answer must be durable: {text}");

    // The mailbox query saw the worker's durable message.
    let messages: Vec<Value> = lines(&text)
        .into_iter()
        .filter(|value| value["cli"] == "message")
        .collect();
    assert!(
        messages
            .iter()
            .any(|m| m["record"]["body"] == "worker note for the coordinator"),
        "{text}"
    );

    // The same log holds both entries: the run's control session and the
    // console's observer session, each bound to its own session id.
    let audit: Vec<Value> = lines(&text)
        .into_iter()
        .filter(|value| value["cli"] == "audit")
        .collect();
    let control = audit
        .iter()
        .find(|a| a["op"] == "create_run" && a["kind"] == "control")
        .unwrap_or_else(|| panic!("no control entry in {text}"));
    let operator = audit
        .iter()
        .find(|a| a["op"] == "respond_approval" && a["kind"] == "observer")
        .unwrap_or_else(|| panic!("no observer entry in {text}"));
    assert_eq!(control["allowed"], true, "{text}");
    assert_eq!(operator["allowed"], true, "{text}");
    assert_ne!(control["session"], operator["session"], "{text}");

    // The second answer is refused by the kernel, and the refusal is visible.
    assert!(
        notes(&text)
            .iter()
            .any(|note| note.contains("could not answer approval")),
        "{text}"
    );

    cleanup(&[&data, &work]);
}

/// §13.15: the CLI `approve` entry audits its own short-circuit refusals
/// (missing flags, unknown approval), while an accepted answer delegates to
/// `respond_approval` and leaves exactly that one accepted audit line.
#[test]
fn approve_short_circuits_are_audited_and_a_normal_answer_delegates() {
    let data = tmpdir("approve-audit-data");
    let work = tmpdir("approve-audit-work");
    let factory = Arc::new(FakeFactory::new(caps()));
    factory.push_script(vec![
        FakeStep::Ask(scope()),
        FakeStep::AskQuestion("hold the attempt open".into()),
        FakeStep::Emit(vec![
            WorkerEvent::Result {
                outcome: DispatchOutcome::Succeeded { output: "done".into() },
            },
            WorkerEvent::Exited { code: Some(0) },
        ]),
    ]);
    let kernel = Kernel::open(&data, vec![factory], KernelConfig::default()).unwrap();
    let ctl = kernel.control_session();
    let obs = kernel.observer_session();
    let (_, task) = pending_run(&kernel, &ctl, &work, "approve-audit");
    kernel
        .dispatch(&ctl, &task, IdempotencyKey::new("d-approve-audit"))
        .unwrap();
    let deadline = Instant::now() + Duration::from_secs(5);
    let appr = loop {
        if let Some(appr) = kernel.list_pending_approvals(&obs).into_iter().next() {
            break appr;
        }
        assert!(Instant::now() < deadline, "the ask must become pending");
        std::thread::sleep(Duration::from_millis(10));
    };

    let mut out = Vec::new();
    let missing_flags = eb_kernel_cli::operator::Request {
        command: eb_kernel_cli::operator::Command::Approve,
        ..Default::default()
    };
    let code = eb_kernel_cli::operator::execute(&kernel, &obs, &missing_flags, &mut out);
    let text = String::from_utf8_lossy(&out).to_string();
    assert_eq!(code, 1, "{text}");
    assert!(text.contains("approve needs --approval and --verdict"), "{text}");

    out.clear();
    let missing_id = ApprovalId::new();
    let unknown = eb_kernel_cli::operator::Request {
        command: eb_kernel_cli::operator::Command::Approve,
        approval: Some(missing_id.clone()),
        verdict: Some(true),
        ..Default::default()
    };
    let code = eb_kernel_cli::operator::execute(&kernel, &obs, &unknown, &mut out);
    let text = String::from_utf8_lossy(&out).to_string();
    assert_eq!(code, 1, "{text}");
    assert!(text.contains(&format!("approval {missing_id} not found")), "{text}");
    assert_eq!(
        kernel.approval(&appr.id).unwrap().status,
        ApprovalStatus::Pending,
        "a short-circuited refusal must not mutate any approval"
    );

    out.clear();
    let answer = eb_kernel_cli::operator::Request {
        command: eb_kernel_cli::operator::Command::Approve,
        approval: Some(appr.id.clone()),
        verdict: Some(true),
        ..Default::default()
    };
    let code = eb_kernel_cli::operator::execute(&kernel, &obs, &answer, &mut out);
    let text = String::from_utf8_lossy(&out).to_string();
    assert_eq!(code, 0, "{text}");
    assert_eq!(kernel.approval(&appr.id).unwrap().status, ApprovalStatus::Granted);

    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        if let Some(question) = kernel.open_questions().into_iter().next() {
            kernel
                .answer_question(&ctl, &question.id, question.version, "go")
                .unwrap();
            break;
        }
        assert!(Instant::now() < deadline, "the worker must ask to be released");
        std::thread::sleep(Duration::from_millis(10));
    }
    let deadline = Instant::now() + Duration::from_secs(5);
    while kernel.task(&task).map(|t| t.status != TaskStatus::Settled).unwrap_or(true) {
        assert!(Instant::now() < deadline, "the answered task must settle");
        std::thread::sleep(Duration::from_millis(10));
    }

    let audits: Vec<(String, String, String, bool, Option<String>)> = kernel
        .events_since(EventCursor(0))
        .into_iter()
        .filter_map(|persisted| match persisted.event {
            KernelEvent::EntryAudited { op, target, kind, allowed, reason, .. } => {
                Some((op, target, kind, allowed, reason))
            }
            _ => None,
        })
        .collect();
    let approve: Vec<_> = audits
        .iter()
        .filter(|(op, ..)| op == "approve")
        .collect();
    assert_eq!(approve.len(), 2, "{approve:?}");
    assert_eq!(approve[0].1, "", "{approve:?}");
    assert_eq!(approve[0].2, "observer", "{approve:?}");
    assert!(!approve[0].3, "{approve:?}");
    assert!(
        approve[0]
            .4
            .as_deref()
            .is_some_and(|reason| reason.contains("approve needs")),
        "{approve:?}"
    );
    assert_eq!(approve[1].1, missing_id.to_string(), "{approve:?}");
    assert_eq!(approve[1].2, "observer", "{approve:?}");
    assert!(!approve[1].3, "{approve:?}");
    assert!(
        approve[1]
            .4
            .as_deref()
            .is_some_and(|reason| reason.contains("not found")),
        "{approve:?}"
    );

    let respond: Vec<_> = audits
        .iter()
        .filter(|(op, ..)| op == "respond_approval")
        .collect();
    assert_eq!(respond.len(), 1, "{respond:?}");
    assert_eq!(respond[0].1, appr.id.to_string(), "{respond:?}");
    assert_eq!(respond[0].2, "observer", "{respond:?}");
    assert!(respond[0].3, "{respond:?}");
    assert!(respond[0].4.is_none(), "{respond:?}");

    drop(obs);
    drop(ctl);
    kernel.shutdown();
    cleanup(&[&data, &work]);
}

// ---------- standalone operator entries ----------

/// A crashed owner leaves an `Active` run, mail for its coordinator and a lock
/// nobody holds. A standalone operator invocation takes the directory over as
/// the new owner, redelivers the unprocessed mail, writes one wake marker, and
/// a repeat of the same command replays that marker instead of writing a
/// second one.
#[test]
fn a_standalone_wake_redelivers_mail_and_replays_its_marker() {
    let data = tmpdir("wake-data");

    let kernel = Kernel::open(&data, Vec::new(), KernelConfig::default()).unwrap();
    let ctl = kernel.control_session();
    let run_id = kernel
        .create_run(&ctl, "crashed run", IdempotencyKey::new("wake-run"))
        .unwrap();
    // A task nobody dispatched keeps the run `Active`, which is what a wake
    // needs: a run that is over is never woken.
    kernel
        .add_task(
            &ctl,
            &run_id,
            TaskSpec {
                prompt: "p".into(),
                workdir: data.clone(),
                agent_factory: "fake".into(),
                read_only: true,
                requires_approval: false,
                legacy_grant: None,
                meta: Value::Null,
            },
            IdempotencyKey::new("wake-task"),
        )
        .unwrap();
    // The mail a coordinator must still be able to read after a restart.
    let message = kernel
        .send_message(
            &ctl,
            MessageDraft::to_coordinator(&run_id, MessageKind::Status, "unprocessed note"),
            IdempotencyKey::new("wake-mail"),
        )
        .unwrap();
    assert!(kernel.message(&message).is_some());

    // The owner dies: nothing is shut down, so no run is cancelled, and the
    // lock left behind names a pid that cannot be alive.
    std::mem::forget(ctl);
    std::mem::forget(kernel);
    std::fs::write(
        data.join("owner.lock"),
        serde_json::to_string(&OwnerInfo {
            owner_id: "own_crashed".into(),
            pid: 0x3fff_ffff,
            started_at_ms: 1,
            protocol_version: PROTOCOL_VERSION,
        })
        .unwrap(),
    )
    .unwrap();

    let args = operator_args(&data, "wake", &["--run", run_id.as_str(), "--reason", "restart"]);
    let (code, first) = invoke_operator(&args);
    assert_eq!(code, 0, "{first}");
    assert!(
        first.contains("redelivered 1 message(s)"),
        "the coordinator's unprocessed mail must come back: {first}"
    );
    let wake_id = extract(&first, "wake", "msg_").expect("a wake marker id");
    assert!(first.contains("wrote wake marker"), "{first}");

    let (code, second) = invoke_operator(&args);
    assert_eq!(code, 0, "{second}");
    assert_eq!(
        extract(&second, "wake", "msg_").as_deref(),
        Some(wake_id.as_str()),
        "the same key must replay the same marker: {second}"
    );

    // One marker, not two; and a wake never dispatches anything.
    let (code, mailbox) = invoke_operator(&operator_args(&data, "mailbox", &["--kind", "wake"]));
    assert_eq!(code, 0, "{mailbox}");
    let markers = lines(&mailbox)
        .into_iter()
        .filter(|value| value["cli"] == "message")
        .count();
    assert_eq!(markers, 1, "{mailbox}");
    let (code, audit) = invoke_operator(&operator_args(&data, "audit", &["--op", "dispatch"]));
    assert_eq!(code, 0, "{audit}");
    assert!(
        !lines(&audit).iter().any(|value| value["cli"] == "audit"),
        "an operator wake must not dispatch: {audit}"
    );

    cleanup(&[&data]);
}

/// A standalone entry is a client of the one owner: while another owner holds
/// the directory it is refused, and it says who holds it.
#[test]
fn a_standalone_entry_is_refused_while_another_owner_holds_the_directory() {
    let data = tmpdir("conflict-data");
    let owner = Kernel::open(&data, Vec::new(), KernelConfig::default()).unwrap();

    let mut out: Vec<u8> = Vec::new();
    let error = run(
        &operator_args(&data, "mailbox", &[]),
        Io { out: &mut out, input: &mut "".as_bytes(), factories: Vec::new() },
    )
    .unwrap_err();
    assert!(error.contains("already owned"), "{error}");

    drop(owner);
    cleanup(&[&data]);
}

/// The mailbox query filters by state, kind, run and dispatch, and a query
/// reads the durable record rather than a lossy queue.
#[test]
fn the_mailbox_query_filters_by_state_kind_run_and_dispatch() {
    let data = tmpdir("filter-data");
    let kernel = Kernel::open(&data, Vec::new(), KernelConfig::default()).unwrap();
    let ctl = kernel.control_session();
    let run_id = kernel
        .create_run(&ctl, "filter run", IdempotencyKey::new("filter-run"))
        .unwrap();
    kernel
        .add_task(
            &ctl,
            &run_id,
            TaskSpec {
                prompt: "p".into(),
                workdir: data.clone(),
                agent_factory: "fake".into(),
                read_only: true,
                requires_approval: false,
                legacy_grant: None,
                meta: Value::Null,
            },
            IdempotencyKey::new("filter-task"),
        )
        .unwrap();
    kernel
        .send_message(
            &ctl,
            MessageDraft::to_coordinator(&run_id, MessageKind::Status, "kept"),
            IdempotencyKey::new("filter-kept"),
        )
        .unwrap();
    let handled = kernel
        .send_message(
            &ctl,
            MessageDraft::to_coordinator(&run_id, MessageKind::Instruction, "dropped later"),
            IdempotencyKey::new("filter-handled"),
        )
        .unwrap();
    kernel.mark_handled(&ctl, &handled).unwrap();
    drop(ctl);
    drop(kernel);

    let (code, open) = invoke_operator(&operator_args(&data, "mailbox", &["--state", "open"]));
    assert_eq!(code, 0, "{open}");
    let bodies: Vec<String> = lines(&open)
        .into_iter()
        .filter(|value| value["cli"] == "message")
        .map(|value| value["record"]["body"].as_str().unwrap_or_default().to_string())
        .collect();
    assert_eq!(bodies, vec!["kept".to_string()], "{open}");

    let (code, handled_only) =
        invoke_operator(&operator_args(&data, "mailbox", &["--state", "handled"]));
    assert_eq!(code, 0, "{handled_only}");
    assert!(handled_only.contains("dropped later"), "{handled_only}");

    let (code, by_kind) =
        invoke_operator(&operator_args(&data, "mailbox", &["--kind", "instruction"]));
    assert_eq!(code, 0, "{by_kind}");
    assert!(by_kind.contains("dropped later") && !by_kind.contains("\"kept\""), "{by_kind}");

    let (code, by_run) =
        invoke_operator(&operator_args(&data, "mailbox", &["--run", run_id.as_str()]));
    assert_eq!(code, 0, "{by_run}");
    assert!(by_run.contains("\"count\":2"), "{by_run}");

    let (code, other_run) = invoke_operator(&operator_args(
        &data,
        "mailbox",
        &["--run", RunId::new().as_str()],
    ));
    assert_eq!(code, 0, "{other_run}");
    assert!(other_run.contains("\"count\":0"), "{other_run}");

    cleanup(&[&data]);
}

/// An operator invocation is an observer: it never adopts a run, so it must
/// not cancel one. The run stays exactly as it was.
#[test]
fn an_operator_invocation_cancels_nothing_it_does_not_own() {
    let data = tmpdir("observer-data");
    let kernel = Kernel::open(&data, Vec::new(), KernelConfig::default()).unwrap();
    let ctl = kernel.control_session();
    let run_id = kernel
        .create_run(&ctl, "observer run", IdempotencyKey::new("observer-run"))
        .unwrap();
    let _ = kernel
        .add_task(
            &ctl,
            &run_id,
            TaskSpec {
                prompt: "p".into(),
                workdir: data.clone(),
                agent_factory: "fake".into(),
                read_only: true,
                requires_approval: false,
                legacy_grant: None,
                meta: Value::Null,
            },
            IdempotencyKey::new("observer-task"),
        )
        .unwrap();
    std::mem::forget(ctl);
    std::mem::forget(kernel);
    std::fs::write(
        data.join("owner.lock"),
        serde_json::to_string(&OwnerInfo {
            owner_id: "own_crashed".into(),
            pid: 0x3fff_ffff,
            started_at_ms: 1,
            protocol_version: PROTOCOL_VERSION,
        })
        .unwrap(),
    )
    .unwrap();

    let (code, _) = invoke_operator(&operator_args(&data, "mailbox", &[]));
    assert_eq!(code, 0);

    // The next owner reads the run back: an operator query cancelled nothing.
    let kernel = Kernel::open(&data, Vec::new(), KernelConfig::default()).unwrap();
    let record = kernel.run(&run_id).expect("the run is still there");
    assert_eq!(record.status, RunStatus::Active, "an observer must not cancel a run");
    drop(kernel);

    cleanup(&[&data]);
}

// ---------- cancel ----------

fn pending_run(
    kernel: &Kernel,
    ctl: &SessionHandle,
    data: &Path,
    key: &str,
) -> (RunId, TaskId) {
    let run = kernel
        .create_run(ctl, key, IdempotencyKey::new(format!("{key}-run")))
        .unwrap();
    let task = kernel
        .add_task(
            ctl,
            &run,
            TaskSpec {
                prompt: "p".into(),
                workdir: data.to_path_buf(),
                agent_factory: "fake".into(),
                read_only: true,
                requires_approval: false,
                legacy_grant: None,
                meta: Value::Null,
            },
            IdempotencyKey::new(format!("{key}-task")),
        )
        .unwrap();
    (run, task)
}

/// `cancel --run` stops exactly the named run, and `cancel --all` sweeps the
/// remaining live runs without counting or failing on one already terminal.
#[test]
fn a_standalone_cancel_targets_one_run_or_every_live_run() {
    let data = tmpdir("cancel-data");
    let kernel = Kernel::open(&data, Vec::new(), KernelConfig::default()).unwrap();
    let ctl = kernel.control_session();
    let (named, _) = pending_run(&kernel, &ctl, &data, "named");
    let (other, _) = pending_run(&kernel, &ctl, &data, "other");
    std::mem::forget(ctl);
    std::mem::forget(kernel);
    std::fs::write(
        data.join("owner.lock"),
        serde_json::to_string(&OwnerInfo {
            owner_id: "own_crashed".into(),
            pid: 0x3fff_ffff,
            started_at_ms: 1,
            protocol_version: PROTOCOL_VERSION,
        })
        .unwrap(),
    )
    .unwrap();

    let (code, first) =
        invoke_operator(&operator_args(&data, "cancel", &["--run", named.as_str()]));
    assert_eq!(code, 0, "{first}");
    assert!(first.contains("\"command\":\"cancel\""), "{first}");
    assert!(first.contains("\"kind\":\"run\""), "{first}");
    assert!(first.contains("\"count\":1"), "{first}");

    // Reopening proves only the named run was cancelled.
    {
        let kernel = Kernel::open(&data, Vec::new(), KernelConfig::default()).unwrap();
        assert_eq!(kernel.run(&named).unwrap().status, RunStatus::Cancelled);
        assert_eq!(kernel.run(&other).unwrap().status, RunStatus::Active);
    }

    // Now --all sweeps `other`; the terminal `named` run is skipped, not an error.
    let (code, all) = invoke_operator(&operator_args(&data, "cancel", &["--all"]));
    assert_eq!(code, 0, "{all}");
    assert!(all.contains("\"kind\":\"all\""), "{all}");
    assert!(all.contains("\"ok\":true"), "{all}");
    assert!(all.contains("\"count\":1"), "{all}");
    assert!(all.contains(other.as_str()), "{all}");
    assert!(!all.contains(named.as_str()), "a terminal run must be skipped: {all}");

    let kernel = Kernel::open(&data, Vec::new(), KernelConfig::default()).unwrap();
    assert_eq!(kernel.run(&named).unwrap().status, RunStatus::Cancelled);
    assert_eq!(kernel.run(&other).unwrap().status, RunStatus::Cancelled);
    let cancelled_runs: Vec<String> = kernel
        .events_since(EventCursor(0))
        .into_iter()
        .filter_map(|persisted| match persisted.event {
            KernelEvent::EntryAudited { op, target, kind, allowed, .. }
                if op == "cancel_run" && kind == "observer" && allowed =>
            {
                Some(target)
            }
            _ => None,
        })
        .collect();
    assert!(cancelled_runs.contains(&named.to_string()), "{cancelled_runs:?}");
    assert!(cancelled_runs.contains(&other.to_string()), "{cancelled_runs:?}");
    drop(kernel);

    cleanup(&[&data]);
}

/// `cancel --dispatch` maps onto the kernel's single-dispatch cancel, leaving
/// the observer session and kernel audit rules intact.
#[test]
fn a_cancel_dispatch_command_targets_only_the_named_dispatch() {
    let data = tmpdir("cancel-dispatch-data");
    let factory = Arc::new(FakeFactory::new(caps()));
    factory.push_script(vec![FakeStep::WaitThen {
        ms: 10_000,
        on_done: vec![WorkerEvent::Exited { code: Some(0) }],
    }]);
    let kernel = Kernel::open(&data, vec![factory], KernelConfig::default()).unwrap();
    let ctl = kernel.control_session();
    let (run, task) = pending_run(&kernel, &ctl, &data, "dispatch");
    let dispatch = kernel
        .dispatch(&ctl, &task, IdempotencyKey::new("cancel-dispatch"))
        .unwrap();

    let observer = kernel.observer_session();
    let request = eb_kernel_cli::operator::Request {
        command: eb_kernel_cli::operator::Command::Cancel,
        dispatch: Some(dispatch.clone()),
        ..Default::default()
    };
    // Cancellation is recorded synchronously as CancelRequested, but the
    // worker exit that settles it arrives asynchronously on the driver thread.
    // Subscribe before issuing it and wait for the durable transition event
    // instead of reading the status at an arbitrary instant.
    let reader = kernel.subscribe();
    let cursor_before = kernel.latest_cursor().0;
    let mut out: Vec<u8> = Vec::new();
    let code = eb_kernel_cli::operator::execute(&kernel, &observer, &request, &mut out);
    let text = String::from_utf8_lossy(&out).to_string();
    assert_eq!(code, 0, "{text}");
    assert!(text.contains("\"kind\":\"dispatch\""), "{text}");

    let deadline = Instant::now() + Duration::from_secs(5);
    let settled = loop {
        let remaining = deadline.saturating_duration_since(Instant::now());
        assert!(
            !remaining.is_zero(),
            "timed out waiting for dispatch {dispatch} to converge to Cancelled; events: {:?}",
            kernel
                .events_since(EventCursor(cursor_before))
                .into_iter()
                .map(|persisted| persisted.event)
                .collect::<Vec<_>>()
        );
        match reader.recv_timeout(remaining) {
            Ok(LiveItem::Event(persisted)) => {
                if let KernelEvent::DispatchTransition {
                    dispatch: settled_dispatch,
                    to: DispatchStatus::Cancelled,
                    ..
                } = &persisted.event
                {
                    if settled_dispatch == &dispatch {
                        break persisted;
                    }
                }
            }
            Ok(LiveItem::Gap { dropped }) => {
                // A lagging subscriber skips nothing durable: check the log
                // from the cursor and keep waiting for the live event if the
                // transition has not landed yet.
                if let Some(settled) = kernel
                    .events_since(EventCursor(cursor_before))
                    .into_iter()
                    .find(|persisted| {
                        matches!(
                            &persisted.event,
                            KernelEvent::DispatchTransition {
                                dispatch: settled_dispatch,
                                to: DispatchStatus::Cancelled,
                                ..
                            } if settled_dispatch == &dispatch
                        )
                    })
                {
                    break settled;
                }
                let _ = dropped;
            }
            Err(err) => panic!(
                "waiting for dispatch {dispatch} Cancelled failed: {err}; output: {text}"
            ),
        }
    };
    assert!(settled.next_cursor().0 > cursor_before);
    assert_eq!(
        kernel.get_dispatch(&dispatch).unwrap().status,
        DispatchStatus::Cancelled,
        "{text}"
    );
    assert!(
        kernel.events_since(EventCursor(0)).into_iter().any(|persisted| matches!(
            persisted.event,
            KernelEvent::EntryAudited { ref op, ref target, ref kind, allowed: true, .. }
                if op == "cancel_dispatch" && kind == "observer" && target == dispatch.as_str()
        )),
        "the kernel must audit the observer's dispatch cancel"
    );
    // The run itself is untouched: only the named dispatch was cancelled.
    assert_ne!(kernel.run(&run).unwrap().status, RunStatus::Cancelled);

    observer.close();
    ctl.close();
    drop(kernel);
    cleanup(&[&data]);
}

// ---------- usage ----------

#[test]
fn operator_usage_errors_are_reported_before_anything_is_opened() {
    for (args, needle) in [
        (vec!["approve"], "approve needs --approval"),
        (vec!["approve", "--approval", "appr_1"], "approve needs --verdict"),
        (vec!["wake"], "wake needs --run"),
        (vec!["cancel"], "cancel needs --run, --dispatch, or --all"),
        (vec!["cancel", "--all", "--run", "run_1"], "cancel takes exactly one"),
        (vec!["cancel", "--all=yes"], "--all takes no value"),
        (vec!["mailbox", "--state", "soon"], "--state must be"),
        (vec!["mailbox", "--run", "task_1"], "--run needs an id"),
        (vec!["mailbox", "--nope"], "unknown operator flag"),
        (vec!["nonsense"], "unknown command"),
    ] {
        let mut out: Vec<u8> = Vec::new();
        let error = run(
            &args.iter().map(|value| value.to_string()).collect::<Vec<_>>(),
            Io { out: &mut out, input: &mut "".as_bytes(), factories: Vec::new() },
        )
        .unwrap_err();
        assert!(error.contains(needle), "{args:?}: {error}");
    }
}

#[test]
fn an_operator_command_needs_a_data_dir() {
    let mut out: Vec<u8> = Vec::new();
    let error = run(
        &["mailbox".to_string()],
        Io { out: &mut out, input: &mut "".as_bytes(), factories: Vec::new() },
    )
    .unwrap_err();
    assert!(error.contains("--data-dir is required"), "{error}");
}

#[test]
fn the_operator_console_and_the_approval_policy_cannot_both_read_stdin() {
    let dir = tmpdir("both-stdin");
    let mut out: Vec<u8> = Vec::new();
    let error = run(
        &[
            "--data-dir".into(),
            dir.to_string_lossy().to_string(),
            "--workdir".into(),
            dir.to_string_lossy().to_string(),
            "--prompt".into(),
            "hi".into(),
            "--approval".into(),
            "stdin".into(),
            "--operator-stdin".into(),
        ],
        Io { out: &mut out, input: &mut "".as_bytes(), factories: Vec::new() },
    )
    .unwrap_err();
    assert!(error.contains("both read stdin"), "{error}");
    cleanup(&[&dir]);
}

fn cleanup(dirs: &[&Path]) {
    for dir in dirs {
        std::fs::remove_dir_all(dir).ok();
    }
}
