//! Real-spawn tests for the ACP factory: a python fixture speaks ACP v1 over
//! stdio, so the handshake, the event stream, permission answering, cancel and
//! the silence watchdog are all exercised against an actual child process.
//!
//! Every test is skipped (loudly, not silently) when `python3` is missing.

use eb_kernel::*;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

fn python_available() -> bool {
    std::process::Command::new("python3")
        .arg("--version")
        .output()
        .map(|out| out.status.success())
        .unwrap_or(false)
}

fn fixture() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/fake_acp_kernel.py")
}

fn tmpdir(tag: &str) -> PathBuf {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let dir = std::env::temp_dir().join(format!(
        "eb-kernel-acp-{tag}-{}-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    ));
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn config(mode: &str) -> AcpConfig {
    let mut config = AcpConfig::new("python3");
    config.args = vec![fixture().to_string_lossy().to_string()];
    config.env = vec![("FAKE_ACP_MODE".into(), mode.into())];
    config.request_timeout = Duration::from_secs(10);
    config.inactivity_timeout = Duration::from_secs(10);
    config.exit_timeout = Duration::from_secs(5);
    config
}

fn open(dir: &Path, config: AcpConfig) -> Kernel {
    Kernel::open(
        dir,
        vec![Arc::new(AcpFactory::new(config))],
        KernelConfig {
            cancel_grace: Duration::from_millis(1500),
            ..KernelConfig::default()
        },
    )
    .unwrap()
}

fn spec(dir: &Path, read_only: bool) -> TaskSpec {
    TaskSpec {
        prompt: "say hello".into(),
        workdir: dir.to_path_buf(),
        agent_factory: "acp".into(),
        read_only,
        requires_approval: true,
        legacy_grant: None,
        meta: serde_json::Value::Null,
    }
}

fn wait_for<F: FnMut() -> bool>(mut f: F, timeout: Duration) -> bool {
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        if f() {
            return true;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    false
}

/// Settled AND the worker proven exited — the kernel only releases resources
/// on exit proof.
fn settled_and_exited(k: &Kernel, dispatch: &DispatchId) -> bool {
    let Some(d) = k.get_dispatch(dispatch) else { return false };
    d.status.is_terminal()
        && k.worker(&d.worker).map(|w| w.status == WorkerStatus::Exited).unwrap_or(false)
}

fn events_text(k: &Kernel) -> String {
    k.events_since(EventCursor(0))
        .into_iter()
        .filter_map(|e| match e.event {
            KernelEvent::WorkerEvent { detail, .. } => Some(detail),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("\n")
}

fn dispatch_task(k: &Kernel, ctl: &SessionHandle, dir: &Path, key: &str) -> DispatchId {
    let run = k
        .create_run(ctl, "goal", IdempotencyKey::new(format!("run-{key}")))
        .unwrap();
    let task = k
        .add_task(ctl, &run, spec(dir, false), IdempotencyKey::new(format!("task-{key}")))
        .unwrap();
    k.dispatch(ctl, &task, IdempotencyKey::new(format!("d-{key}")))
        .unwrap()
}

macro_rules! require_python {
    () => {
        if !python_available() {
            eprintln!("skipped: python3 is not available");
            return;
        }
    };
}

// ---------- happy path ----------

#[test]
fn a_real_acp_agent_runs_a_turn_end_to_end() {
    require_python!();
    let data = tmpdir("ok-data");
    let work = tmpdir("ok-work");
    let k = open(&data, config("ok"));
    let ctl = k.control_session();

    let dispatch = dispatch_task(&k, &ctl, &work, "ok");
    assert!(
        wait_for(|| settled_and_exited(&k, &dispatch), Duration::from_secs(30)),
        "the turn must settle and the worker must prove exit"
    );

    let record = k.get_dispatch(&dispatch).unwrap();
    assert_eq!(record.status, DispatchStatus::Succeeded);
    assert_eq!(
        record.outcome,
        Some(DispatchOutcome::Succeeded { output: "hello world".into() })
    );
    assert_eq!(k.task(&record.task).unwrap().status, TaskStatus::Settled);
    let stream = events_text(&k);
    assert!(stream.contains("hello "), "the agent's stream must reach the log: {stream}");
    assert!(stream.contains("acp: session ready"), "{stream}");

    drop(ctl);
    k.shutdown();
    std::fs::remove_dir_all(&data).ok();
    std::fs::remove_dir_all(&work).ok();
}

// ---------- permissions ----------

fn permission_turn(allow: bool, expected: &str) {
    let data = tmpdir("perm-data");
    let work = tmpdir("perm-work");
    let k = open(&data, config("permission"));
    let ctl = k.control_session();
    let obs = k.observer_session();

    let dispatch = dispatch_task(&k, &ctl, &work, "perm");
    assert!(
        wait_for(|| !k.list_pending_approvals(&obs).is_empty(), Duration::from_secs(30)),
        "session/request_permission must become a durable pending approval"
    );
    let pending = k.list_pending_approvals(&obs);
    assert_eq!(pending.len(), 1);
    assert_eq!(pending[0].dispatch, dispatch);
    assert_eq!(pending[0].scope.tool_class, "fs.write");
    assert_eq!(pending[0].scope.path_prefix, Some(PathBuf::from("/tmp/fake-acp.txt")));

    k.respond_approval(&obs, &pending[0].id, pending[0].grant_version, allow)
        .unwrap();
    assert!(
        wait_for(|| settled_and_exited(&k, &dispatch), Duration::from_secs(30)),
        "the answered turn must settle"
    );

    let record = k.get_dispatch(&dispatch).unwrap();
    assert_eq!(record.status, DispatchStatus::Succeeded);
    let Some(DispatchOutcome::Succeeded { output }) = record.outcome else {
        panic!("expected a succeeded outcome, got {:?}", record.outcome);
    };
    assert!(output.contains(expected), "the answer must reach the agent: {output}");

    drop(ctl);
    drop(obs);
    k.shutdown();
    std::fs::remove_dir_all(&data).ok();
    std::fs::remove_dir_all(&work).ok();
}

#[test]
fn an_allowed_permission_ask_answers_the_agent_with_the_narrowest_option() {
    require_python!();
    permission_turn(true, "permission:allow-once");
}

#[test]
fn a_denied_permission_ask_answers_the_agent_with_a_reject_option() {
    require_python!();
    permission_turn(false, "permission:reject-once");
}

// ---------- honesty about what is not served ----------

#[test]
fn an_unsupported_client_method_is_refused_visibly() {
    require_python!();
    let data = tmpdir("unsupported-data");
    let work = tmpdir("unsupported-work");
    let k = open(&data, config("unsupported"));
    let ctl = k.control_session();

    let dispatch = dispatch_task(&k, &ctl, &work, "unsupported");
    assert!(
        wait_for(|| settled_and_exited(&k, &dispatch), Duration::from_secs(30)),
        "the refused call must not hang the turn"
    );

    let record = k.get_dispatch(&dispatch).unwrap();
    assert_eq!(record.status, DispatchStatus::Succeeded);
    let Some(DispatchOutcome::Succeeded { output }) = record.outcome else {
        panic!("expected a succeeded outcome, got {:?}", record.outcome);
    };
    // The agent saw a JSON-RPC error, not a fabricated file.
    assert!(output.contains("fs:refused"), "{output}");
    let stream = events_text(&k);
    assert!(
        stream.contains("unsupported client method fs/read_text_file"),
        "the refusal must be visible in the log: {stream}"
    );

    drop(ctl);
    k.shutdown();
    std::fs::remove_dir_all(&data).ok();
    std::fs::remove_dir_all(&work).ok();
}

#[test]
fn a_wrong_protocol_version_fails_the_attempt() {
    require_python!();
    let data = tmpdir("version-data");
    let work = tmpdir("version-work");
    let mut acp = config("ok");
    acp.env.push(("FAKE_ACP_BAD_VERSION".into(), "1".into()));
    let k = open(&data, acp);
    let ctl = k.control_session();

    let dispatch = dispatch_task(&k, &ctl, &work, "version");
    assert!(
        wait_for(|| settled_and_exited(&k, &dispatch), Duration::from_secs(30)),
        "a version mismatch must settle, not hang"
    );
    let record = k.get_dispatch(&dispatch).unwrap();
    assert_eq!(record.status, DispatchStatus::Failed);
    let Some(DispatchOutcome::Failed { reason }) = record.outcome else {
        panic!("expected a failed outcome, got {:?}", record.outcome);
    };
    assert!(reason.contains("protocol version"), "{reason}");

    drop(ctl);
    k.shutdown();
    std::fs::remove_dir_all(&data).ok();
    std::fs::remove_dir_all(&work).ok();
}

// ---------- failure and supervision ----------

#[test]
fn an_agent_that_dies_mid_handshake_fails_and_releases_the_worker() {
    require_python!();
    let data = tmpdir("crash-data");
    let work = tmpdir("crash-work");
    let k = open(&data, config("crash"));
    let ctl = k.control_session();

    let dispatch = dispatch_task(&k, &ctl, &work, "crash");
    assert!(
        wait_for(|| settled_and_exited(&k, &dispatch), Duration::from_secs(30)),
        "a dead agent must settle and release its worker"
    );
    let record = k.get_dispatch(&dispatch).unwrap();
    assert_eq!(record.status, DispatchStatus::Failed);
    let Some(DispatchOutcome::Failed { reason }) = record.outcome else {
        panic!("expected a failed outcome, got {:?}", record.outcome);
    };
    assert!(reason.contains("acp:"), "{reason}");
    assert!(k.pending_reviews().is_empty(), "a definite death is not a review");

    drop(ctl);
    k.shutdown();
    std::fs::remove_dir_all(&data).ok();
    std::fs::remove_dir_all(&work).ok();
}

#[test]
fn a_silent_agent_is_killed_by_the_watchdog() {
    require_python!();
    let data = tmpdir("hang-data");
    let work = tmpdir("hang-work");
    let mut acp = config("hang");
    acp.inactivity_timeout = Duration::from_millis(800);
    let k = open(&data, acp);
    let ctl = k.control_session();

    let dispatch = dispatch_task(&k, &ctl, &work, "hang");
    assert!(
        wait_for(|| settled_and_exited(&k, &dispatch), Duration::from_secs(30)),
        "the watchdog must end the attempt"
    );
    let record = k.get_dispatch(&dispatch).unwrap();
    assert_eq!(record.status, DispatchStatus::Failed);
    let Some(DispatchOutcome::Failed { reason }) = record.outcome else {
        panic!("expected a failed outcome, got {:?}", record.outcome);
    };
    assert!(reason.contains("no agent output"), "{reason}");

    drop(ctl);
    k.shutdown();
    std::fs::remove_dir_all(&data).ok();
    std::fs::remove_dir_all(&work).ok();
}

#[test]
fn a_missing_program_is_a_spawn_failure_not_a_hang() {
    let data = tmpdir("missing-data");
    let work = tmpdir("missing-work");
    let k = open(&data, AcpConfig::new("eb-kernel-no-such-agent-binary"));
    let ctl = k.control_session();

    let dispatch = dispatch_task(&k, &ctl, &work, "missing");
    assert!(
        wait_for(|| settled_and_exited(&k, &dispatch), Duration::from_secs(10)),
        "a spawn failure settles immediately"
    );
    let record = k.get_dispatch(&dispatch).unwrap();
    assert_eq!(record.status, DispatchStatus::Failed);
    let Some(DispatchOutcome::Failed { reason }) = record.outcome else {
        panic!("expected a failed outcome, got {:?}", record.outcome);
    };
    assert!(reason.contains("spawn failed"), "{reason}");

    drop(ctl);
    k.shutdown();
    std::fs::remove_dir_all(&data).ok();
    std::fs::remove_dir_all(&work).ok();
}

// ---------- cancel ----------

#[test]
fn a_cancel_reaches_the_agent_and_the_exit_confirms_it() {
    require_python!();
    let data = tmpdir("cancel-data");
    let work = tmpdir("cancel-work");
    let k = open(&data, config("slow"));
    let ctl = k.control_session();

    let dispatch = dispatch_task(&k, &ctl, &work, "cancel");
    assert!(
        wait_for(|| events_text(&k).contains("working"), Duration::from_secs(30)),
        "the agent must be mid-turn before the cancel"
    );
    k.cancel_dispatch(&ctl, &dispatch).unwrap();
    assert!(
        wait_for(|| settled_and_exited(&k, &dispatch), Duration::from_secs(30)),
        "the cancel must converge"
    );

    let record = k.get_dispatch(&dispatch).unwrap();
    assert_eq!(
        record.status,
        DispatchStatus::Cancelled,
        "session/cancel answered with stopReason=cancelled and the process exited"
    );
    assert!(record.outcome.is_none(), "a cancelled attempt reports no result");

    drop(ctl);
    k.shutdown();
    std::fs::remove_dir_all(&data).ok();
    std::fs::remove_dir_all(&work).ok();
}

// ---------- honest capability consequences ----------

#[test]
fn read_only_sharing_is_refused_because_the_backend_cannot_enforce_it() {
    require_python!();
    let data = tmpdir("ro-data");
    let work = tmpdir("ro-work");
    let k = open(&data, config("slow"));
    let ctl = k.control_session();

    let run = k.create_run(&ctl, "goal", IdempotencyKey::new("run-ro")).unwrap();
    let first = k
        .add_task(&ctl, &run, spec(&work, true), IdempotencyKey::new("task-ro-1"))
        .unwrap();
    let second = k
        .add_task(&ctl, &run, spec(&work, true), IdempotencyKey::new("task-ro-2"))
        .unwrap();
    let dispatch = k.dispatch(&ctl, &first, IdempotencyKey::new("d-ro-1")).unwrap();
    assert!(
        wait_for(|| events_text(&k).contains("working"), Duration::from_secs(30)),
        "the first worker must be live before the second dispatch"
    );

    // `workspace_constraint` is not claimed, so two read-only workers may not
    // share a directory even though both are read-only.
    match k.dispatch(&ctl, &second, IdempotencyKey::new("d-ro-2")) {
        Err(KernelError::DirConflict { .. }) => {}
        other => panic!("expected DirConflict, got {other:?}"),
    }

    k.cancel_dispatch(&ctl, &dispatch).unwrap();
    assert!(wait_for(|| settled_and_exited(&k, &dispatch), Duration::from_secs(30)));

    drop(ctl);
    k.shutdown();
    std::fs::remove_dir_all(&data).ok();
    std::fs::remove_dir_all(&work).ok();
}
