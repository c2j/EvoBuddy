use std::fs;
use std::os::unix::fs::DirBuilderExt;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use eb_api::{AgentEvent, AgentSink, AnswerSource, DenyAll};
use eb_plugin_acp_agent::{AcpAgent, AcpConfig, TailPolicy};
use serde_json::{json, Value};

fn make_private_dir(base: &Path, name: &str) -> PathBuf {
    let dir = base.join(name);
    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(&dir)
        .expect("create private dir");
    dir
}

fn pid_alive(pid: u32) -> bool {
    let rc = unsafe { libc::kill(pid as i32, 0) };
    if rc != 0 {
        return false;
    }
    #[cfg(target_os = "linux")]
    {
        if let Ok(text) = fs::read_to_string(format!("/proc/{pid}/stat")) {
            if let Some(state) = text.split_whitespace().nth(2) {
                if state == "Z" {
                    return false;
                }
            }
        }
    }
    true
}

fn wait_pid_gone(pid: u32, timeout: Duration) -> bool {
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        if !pid_alive(pid) {
            return true;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    !pid_alive(pid)
}

fn wait_file(path: &Path, timeout: Duration) -> bool {
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        if path.is_file() {
            return true;
        }
        std::thread::sleep(Duration::from_millis(25));
    }
    path.is_file()
}

fn collect_events(stream: &eb_api::AgentStream, timeout: Duration) -> Vec<AgentEvent> {
    let mut events = Vec::new();
    let deadline = Instant::now() + timeout;
    loop {
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return events;
        }
        match stream.recv_timeout(left.min(Duration::from_secs(2))) {
            Ok(event) => {
                let terminal = matches!(event, AgentEvent::Finished | AgentEvent::Failed { .. });
                events.push(event);
                if terminal {
                    return events;
                }
            }
            Err(eb_api::AgentStreamError::Timeout) => continue,
            Err(eb_api::AgentStreamError::Empty) => continue,
            Err(eb_api::AgentStreamError::Closed) => return events,
        }
    }
}

fn summarize_events(events: &[AgentEvent]) -> Value {
    events
        .iter()
        .map(|event| match event {
            AgentEvent::Started { name } => json!({"kind": "Started", "name": name}),
            AgentEvent::Status { text } => json!({"kind": "Status", "text": text}),
            AgentEvent::Delta { text } => json!({"kind": "Delta", "text": text}),
            AgentEvent::Thought { text } => json!({"kind": "Thought", "text": text}),
            AgentEvent::Finished => json!({"kind": "Finished"}),
            AgentEvent::Failed { message } => json!({"kind": "Failed", "message": message}),
            other => json!({"kind": format!("{other:?}")}),
        })
        .collect()
}

fn deltas(events: &[AgentEvent]) -> String {
    events
        .iter()
        .filter_map(|event| match event {
            AgentEvent::Delta { text } => Some(text.as_str()),
            _ => None,
        })
        .collect()
}

fn config_for(script: &Path, scenario: &str, obs_dir: &Path, workspace: &Path) -> AcpConfig {
    AcpConfig {
        program: "python3".to_string(),
        args: vec![script.display().to_string()],
        cwd: workspace.to_path_buf(),
        auto_approve: false,
        name: "e4-freeze-fake".to_string(),
        debug: false,
        env: vec![
            ("FREEZE_SCENARIO".to_string(), scenario.to_string()),
            ("FREEZE_OBS_DIR".to_string(), obs_dir.display().to_string()),
        ],
        auth_method: None,
        tail: TailPolicy {
            first: Duration::from_millis(150),
            quiet: Duration::from_millis(300),
            busy: Duration::from_millis(300),
            max: Duration::from_millis(600),
        },
        log: Some(obs_dir.join("acp-wire.log")),
    }
}

fn main() {
    let args: Vec<String> = std::env::args().collect();
    let mut out_path: Option<PathBuf> = None;
    let mut i = 1;
    while i < args.len() {
        if args[i] == "--out" {
            i += 1;
            out_path = Some(PathBuf::from(&args[i]));
        }
        i += 1;
    }
    let out_path = out_path.unwrap_or_else(|| {
        Path::new(env!("CARGO_MANIFEST_DIR")).join("../../results/freeze_probe.json")
    });
    let script = Path::new(env!("CARGO_MANIFEST_DIR")).join("fake_freeze_acp.py");
    let nonce = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    let base = make_private_dir(&std::env::temp_dir(), &format!("e4-freeze-{}-{nonce}", std::process::id()));
    let mut checks: Vec<Value> = Vec::new();
    let mut check = |name: &str, pass: bool, detail: Value| {
        checks.push(json!({"name": name, "pass": pass, "detail": detail}));
    };

    // ---------------- Scenario 1: terminal wait/exit + kill/process-tree ----------------
    {
        let ws = make_private_dir(&base, "terminal-ws");
        let obs = make_private_dir(&base, "terminal-obs");
        let config = config_for(&script, "terminal", &obs, &ws);
        let agent = AcpAgent::new(config);
        let (sink, stream) = AgentSink::channel();
        let _handle = agent.start_in(
            "run E4 terminal freeze probe",
            sink,
            Arc::new(DenyAll),
            Some(ws.clone()),
        );
        let events = collect_events(&stream, Duration::from_secs(20));
        let event_summary = summarize_events(&events);
        let text = deltas(&events);
        let obs_path = obs.join("freeze_observations.json");
        let observations: Value = if wait_file(&obs_path, Duration::from_secs(2)) {
            serde_json::from_str(&fs::read_to_string(&obs_path).unwrap_or_default())
                .unwrap_or_else(|error| json!({"parse_error": error.to_string()}))
        } else {
            json!({"error": "freeze_observations.json missing"})
        };
        let steps = &observations["steps"];
        let wait_output = steps["wait_terminal_output"].as_str().unwrap_or("");
        let wait_exit_code = steps["wait_terminal_exit"]["exitCode"].as_i64();
        let kill_exit = &steps["kill_terminal_exit"];
        let kill_exit_signal = kill_exit["signal"].as_str().map(str::to_string);
        let kill_exit_code = kill_exit["exitCode"].as_i64();
        let pids = steps["term_tree_pids"].clone();
        let root_pid = pids["root"].as_u64().map(|v| v as u32);
        let in_group_pid = pids["in_group"].as_u64().map(|v| v as u32);
        let escaped_pid = pids["escaped"].as_u64().map(|v| v as u32);
        let alive_before = &steps["alive_before_kill"];
        let kill_step_ok = steps["kill_terminal"].get("error").is_none();
        let gone_root = root_pid
            .map(|pid| wait_pid_gone(pid, Duration::from_secs(5)))
            .unwrap_or(false);
        let gone_in_group = in_group_pid
            .map(|pid| wait_pid_gone(pid, Duration::from_secs(5)))
            .unwrap_or(false);
        let gone_escaped = escaped_pid
            .map(|pid| wait_pid_gone(pid, Duration::from_secs(5)))
            .unwrap_or(false);
        let fs_roundtrip = ws.join("fs_probe.txt").is_file()
            && fs::read_to_string(ws.join("fs_probe.txt")).unwrap_or_default()
                == "freeze-fs-roundtrip\n";
        check(
            "terminal_wait_and_exit_status",
            wait_output.contains("freeze-wait-ok")
                && wait_exit_code == Some(7)
                && steps["wait_terminal_release"].get("error").is_none(),
            json!({"output": wait_output, "exit": steps["wait_terminal_exit"]}),
        );
        check(
            "fs_write_read_roundtrip_through_acp_host",
            fs_roundtrip
                && steps["fs_read"]["content"].as_str() == Some("freeze-fs-roundtrip\n")
                && steps["fs_write"].get("error").is_none(),
            json!({"file_exists": ws.join("fs_probe.txt").is_file(), "fs_read": steps["fs_read"]}),
        );
        check(
            "terminal_kill_returns_and_reports_nonzero_or_signal_exit",
            kill_step_ok
                && (kill_exit_signal.is_some()
                    || kill_exit_code.map(|code| code != 0).unwrap_or(false)),
            json!({"kill": steps["kill_terminal"], "kill_exit": kill_exit}),
        );
        check(
            "process_tree_children_alive_before_kill",
            alive_before["root"] == json!(true)
                && alive_before["in_group"] == json!(true)
                && alive_before["escaped"] == json!(true)
                && root_pid.is_some()
                && in_group_pid.is_some()
                && escaped_pid.is_some(),
            json!({"pids": pids, "alive_before_kill": alive_before}),
        );
        check(
            "process_tree_stop_evidence_all_children_gone",
            gone_root && gone_in_group && gone_escaped,
            json!({
                "pids": pids,
                "alive_after_kill_reported": steps["alive_after_kill"],
                "independent_pid_gone": {"root": gone_root, "in_group": gone_in_group, "escaped": gone_escaped}
            }),
        );
        check(
            "acp_turn_completed_after_terminal_scenario",
            text.contains("FREEZE_TERMINAL_DONE")
                && matches!(events.last(), Some(AgentEvent::Finished)),
            json!({"event_summary": event_summary, "deltas": text}),
        );
        drop(agent);
    }

    // ---------------- Scenario 2: in-flight fs write whose sender disappears ----------------
    {
        let ws = make_private_dir(&base, "fs-kill-ws");
        let obs = make_private_dir(&base, "fs-kill-obs");
        let config = config_for(&script, "fs_kill", &obs, &ws);
        let agent = AcpAgent::new(config);
        let (sink, stream) = AgentSink::channel();
        let _handle = agent.start_in(
            "run E4 fs kill probe",
            sink,
            Arc::new(DenyAll),
            Some(ws.clone()),
        );
        let events = collect_events(&stream, Duration::from_secs(10));
        let started = obs.join("fs_kill_started.json").is_file();
        let inflight = ws.join("fs_inflight.txt");
        let expected = "in-flight-effect-line\n".repeat(4096);
        let present = inflight.is_file();
        let actual = fs::read_to_string(&inflight).unwrap_or_default();
        let no_ack = !events.iter().any(|event| matches!(event, AgentEvent::Finished));
        check(
            "fs_inflight_sender_gone_without_ack_but_effect_landed",
            started && present && actual == expected && no_ack,
            json!({
                "started_marker": started,
                "file_present": present,
                "file_bytes": actual.len(),
                "expected_bytes": expected.len(),
                "content_matches": actual == expected,
                "caller_received_finished": !no_ack,
                "event_summary": summarize_events(&events),
                "verdict": "effect landed while caller/agent lost the reply -> unknown-effect review required, cannot claim zero increment"
            }),
        );
        drop(agent);
    }

    let failed = checks
        .iter()
        .filter(|check| check["pass"] != json!(true))
        .count();
    let result = json!({
        "probe": "freeze_probe",
        "base_dir": base.display().to_string(),
        "checks": checks,
        "failed": failed,
        "passed": failed == 0,
    });
    if let Some(parent) = out_path.parent() {
        let _ = fs::create_dir_all(parent);
    }
    fs::write(&out_path, serde_json::to_string_pretty(&result).unwrap() + "\n")
        .expect("write freeze probe results");
    let _ = fs::remove_dir_all(&base);
    println!(
        "freeze_probe: {} checks, {} failed, results={}",
        result["checks"].as_array().map(|a| a.len()).unwrap_or(0),
        failed,
        out_path.display()
    );
    if failed > 0 {
        std::process::exit(1);
    }
}
