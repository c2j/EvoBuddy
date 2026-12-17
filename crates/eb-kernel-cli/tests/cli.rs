//! End-to-end CLI tests. The kernel APIs are reused as-is; a scripted
//! `FakeFactory` stands in for an agent process so the entry point's own
//! sequencing (lock → run → task → dispatch → stream → answer → cancel →
//! shutdown) is what gets exercised.

use eb_kernel::*;
use eb_kernel_cli::{run, Io};
use serde_json::Value;
use std::path::{Path, PathBuf};
use std::sync::Arc;

fn tmpdir(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "eb-kernel-cli-{tag}-{}-{}",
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

fn ok_script() -> Vec<FakeStep> {
    vec![FakeStep::Emit(vec![
        WorkerEvent::Status("fake worker started".into()),
        WorkerEvent::Result {
            outcome: DispatchOutcome::Succeeded { output: "done".into() },
        },
        WorkerEvent::Exited { code: Some(0) },
    ])]
}

fn ask_script(scope: ApprovalScope) -> Vec<FakeStep> {
    vec![
        FakeStep::Ask(scope),
        FakeStep::Emit(vec![
            WorkerEvent::Result {
                outcome: DispatchOutcome::Succeeded { output: "done".into() },
            },
            WorkerEvent::Exited { code: Some(0) },
        ]),
    ]
}

fn scope() -> ApprovalScope {
    ApprovalScope {
        tool_class: "fs.write".into(),
        path_prefix: Some(PathBuf::from("/tmp/cli-scope")),
        description: "cli test ask".into(),
    }
}

struct Run {
    code: i32,
    out: Vec<u8>,
}

impl Run {
    fn lines(&self) -> Vec<Value> {
        String::from_utf8_lossy(&self.out)
            .lines()
            .filter(|line| !line.trim().is_empty())
            .map(|line| {
                serde_json::from_str::<Value>(line)
                    .unwrap_or_else(|error| panic!("not JSON: {line}: {error}"))
            })
            .collect()
    }

    fn summary(&self) -> Value {
        self.lines()
            .into_iter()
            .find(|value| value["cli"] == "summary")
            .expect("a summary line")
    }

    fn notes(&self) -> Vec<String> {
        self.lines()
            .into_iter()
            .filter(|value| value["cli"] == "note" || value["cli"] == "ask")
            .map(|value| value["detail"].as_str().unwrap_or_default().to_string())
            .collect()
    }

    fn event_types(&self) -> Vec<String> {
        self.lines()
            .into_iter()
            .filter(|value| value.get("type").is_some())
            .map(|value| value["type"].as_str().unwrap_or_default().to_string())
            .collect()
    }

    fn text(&self) -> String {
        String::from_utf8_lossy(&self.out).to_string()
    }
}

fn invoke(
    data: &Path,
    work: &Path,
    extra: &[&str],
    script: Vec<FakeStep>,
    input: &str,
) -> Run {
    let mut args: Vec<String> = vec![
        "--data-dir".into(),
        data.to_string_lossy().to_string(),
        "--workdir".into(),
        work.to_string_lossy().to_string(),
        "--prompt".into(),
        "do the thing".into(),
        "--factory".into(),
        "fake".into(),
        "--cancel-grace-ms".into(),
        "300".into(),
    ];
    args.extend(extra.iter().map(|value| value.to_string()));
    invoke_raw(args, vec![script], input)
}

fn invoke_raw(args: Vec<String>, scripts: Vec<Vec<FakeStep>>, input: &str) -> Run {
    let factory = Arc::new(FakeFactory::new(caps()));
    for script in scripts {
        factory.push_script(script);
    }
    let mut out: Vec<u8> = Vec::new();
    let code = run(
        &args,
        Io {
            out: &mut out,
            input: &mut input.as_bytes(),
            factories: vec![factory],
        },
    )
    .expect("the CLI must not fail on configuration");
    Run { code, out }
}

fn cleanup(dirs: &[&Path]) {
    for dir in dirs {
        std::fs::remove_dir_all(dir).ok();
    }
}

// ---------- happy path ----------

#[test]
fn a_headless_run_streams_events_and_exits_zero() {
    let data = tmpdir("ok-data");
    let work = tmpdir("ok-work");
    let result = invoke(&data, &work, &[], ok_script(), "");

    assert_eq!(result.code, 0, "{}", result.text());
    let summary = result.summary();
    assert_eq!(summary["dispatches"][0]["status"], "Succeeded");
    assert_eq!(summary["dispatches"][0]["outcome"]["outcome"], "succeeded");
    assert_eq!(summary["dispatches"][0]["worker_status"], "Exited");
    assert_eq!(summary["timed_out"], false);

    let types = result.event_types();
    for expected in ["run_created", "task_added", "dispatch_intent", "dispatch_settled"] {
        assert!(types.iter().any(|t| t == expected), "missing {expected} in {types:?}");
    }
    assert!(result.text().contains("fake worker started"));
    // The durable log is the stream source, so it exists and is non-empty.
    assert!(data.join("events.jsonl").exists());
    assert!(data.join("state.json").exists());

    cleanup(&[&data, &work]);
}

#[test]
fn a_failing_worker_exits_one() {
    let data = tmpdir("fail-data");
    let work = tmpdir("fail-work");
    let script = vec![FakeStep::Emit(vec![
        WorkerEvent::Result {
            outcome: DispatchOutcome::Failed { reason: "backend said no".into() },
        },
        WorkerEvent::Exited { code: Some(1) },
    ])];
    let result = invoke(&data, &work, &[], script, "");

    assert_eq!(result.code, 1, "{}", result.text());
    assert_eq!(result.summary()["dispatches"][0]["status"], "Failed");
    assert_eq!(result.summary()["dispatches"][0]["outcome"]["reason"], "backend said no");

    cleanup(&[&data, &work]);
}

// ---------- approvals ----------

#[test]
fn an_approval_is_answered_by_the_allow_policy() {
    let data = tmpdir("allow-data");
    let work = tmpdir("allow-work");
    let result = invoke(
        &data,
        &work,
        &["--requires-approval", "--approval", "allow"],
        ask_script(scope()),
        "",
    );

    assert_eq!(result.code, 0, "{}", result.text());
    assert!(
        result.text().contains("\"decision\":\"Allow\""),
        "the answer must be durable: {}",
        result.text()
    );
    assert!(result.notes().iter().any(|note| note.contains("answered approval")));

    cleanup(&[&data, &work]);
}

#[test]
fn an_approval_is_answered_by_the_deny_policy() {
    let data = tmpdir("deny-data");
    let work = tmpdir("deny-work");
    let result = invoke(
        &data,
        &work,
        &["--requires-approval", "--approval", "deny"],
        ask_script(scope()),
        "",
    );

    assert_eq!(result.code, 0, "{}", result.text());
    assert!(result.text().contains("\"decision\":\"Deny\""), "{}", result.text());

    cleanup(&[&data, &work]);
}

#[test]
fn stdin_answers_an_ask() {
    let data = tmpdir("stdin-data");
    let work = tmpdir("stdin-work");
    let result = invoke(
        &data,
        &work,
        &["--requires-approval", "--approval", "stdin"],
        ask_script(scope()),
        "allow\n",
    );

    assert_eq!(result.code, 0, "{}", result.text());
    assert!(result.text().contains("\"cli\":\"ask\""), "{}", result.text());
    assert!(result.notes().iter().any(|note| note.contains("with allow")));

    cleanup(&[&data, &work]);
}

#[test]
fn without_a_policy_the_ask_stays_pending_and_the_cli_times_out() {
    let data = tmpdir("pending-data");
    let work = tmpdir("pending-work");
    let result = invoke(
        &data,
        &work,
        &["--requires-approval", "--timeout-ms", "400"],
        ask_script(scope()),
        "",
    );

    assert_eq!(result.code, 5, "{}", result.text());
    assert_eq!(result.summary()["timed_out"], true);
    assert!(
        result
            .notes()
            .iter()
            .any(|note| note.contains("no --approval policy")),
        "{:?}",
        result.notes()
    );
    assert!(
        !result.text().contains("\"decision\":\"Allow\""),
        "nothing may be auto-approved: {}",
        result.text()
    );

    cleanup(&[&data, &work]);
}

// ---------- cancel ----------

#[test]
fn a_cancel_request_converges_to_cancelled() {
    let data = tmpdir("cancel-data");
    let work = tmpdir("cancel-work");
    let script = vec![FakeStep::WaitThen {
        ms: 10_000,
        on_done: vec![WorkerEvent::Exited { code: Some(0) }],
    }];
    let result = invoke(&data, &work, &["--cancel-after-ms", "120"], script, "");

    assert_eq!(result.code, 4, "{}", result.text());
    assert_eq!(result.summary()["dispatches"][0]["status"], "Cancelled");
    assert_eq!(result.summary()["dispatches"][0]["worker_status"], "Exited");
    assert!(result.notes().iter().any(|note| note.contains("cancel requested")));

    cleanup(&[&data, &work]);
}

// ---------- lock, output plumbing ----------

#[test]
fn a_second_client_on_the_same_data_dir_is_refused() {
    let data = tmpdir("lock-data");
    let work = tmpdir("lock-work");
    let owner = Kernel::open(
        &data,
        vec![Arc::new(FakeFactory::new(caps()))],
        KernelConfig::default(),
    )
    .unwrap();

    let factory = Arc::new(FakeFactory::new(caps()));
    factory.push_script(ok_script());
    let mut out: Vec<u8> = Vec::new();
    let error = run(
        &[
            "--data-dir".into(),
            data.to_string_lossy().to_string(),
            "--workdir".into(),
            work.to_string_lossy().to_string(),
            "--prompt".into(),
            "hi".into(),
            "--factory".into(),
            "fake".into(),
        ],
        Io { out: &mut out, input: &mut "".as_bytes(), factories: vec![factory] },
    )
    .unwrap_err();

    assert!(error.contains("could not open"), "{error}");
    assert!(error.contains("already owned"), "{error}");

    drop(owner);
    cleanup(&[&data, &work]);
}

#[test]
fn events_are_appended_to_the_events_out_file_and_quiet_keeps_the_summary() {
    let data = tmpdir("out-data");
    let work = tmpdir("out-work");
    let events_out = data.join("copy.jsonl");
    let result = invoke(
        &data,
        &work,
        &[
            "--quiet",
            "--events-out",
            events_out.to_str().unwrap(),
        ],
        ok_script(),
        "",
    );

    assert_eq!(result.code, 0, "{}", result.text());
    // Quiet suppresses the event lines but never the summary.
    assert!(result.event_types().is_empty(), "{}", result.text());
    assert_eq!(result.summary()["dispatches"][0]["status"], "Succeeded");

    let copied = std::fs::read_to_string(&events_out).unwrap();
    let lines: Vec<&str> = copied.lines().filter(|line| !line.trim().is_empty()).collect();
    assert!(lines.len() >= 4, "{copied}");
    for line in lines {
        serde_json::from_str::<Value>(line).expect("every copied line is one event");
    }

    cleanup(&[&data, &work]);
}

#[test]
fn a_dispatch_the_kernel_refuses_exits_one_without_hanging() {
    let data = tmpdir("refuse-data");
    let work = tmpdir("refuse-work");
    // The factory is registered under "fake"; asking for another id is a
    // definite refusal, not a wait.
    let factory = Arc::new(FakeFactory::new(caps()));
    factory.push_script(ok_script());
    let mut out: Vec<u8> = Vec::new();
    let code = run(
        &[
            "--data-dir".into(),
            data.to_string_lossy().to_string(),
            "--workdir".into(),
            work.to_string_lossy().to_string(),
            "--prompt".into(),
            "hi".into(),
            "--factory".into(),
            "not-registered".into(),
            "--timeout-ms".into(),
            "2000".into(),
        ],
        Io { out: &mut out, input: &mut "".as_bytes(), factories: vec![factory] },
    )
    .unwrap();

    assert_eq!(code, 1);
    let text = String::from_utf8_lossy(&out).to_string();
    assert!(text.contains("dispatch refused"), "{text}");

    cleanup(&[&data, &work]);
}

#[test]
fn a_run_that_never_settles_times_out_instead_of_hanging() {
    let data = tmpdir("timeout-data");
    let work = tmpdir("timeout-work");
    let script = vec![FakeStep::WaitThen {
        ms: 10_000,
        on_done: vec![WorkerEvent::Exited { code: Some(0) }],
    }];
    let result = invoke(&data, &work, &["--timeout-ms", "300"], script, "");

    assert_eq!(result.code, 5, "{}", result.text());
    assert_eq!(result.summary()["timed_out"], true);
    assert!(result.notes().iter().any(|note| note.contains("timed out")));

    cleanup(&[&data, &work]);
}

#[test]
fn the_cli_writes_nothing_to_stdout_before_the_kernel_is_open() {
    // A usage error must not create state; the entry point reports it instead.
    let mut out: Vec<u8> = Vec::new();
    let error = run(
        &["--prompt".into(), "hi".into()],
        Io { out: &mut out, input: &mut "".as_bytes(), factories: Vec::new() },
    )
    .unwrap_err();
    assert!(error.contains("--data-dir is required"), "{error}");
    assert!(out.is_empty());
}

// ---------- several tasks in one run ----------

#[test]
fn two_tasks_in_independent_directories_are_dispatched_before_either_settles() {
    let data = tmpdir("dual-data");
    let work_a = tmpdir("dual-a");
    let work_b = tmpdir("dual-b");
    let args: Vec<String> = [
        "--data-dir",
        data.to_str().unwrap(),
        "--workdir",
        work_a.to_str().unwrap(),
        "--prompt",
        "first",
        "--workdir",
        work_b.to_str().unwrap(),
        "--prompt",
        "second",
        "--factory",
        "fake",
        "--cancel-grace-ms",
        "300",
    ]
    .iter()
    .map(|value| value.to_string())
    .collect();

    let result = invoke_raw(args, vec![ok_script(), ok_script()], "");

    assert_eq!(result.code, 0, "{}", result.text());
    let summary = result.summary();
    let dispatches = summary["dispatches"].as_array().expect("a dispatch per task");
    assert_eq!(dispatches.len(), 2);
    for dispatch in dispatches {
        assert_eq!(dispatch["status"], "Succeeded");
        assert_eq!(dispatch["worker_status"], "Exited");
    }

    // Both intents are durable before the first settle: the workers overlapped
    // instead of running one after the other.
    let lines = result.lines();
    let last_intent = lines
        .iter()
        .rposition(|value| value["type"] == "dispatch_intent")
        .expect("dispatch intents");
    let first_settle = lines
        .iter()
        .position(|value| value["type"] == "dispatch_settled")
        .expect("a settle");
    assert!(last_intent < first_settle, "{}", result.text());

    cleanup(&[&data, &work_a, &work_b]);
}

#[test]
fn two_writable_tasks_in_one_directory_are_refused_by_the_kernel() {
    let data = tmpdir("shared-data");
    let work = tmpdir("shared-work");
    let args: Vec<String> = [
        "--data-dir",
        data.to_str().unwrap(),
        "--workdir",
        work.to_str().unwrap(),
        "--prompt",
        "first",
        "--workdir",
        work.to_str().unwrap(),
        "--prompt",
        "second",
        "--factory",
        "fake",
        "--cancel-grace-ms",
        "300",
    ]
    .iter()
    .map(|value| value.to_string())
    .collect();

    let result = invoke_raw(args, vec![ok_script(), ok_script()], "");

    assert_eq!(result.code, 1, "{}", result.text());
    assert!(
        result.notes().iter().any(|note| note.contains("dispatch refused")),
        "{:?}",
        result.notes()
    );
    let summary = result.summary();
    assert_eq!(summary["dispatches"].as_array().unwrap().len(), 1);

    cleanup(&[&data, &work]);
}

#[test]
fn prompts_and_workdirs_must_come_in_pairs() {
    let data = tmpdir("pairs-data");
    let work = tmpdir("pairs-work");
    let factory = Arc::new(FakeFactory::new(caps()));
    let mut out: Vec<u8> = Vec::new();
    let error = run(
        &[
            "--data-dir".into(),
            data.to_string_lossy().to_string(),
            "--workdir".into(),
            work.to_string_lossy().to_string(),
            "--prompt".into(),
            "one".into(),
            "--prompt".into(),
            "two".into(),
            "--factory".into(),
            "fake".into(),
        ],
        Io { out: &mut out, input: &mut "".as_bytes(), factories: vec![factory] },
    )
    .unwrap_err();

    assert!(error.contains("must come in pairs"), "{error}");
    cleanup(&[&data, &work]);
}
