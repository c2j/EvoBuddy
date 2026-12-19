//! Real external-LLM acceptance for issue #55, P1.
//!
//! P1 asks for at least one real agent backend with two homogeneous workers in
//! independent directories: sessions, messages, cancel and results must not
//! leak between them. Every other test in this crate proves that against a
//! scripted source or a local mock; this module runs the same guarantees
//! against a live OpenAI-compatible endpoint, through the real Custom Model
//! path (curl + SSE) and the real kernel bridge.
//!
//! It costs money and needs a key, so it skips unless `ZAI_API_KEY` is set:
//! CI without credentials stays green. The key is read from the environment
//! only — never written to a file, a log line or an assertion message.
//!
//! Every model call goes through `tests/fixtures/llm_recording_proxy.py`,
//! which forwards to the provider untouched, counts the calls, enforces
//! `LLM_CALL_BUDGET`, records `usage`, and tears the upstream connection down
//! as soon as the backend goes away. That is what makes the call counts and
//! token figures in the acceptance report observed rather than assumed.
//!
//! Env:
//!   ZAI_API_KEY            required; absent means every test here skips
//!   ZAI_BASE_URL           required, e.g. https://host/api/coding/paas/v4
//!   ZAI_MODEL              required, e.g. glm-5.3-flash
//!   LLM_CALL_BUDGET        hard cap on model calls (default 50)
//!   EB_ACCEPT_PRIOR_CALLS  calls already spent outside this harness
//!   EB_ACCEPT_DIR          where phase reports and run directories land
//!                          (default /tmp/eb-accept)

use std::collections::{BTreeMap, BTreeSet};
use std::io::BufRead;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use eb_api::{AgentEvent, AnswerSource, PermissionDecision, TurnContext};

use crate::agent::AgentRuntime;
use crate::custom_model::{CustomConfig, CustomModel};
use crate::kernel_bridge::{HostRequest, KernelBridge, TurnRequest};

// ---------- environment + budget ----------

struct RealEnv {
    base_url: String,
    api_key: String,
    model: String,
    budget: usize,
    prior_calls: usize,
}

fn tool_available(tool: &str) -> bool {
    Command::new(tool)
        .arg("--version")
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .map(|status| status.success())
        .unwrap_or(false)
}

/// `None` means "skip this test", with the reason already printed.
fn real_env() -> Option<RealEnv> {
    let key = std::env::var("ZAI_API_KEY")
        .ok()
        .filter(|value| !value.trim().is_empty());
    let Some(api_key) = key else {
        eprintln!("skipping: ZAI_API_KEY is not set, so no real model call may be made");
        return None;
    };
    let base_url = std::env::var("ZAI_BASE_URL")
        .ok()
        .filter(|value| !value.trim().is_empty());
    let Some(base_url) = base_url else {
        eprintln!("skipping: ZAI_BASE_URL is not set");
        return None;
    };
    let model = std::env::var("ZAI_MODEL")
        .ok()
        .filter(|value| !value.trim().is_empty());
    let Some(model) = model else {
        eprintln!("skipping: ZAI_MODEL is not set");
        return None;
    };
    for tool in ["python3", "curl"] {
        if !tool_available(tool) {
            eprintln!("skipping: the custom-model backend needs {tool}");
            return None;
        }
    }
    let number = |name: &str, fallback: usize| {
        std::env::var(name)
            .ok()
            .and_then(|value| value.trim().parse::<usize>().ok())
            .unwrap_or(fallback)
    };
    Some(RealEnv {
        base_url,
        api_key,
        model,
        budget: number("LLM_CALL_BUDGET", 50),
        prior_calls: number("EB_ACCEPT_PRIOR_CALLS", 0),
    })
}

struct Ledger {
    spent: usize,
}

/// One ledger for the whole test binary: the phases take it in turn, so they
/// never run concurrently and never race the budget.
fn ledger() -> MutexGuard<'static, Ledger> {
    static LEDGER: OnceLock<Mutex<Ledger>> = OnceLock::new();
    LEDGER
        .get_or_init(|| Mutex::new(Ledger { spent: 0 }))
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

fn accept_dir() -> PathBuf {
    PathBuf::from(
        std::env::var("EB_ACCEPT_DIR").unwrap_or_else(|_| "/tmp/eb-accept".to_string()),
    )
}

// ---------- wire records ----------

#[derive(Clone, Debug, Default, serde::Serialize, serde::Deserialize)]
struct Usage {
    #[serde(default)]
    prompt_tokens: u64,
    #[serde(default)]
    completion_tokens: u64,
    #[serde(default)]
    total_tokens: u64,
}

/// One forwarded request as the proxy recorded it. No headers, no bodies.
#[derive(Clone, Debug, Default, serde::Serialize, serde::Deserialize)]
struct WireRecord {
    #[serde(default)]
    seq: u64,
    #[serde(default)]
    refused: bool,
    #[serde(default)]
    method: String,
    #[serde(default)]
    path: String,
    #[serde(default)]
    status: u64,
    #[serde(default)]
    chat: bool,
    #[serde(default)]
    request_markers: Vec<String>,
    #[serde(default)]
    response_markers: Vec<String>,
    #[serde(default)]
    usage: Option<Usage>,
    #[serde(default)]
    request_bytes: u64,
    #[serde(default)]
    response_bytes: u64,
    #[serde(default)]
    duration_ms: u64,
    #[serde(default)]
    client_disconnected: bool,
    #[serde(default)]
    error: String,
}

struct Proxy {
    child: Child,
    address: String,
    log: PathBuf,
}

impl Proxy {
    fn start(dir: &Path, upstream: &str, budget: usize) -> Proxy {
        let log = dir.join("wire.jsonl");
        // The proxy's own stderr is kept: a handler that dies without writing a
        // record has to leave a trace, or the call count would silently lie.
        let errors = std::fs::File::create(dir.join("proxy.err")).expect("create proxy.err");
        let mut child = Command::new("python3")
            .args(["tests/fixtures/llm_recording_proxy.py"])
            .env("UPSTREAM_BASE", upstream)
            .env("PROXY_LOG", &log)
            .env("CALL_BUDGET", budget.to_string())
            .stdout(Stdio::piped())
            .stderr(Stdio::from(errors))
            .spawn()
            .expect("start the recording proxy");
        let address = {
            let stdout = child.stdout.take().expect("proxy stdout");
            let mut lines = std::io::BufReader::new(stdout).lines();
            lines
                .next()
                .expect("the proxy prints its address")
                .expect("readable proxy address")
        };
        Proxy {
            child,
            address,
            log,
        }
    }

    fn records(&self) -> Vec<WireRecord> {
        std::fs::read_to_string(&self.log)
            .unwrap_or_default()
            .lines()
            .filter_map(|line| serde_json::from_str::<WireRecord>(line).ok())
            .collect()
    }
}

impl Drop for Proxy {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

// ---------- phase bookkeeping ----------

#[derive(serde::Serialize)]
struct PhaseReport {
    phase: String,
    model: String,
    upstream: String,
    calls: usize,
    refused_calls: usize,
    prompt_tokens: u64,
    completion_tokens: u64,
    total_tokens: u64,
    budget: usize,
    budget_after_prior_and_this_phase: usize,
    checks: Vec<Check>,
    notes: Vec<String>,
    run_dir: String,
    wire: Vec<WireRecord>,
}

#[derive(serde::Serialize)]
struct Check {
    what: String,
    ok: bool,
    detail: String,
}

struct Phase {
    name: &'static str,
    model: String,
    upstream: String,
    dir: PathBuf,
    budget: usize,
    prior: usize,
    checks: Vec<Check>,
    notes: Vec<String>,
}

impl Phase {
    fn start(name: &'static str, env: &RealEnv, ledger: &Ledger, minimum_calls: usize) -> Phase {
        let dir = accept_dir().join(format!(
            "run-{name}-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map(|time| time.as_nanos())
                .unwrap_or(0)
        ));
        std::fs::create_dir_all(&dir).expect("create the phase directory");
        let remaining = env.budget.saturating_sub(env.prior_calls + ledger.spent);
        assert!(
            remaining >= minimum_calls,
            "acceptance budget exhausted: {remaining} call(s) left, phase {name} needs {minimum_calls}"
        );
        Phase {
            name,
            model: env.model.clone(),
            upstream: env.base_url.clone(),
            dir,
            budget: env.budget,
            prior: env.prior_calls + ledger.spent,
            checks: Vec::new(),
            notes: Vec::new(),
        }
    }

    fn remaining(&self) -> usize {
        self.budget.saturating_sub(self.prior)
    }

    fn check(&mut self, what: &str, ok: bool, detail: impl Into<String>) {
        let detail = detail.into();
        if !ok {
            eprintln!("phase {}: FAILED {what}: {detail}", self.name);
        }
        self.checks.push(Check {
            what: what.to_string(),
            ok,
            detail,
        });
    }

    fn note(&mut self, text: impl Into<String>) {
        self.notes.push(text.into());
    }

    fn finish(self, ledger: &mut Ledger, wire: Vec<WireRecord>) {
        let chat: Vec<&WireRecord> = wire.iter().filter(|record| record.chat).collect();
        let refused = wire.iter().filter(|record| record.refused).count();
        let sum = |pick: fn(&Usage) -> u64| {
            chat.iter()
                .filter_map(|record| record.usage.as_ref())
                .map(pick)
                .sum::<u64>()
        };
        let report = PhaseReport {
            phase: self.name.to_string(),
            model: self.model.clone(),
            upstream: self.upstream.clone(),
            calls: chat.len(),
            refused_calls: refused,
            prompt_tokens: sum(|usage| usage.prompt_tokens),
            completion_tokens: sum(|usage| usage.completion_tokens),
            total_tokens: sum(|usage| usage.total_tokens),
            budget: self.budget,
            budget_after_prior_and_this_phase: self.budget
                .saturating_sub(self.prior + chat.len()),
            checks: self.checks,
            notes: self.notes,
            run_dir: self.dir.display().to_string(),
            wire,
        };
        ledger.spent += report.calls;
        let failed: Vec<&Check> = report.checks.iter().filter(|check| !check.ok).collect();
        let path = accept_dir().join(format!("phase-{}.json", self.name));
        std::fs::write(
            &path,
            serde_json::to_string_pretty(&report).expect("serialize the phase report"),
        )
        .expect("write the phase report");
        println!(
            "EB-ACCEPT phase={} calls={} refused={} prompt_tokens={} completion_tokens={} total_tokens={} checks={}/{} report={}",
            report.phase,
            report.calls,
            report.refused_calls,
            report.prompt_tokens,
            report.completion_tokens,
            report.total_tokens,
            report.checks.len() - failed.len(),
            report.checks.len(),
            path.display()
        );
        assert!(
            failed.is_empty(),
            "phase {} failed {} check(s): {:?}",
            self.name,
            failed.len(),
            failed
                .iter()
                .map(|check| format!("{} ({})", check.what, check.detail))
                .collect::<Vec<_>>()
        );
    }
}

// ---------- kernel helpers ----------

fn marker(tag: &str) -> String {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|time| time.as_nanos())
        .unwrap_or(0);
    format!("EBACC-{tag}-{nanos:x}")
}

fn open_bridge(kernel_dir: &Path, proxy: &Proxy, env: &RealEnv) -> KernelBridge {
    let source: Arc<dyn AnswerSource> = Arc::new(CustomModel::new(CustomConfig {
        name: "zai-acceptance".into(),
        base_url: format!("http://{}/v1", proxy.address),
        api_key: env.api_key.clone(),
        model: env.model.clone(),
        // Explicit, so a turn never spends a `/models` probe on the provider.
        context_length: Some(32_000),
    }));
    KernelBridge::open_in(kernel_dir, source, Arc::new(AgentRuntime::new()))
        .expect("open the kernel bridge on a private data directory")
}

fn turn(prompt: &str, workspace: &Path, allowed_tools: Option<Vec<String>>) -> TurnRequest {
    TurnRequest {
        prompt: prompt.to_string(),
        workspace: Some(workspace.to_path_buf()),
        route: None,
        context: TurnContext { allowed_tools, session_id: None, replay_transcript: None },
        legacy_plan: None,
        plan_item_id: None,
    }
}

#[derive(Default)]
struct Streams {
    events: BTreeMap<u64, Vec<AgentEvent>>,
    reviews: Vec<String>,
    permissions: usize,
}

/// Drain everything the bridge has produced. Permission cards are answered
/// only when `grant` is set, and always as "allow once": the kernel still
/// holds the record that authorized the call.
fn pump(bridge: &KernelBridge, streams: &mut Streams, grant: bool) {
    for item in bridge.drain_events() {
        if let AgentEvent::PermissionRequested { responder, .. } = &item.event {
            streams.permissions += 1;
            if grant {
                let _ = responder.respond(PermissionDecision::Selected("allow_once".into()));
            }
        }
        streams.events.entry(item.token).or_default().push(item.event);
    }
    for request in bridge.take_host_requests() {
        match request {
            HostRequest::Permission { reply, .. } => {
                streams.permissions += 1;
                if grant {
                    let _ = reply.send(PermissionDecision::Selected("allow_once".into()));
                }
            }
            HostRequest::LegacyConfirm { plan_id, .. } => {
                streams.reviews.push(format!("legacy confirm for {plan_id}"));
            }
            HostRequest::Review { dispatch, reason, .. } => {
                // Never answered: a dispatch in review is exactly the state an
                // honest report has to show, not something to paper over.
                streams.reviews.push(format!("review required for {dispatch}: {reason}"));
            }
        }
    }
}

fn settled(events: &[AgentEvent]) -> bool {
    events
        .iter()
        .any(|event| matches!(event, AgentEvent::Finished | AgentEvent::Failed { .. }))
}

fn terminal(events: &[AgentEvent]) -> Option<&AgentEvent> {
    events
        .iter()
        .rev()
        .find(|event| matches!(event, AgentEvent::Finished | AgentEvent::Failed { .. }))
}

/// Everything a turn put on the transcript, so a leak shows up wherever it
/// happened: streamed text, thoughts, status lines and tool rows alike.
fn transcript(events: &[AgentEvent]) -> String {
    let mut out = String::new();
    for event in events {
        match event {
            AgentEvent::Delta { text } | AgentEvent::Status { text } | AgentEvent::Thought { text } => {
                out.push_str(text);
            }
            AgentEvent::Block { block } => match block {
                eb_api::model::Block::Text(text) => out.push_str(text),
                other => out.push_str(&format!("{other:?}")),
            },
            _ => {}
        }
    }
    out
}

fn collect_until_settled(
    bridge: &KernelBridge,
    streams: &mut Streams,
    tokens: &[u64],
    grant: bool,
    limit: Duration,
) {
    let deadline = Instant::now() + limit;
    loop {
        pump(bridge, streams, grant);
        if tokens
            .iter()
            .all(|token| streams.events.get(token).map(|events| settled(events)).unwrap_or(false))
        {
            return;
        }
        assert!(
            Instant::now() < deadline,
            "timed out waiting for {tokens:?}: {:?}",
            tokens
                .iter()
                .map(|token| (token, streams.events.get(token).map(|events| events.len())))
                .collect::<Vec<_>>()
        );
        std::thread::sleep(Duration::from_millis(20));
    }
}

fn kernel_log(kernel_dir: &Path) -> Vec<serde_json::Value> {
    std::fs::read_to_string(kernel_dir.join("events.jsonl"))
        .unwrap_or_default()
        .lines()
        .filter_map(|line| serde_json::from_str::<serde_json::Value>(line).ok())
        .collect()
}

fn field<'a>(line: &'a serde_json::Value, name: &str) -> Option<&'a str> {
    line.get(name).and_then(|value| value.as_str())
}

fn dispatch_ids(log: &[serde_json::Value]) -> BTreeSet<String> {
    log.iter()
        .filter(|line| field(line, "type") == Some("dispatch_intent"))
        .filter_map(|line| field(line, "dispatch"))
        .map(str::to_string)
        .collect()
}

/// The worker-event details the kernel persisted, per dispatch.
fn dispatch_details(log: &[serde_json::Value]) -> BTreeMap<String, Vec<String>> {
    let mut out: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for line in log {
        if field(line, "type") != Some("worker_event") {
            continue;
        }
        let (Some(dispatch), Some(detail)) = (field(line, "dispatch"), field(line, "detail")) else {
            continue;
        };
        out.entry(dispatch.to_string())
            .or_default()
            .push(detail.to_string());
    }
    out
}

/// The text a dispatch's durable worker events carry. The kernel persists each
/// delta as its own envelope, so a marker is routinely split across several
/// lines: searching the raw detail strings would silently find nothing.
fn dispatch_text(details: &[String]) -> String {
    let mut text = String::new();
    for detail in details {
        match serde_json::from_str::<serde_json::Value>(detail) {
            Ok(value) => {
                if let Some(chunk) = value.get("t").and_then(|chunk| chunk.as_str()) {
                    text.push_str(chunk);
                }
            }
            Err(_) => text.push_str(detail),
        }
    }
    text
}

fn transitions(log: &[serde_json::Value], dispatch: &str) -> Vec<String> {
    log.iter()
        .filter(|line| field(line, "type") == Some("dispatch_transition"))
        .filter(|line| field(line, "dispatch") == Some(dispatch))
        .filter_map(|line| field(line, "to"))
        .map(|to| to.to_ascii_lowercase())
        .collect()
}

fn settled_outcome(log: &[serde_json::Value], dispatch: &str) -> Option<String> {
    log.iter()
        .filter(|line| field(line, "type") == Some("dispatch_settled"))
        .filter(|line| field(line, "dispatch") == Some(dispatch))
        .filter_map(|line| {
            line.get("outcome")
                .and_then(|outcome| outcome.get("outcome"))
                .and_then(|outcome| outcome.as_str())
        })
        .map(str::to_string)
        .next()
}

fn cancel_targets(log: &[serde_json::Value]) -> Vec<String> {
    log.iter()
        .filter(|line| field(line, "type") == Some("cancel_requested"))
        .filter_map(|line| field(line, "target"))
        .map(str::to_string)
        .collect()
}

fn mentions(text: &str, needles: &[&str]) -> Vec<String> {
    needles
        .iter()
        .filter(|needle| text.contains(*needle))
        .map(|needle| needle.to_string())
        .collect()
}

fn entries(dir: &Path) -> Vec<String> {
    let mut names: Vec<String> = std::fs::read_dir(dir)
        .map(|read| {
            read.filter_map(|entry| entry.ok())
                .map(|entry| entry.file_name().to_string_lossy().into_owned())
                .collect()
        })
        .unwrap_or_default();
    names.sort();
    names
}

fn contains_marker(text: &str, marker: &str) -> bool {
    text.contains(marker)
}

// ---------- phases ----------

/// P1 result isolation: two concurrent real turns, each in its own directory,
/// each asked for its own token. Neither answer may carry the other's token,
/// on the transcript or on the wire.
#[test]
fn real_llm_two_workers_keep_their_own_results() {
    let Some(env) = real_env() else { return };
    let mut ledger = ledger();
    let mut phase = Phase::start("result_isolation", &env, &ledger, 2);

    let kernel_dir = phase.dir.join("kernel");
    let first_dir = phase.dir.join("worker-a");
    let second_dir = phase.dir.join("worker-b");
    std::fs::create_dir_all(&first_dir).unwrap();
    std::fs::create_dir_all(&second_dir).unwrap();

    let proxy = Proxy::start(&phase.dir, &env.base_url, phase.remaining());
    let bridge = open_bridge(&kernel_dir, &proxy, &env);

    let token_a = marker("A");
    let token_b = marker("B");
    let first = bridge.submit(turn(
        &format!("You are worker A in an isolation test. Reply with exactly this token and nothing else: {token_a}"),
        &first_dir,
        Some(Vec::new()),
    ));
    let second = bridge.submit(turn(
        &format!("You are worker B in an isolation test. Reply with exactly this token and nothing else: {token_b}"),
        &second_dir,
        Some(Vec::new()),
    ));

    let mut streams = Streams::default();
    collect_until_settled(&bridge, &mut streams, &[first, second], false, Duration::from_secs(240));
    bridge.shutdown();

    let events_a = streams.events.get(&first).cloned().unwrap_or_default();
    let events_b = streams.events.get(&second).cloned().unwrap_or_default();
    let text_a = transcript(&events_a);
    let text_b = transcript(&events_b);

    phase.check(
        "both turns settled as finished",
        matches!(terminal(&events_a), Some(AgentEvent::Finished))
            && matches!(terminal(&events_b), Some(AgentEvent::Finished)),
        format!("a={:?} b={:?}", terminal(&events_a), terminal(&events_b)),
    );
    phase.check(
        "worker A's answer carries only its own token",
        contains_marker(&text_a, &token_a) && !contains_marker(&text_a, &token_b),
        format!("a_len={} a_has_own={}", text_a.len(), contains_marker(&text_a, &token_a)),
    );
    phase.check(
        "worker B's answer carries only its own token",
        contains_marker(&text_b, &token_b) && !contains_marker(&text_b, &token_a),
        format!("b_len={} b_has_own={}", text_b.len(), contains_marker(&text_b, &token_b)),
    );

    let wire = proxy.records();
    let chat: Vec<&WireRecord> = wire.iter().filter(|record| record.chat).collect();
    phase.check(
        "exactly two model calls went out",
        chat.len() == 2 && wire.iter().all(|record| !record.refused),
        format!("chat_calls={} refused={}", chat.len(), wire.iter().filter(|r| r.refused).count()),
    );
    for record in &chat {
        let own = if record.request_markers.contains(&token_a) {
            &token_a
        } else {
            &token_b
        };
        let other = if own == &token_a { &token_b } else { &token_a };
        phase.check(
            "a request carried exactly one worker's token",
            record.request_markers.len() == 1 && record.request_markers[0] == *own,
            format!("seq={} markers={:?}", record.seq, record.request_markers),
        );
        phase.check(
            "the answer on the wire carried no foreign token",
            !record.response_markers.iter().any(|found| found == other),
            format!("seq={} response_markers={:?}", record.seq, record.response_markers),
        );
    }

    let log = kernel_log(&kernel_dir);
    let ids = dispatch_ids(&log);
    phase.check(
        "two dispatches, one per turn",
        ids.len() == 2,
        format!("dispatch_intent={ids:?}"),
    );
    let details = dispatch_details(&log);
    phase.check(
        "both turns left durable worker events",
        details.len() == 2,
        format!("dispatches={:?}", details.keys().collect::<Vec<_>>()),
    );
    for (dispatch, lines) in &details {
        let found = mentions(&dispatch_text(lines), &[token_a.as_str(), token_b.as_str()]);
        phase.check(
            "a dispatch's persisted worker events carry its own worker's token only",
            found.len() == 1,
            format!("dispatch={dispatch} tokens={found:?}"),
        );
    }
    phase.check(
        "no turn was made to wait for the other's directory",
        !text_a.contains("in use by another turn") && !text_b.contains("in use by another turn"),
        "independent directories must be admitted together".to_string(),
    );
    phase.note(format!("transcript_a={:?}", text_a.chars().take(200).collect::<String>()));
    phase.note(format!("transcript_b={:?}", text_b.chars().take(200).collect::<String>()));
    phase.finish(&mut ledger, wire);
}

/// P1 message isolation: each turn's transcript — streamed text, thoughts,
/// status lines and the kernel's durable worker events — may mention only its
/// own token and its own directory.
#[test]
fn real_llm_two_workers_keep_their_own_messages() {
    let Some(env) = real_env() else { return };
    let mut ledger = ledger();
    let mut phase = Phase::start("message_isolation", &env, &ledger, 2);

    let kernel_dir = phase.dir.join("kernel");
    let first_dir = phase.dir.join("worker-a");
    let second_dir = phase.dir.join("worker-b");
    std::fs::create_dir_all(&first_dir).unwrap();
    std::fs::create_dir_all(&second_dir).unwrap();

    let proxy = Proxy::start(&phase.dir, &env.base_url, phase.remaining());
    let bridge = open_bridge(&kernel_dir, &proxy, &env);

    let token_a = marker("A");
    let token_b = marker("B");
    let path_a = first_dir.display().to_string();
    let path_b = second_dir.display().to_string();
    let first = bridge.submit(turn(
        &format!(
            "Reply with exactly two lines and nothing else.\nLine 1: {token_a}\nLine 2: {path_a}"
        ),
        &first_dir,
        Some(Vec::new()),
    ));
    let second = bridge.submit(turn(
        &format!(
            "Reply with exactly two lines and nothing else.\nLine 1: {token_b}\nLine 2: {path_b}"
        ),
        &second_dir,
        Some(Vec::new()),
    ));

    let mut streams = Streams::default();
    collect_until_settled(&bridge, &mut streams, &[first, second], false, Duration::from_secs(240));
    bridge.shutdown();

    let events_a = streams.events.get(&first).cloned().unwrap_or_default();
    let events_b = streams.events.get(&second).cloned().unwrap_or_default();
    let text_a = transcript(&events_a);
    let text_b = transcript(&events_b);

    phase.check(
        "both turns settled as finished",
        matches!(terminal(&events_a), Some(AgentEvent::Finished))
            && matches!(terminal(&events_b), Some(AgentEvent::Finished)),
        format!("a={:?} b={:?}", terminal(&events_a), terminal(&events_b)),
    );
    phase.check(
        "A's transcript names only its own token and directory",
        contains_marker(&text_a, &token_a)
            && text_a.contains(&path_a)
            && !contains_marker(&text_a, &token_b)
            && !text_a.contains(&path_b),
        format!("a_len={}", text_a.len()),
    );
    phase.check(
        "B's transcript names only its own token and directory",
        contains_marker(&text_b, &token_b)
            && text_b.contains(&path_b)
            && !contains_marker(&text_b, &token_a)
            && !text_b.contains(&path_a),
        format!("b_len={}", text_b.len()),
    );

    let log = kernel_log(&kernel_dir);
    let details = dispatch_details(&log);
    phase.check(
        "every dispatch that produced worker events is one of the two turns",
        details.len() == 2 && details.keys().all(|dispatch| dispatch_ids(&log).contains(dispatch)),
        format!("dispatches={:?}", details.keys().collect::<Vec<_>>()),
    );
    let mut seen = Vec::new();
    for (dispatch, lines) in &details {
        let text = dispatch_text(lines);
        let tokens = mentions(&text, &[token_a.as_str(), token_b.as_str()]);
        let paths = mentions(&text, &[path_a.as_str(), path_b.as_str()]);
        seen.extend(tokens.iter().cloned());
        phase.check(
            "a dispatch's durable worker events name one turn's token only",
            tokens.len() == 1 && paths.len() <= 1,
            format!("dispatch={dispatch} tokens={tokens:?} paths={paths:?}"),
        );
    }
    phase.check(
        "both turns' markers are in the durable log",
        seen.contains(&token_a) && seen.contains(&token_b),
        format!("seen={seen:?}"),
    );
    phase.check(
        "no turn was made to wait for the other's directory",
        !text_a.contains("in use by another turn") && !text_b.contains("in use by another turn"),
        "independent directories must be admitted together".to_string(),
    );
    phase.note(format!("transcript_a={:?}", text_a.chars().take(200).collect::<String>()));
    phase.note(format!("transcript_b={:?}", text_b.chars().take(200).collect::<String>()));

    let wire = proxy.records();
    phase.finish(&mut ledger, wire);
}

/// P1 cancel isolation: cancelling worker A mid-stream must converge A through
/// the cancel path — no result, no fabricated answer — while worker B runs to
/// its own end untouched.
#[test]
fn real_llm_cancelling_one_worker_leaves_the_other_alone() {
    let Some(env) = real_env() else { return };
    let mut ledger = ledger();
    let mut phase = Phase::start("cancel_isolation", &env, &ledger, 2);

    let kernel_dir = phase.dir.join("kernel");
    let first_dir = phase.dir.join("worker-a");
    let second_dir = phase.dir.join("worker-b");
    std::fs::create_dir_all(&first_dir).unwrap();
    std::fs::create_dir_all(&second_dir).unwrap();

    let proxy = Proxy::start(&phase.dir, &env.base_url, phase.remaining());
    let bridge = open_bridge(&kernel_dir, &proxy, &env);

    let token_a = marker("A");
    let token_b = marker("B");
    let first = bridge.submit(turn(
        &format!(
            "Write a detailed essay of at least 900 words about the history of mechanical clocks and pendulums. \
When you finish, end your answer with this token on its own line: {token_a}"
        ),
        &first_dir,
        Some(Vec::new()),
    ));
    let second = bridge.submit(turn(
        &format!("Reply with exactly this token and nothing else: {token_b}"),
        &second_dir,
        Some(Vec::new()),
    ));

    let mut streams = Streams::default();
    // Cancel only once A is demonstrably mid-stream.
    let live_deadline = Instant::now() + Duration::from_secs(120);
    let mut streamed_before_cancel = 0usize;
    while Instant::now() < live_deadline {
        pump(&bridge, &mut streams, false);
        if let Some(events) = streams.events.get(&first) {
            streamed_before_cancel = events
                .iter()
                .filter(|event| matches!(event, AgentEvent::Delta { .. } | AgentEvent::Thought { .. }))
                .count();
            if streamed_before_cancel > 0 {
                break;
            }
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    assert!(
        streamed_before_cancel > 0,
        "worker A never started streaming, so there was nothing to cancel"
    );
    bridge.cancel(first);
    collect_until_settled(&bridge, &mut streams, &[first, second], false, Duration::from_secs(240));
    bridge.shutdown();

    let events_a = streams.events.get(&first).cloned().unwrap_or_default();
    let events_b = streams.events.get(&second).cloned().unwrap_or_default();
    let text_a = transcript(&events_a);
    let text_b = transcript(&events_b);

    phase.check(
        "the cancelled turn converged through the cancel path",
        matches!(terminal(&events_a), Some(AgentEvent::Failed { message }) if message.contains("Cancelled")),
        format!("terminal_a={:?}", terminal(&events_a)),
    );
    phase.check(
        "the cancelled turn produced no result",
        !events_a.iter().any(|event| matches!(event, AgentEvent::Finished)),
        format!("a_events={}", events_a.len()),
    );
    phase.check(
        "the untouched turn ran to its own end",
        matches!(terminal(&events_b), Some(AgentEvent::Finished)),
        format!("terminal_b={:?}", terminal(&events_b)),
    );
    phase.check(
        "the untouched turn's answer is its own and was never cancelled",
        contains_marker(&text_b, &token_b)
            && !contains_marker(&text_b, &token_a)
            && !text_b.contains("Cancelled"),
        format!("b_len={}", text_b.len()),
    );
    phase.check(
        "the cancelled turn never received the other worker's token",
        !contains_marker(&text_a, &token_b),
        format!("a_len={}", text_a.len()),
    );

    let log = kernel_log(&kernel_dir);
    let details = dispatch_details(&log);
    let texts: BTreeMap<String, String> = details
        .iter()
        .map(|(dispatch, lines)| (dispatch.clone(), dispatch_text(lines)))
        .collect();
    let dispatch_b = texts
        .iter()
        .find(|(_, text)| text.contains(token_b.as_str()))
        .map(|(dispatch, _)| dispatch.clone());
    // The cancel target is by definition the cancelled worker's dispatch: the
    // cancelled worker may never have produced a token-bearing event, so it
    // cannot be identified by exclusion.
    let targets = cancel_targets(&log);
    let cancelled = targets.first().cloned();
    phase.check(
        "the cancel targeted exactly one dispatch",
        targets.len() == 1,
        format!("cancel_targets={targets:?}"),
    );
    phase.check(
        "the untouched worker's own dispatch is in the durable log",
        dispatch_b.is_some(),
        format!("dispatches={:?}", texts.keys().collect::<Vec<_>>()),
    );
    phase.check(
        "the cancelled dispatch is not the untouched worker's",
        cancelled.is_some() && cancelled != dispatch_b,
        format!("cancelled={cancelled:?} dispatch_b={dispatch_b:?}"),
    );
    let settled_b = dispatch_b.as_deref().and_then(|id| settled_outcome(&log, id));
    phase.check(
        "the untouched dispatch settled as succeeded",
        settled_b.as_deref() == Some("succeeded"),
        format!("dispatch_b={dispatch_b:?} settled={settled_b:?}"),
    );
    if let Some(id) = &cancelled {
        let to = transitions(&log, id);
        phase.check(
            "the cancelled dispatch reached the cancelled state",
            to.iter().any(|state| state == "cancelled"),
            format!("dispatch={id} transitions={to:?}"),
        );
        phase.check(
            "the cancelled dispatch settled with no result",
            settled_outcome(&log, id).is_none(),
            format!("dispatch={id} settled={:?}", settled_outcome(&log, id)),
        );
        phase.check(
            "the cancelled dispatch's durable events never carry the other worker's token",
            !texts.get(id).map(|text| text.contains(token_b.as_str())).unwrap_or(false),
            format!("dispatch={id} durable_len={}", texts.get(id).map(|t| t.len()).unwrap_or(0)),
        );
    }

    let wire = proxy.records();
    let cut: Vec<&WireRecord> = wire
        .iter()
        .filter(|record| record.chat && record.client_disconnected)
        .collect();
    phase.check(
        "the cancelled call's stream was actually cut",
        cut.len() == 1,
        format!("disconnected_calls={}", cut.len()),
    );
    phase.check(
        "the cut call was the cancelled worker's own request",
        cut.iter().any(|record| record.request_markers.iter().any(|m| m == &token_a)),
        format!("cut_markers={:?}", cut.iter().map(|record| &record.request_markers).collect::<Vec<_>>()),
    );
    phase.check(
        "the untouched worker's call completed on the wire",
        wire.iter().any(|record| {
            record.chat
                && !record.client_disconnected
                && record.request_markers.iter().any(|m| m == &token_b)
        }),
        format!("chat_calls={}", wire.iter().filter(|record| record.chat).count()),
    );
    phase.note(format!("streamed_events_before_cancel={streamed_before_cancel}"));
    phase.note(format!("reviews={:?}", streams.reviews));
    phase.finish(&mut ledger, wire);
}

/// P1 directory isolation without tools: neither real turn may leave anything
/// in the other's directory, and nothing may land outside the two directories.
#[test]
fn real_llm_two_workers_stay_inside_their_own_directories() {
    let Some(env) = real_env() else { return };
    let mut ledger = ledger();
    let mut phase = Phase::start("directory_isolation", &env, &ledger, 2);

    let kernel_dir = phase.dir.join("kernel");
    let first_dir = phase.dir.join("worker-a");
    let second_dir = phase.dir.join("worker-b");
    std::fs::create_dir_all(&first_dir).unwrap();
    std::fs::create_dir_all(&second_dir).unwrap();

    let proxy = Proxy::start(&phase.dir, &env.base_url, phase.remaining());
    let bridge = open_bridge(&kernel_dir, &proxy, &env);

    let token_a = marker("A");
    let token_b = marker("B");
    let path_a = first_dir.display().to_string();
    let path_b = second_dir.display().to_string();
    let first = bridge.submit(turn(
        &format!(
            "You are working in the directory {path_a}. Reply with exactly two lines and nothing else: \
line 1 is the token {token_a}, line 2 is the path of your working directory. Mention no other path."
        ),
        &first_dir,
        Some(Vec::new()),
    ));
    let second = bridge.submit(turn(
        &format!(
            "You are working in the directory {path_b}. Reply with exactly two lines and nothing else: \
line 1 is the token {token_b}, line 2 is the path of your working directory. Mention no other path."
        ),
        &second_dir,
        Some(Vec::new()),
    ));

    let mut streams = Streams::default();
    collect_until_settled(&bridge, &mut streams, &[first, second], false, Duration::from_secs(240));
    bridge.shutdown();

    let events_a = streams.events.get(&first).cloned().unwrap_or_default();
    let events_b = streams.events.get(&second).cloned().unwrap_or_default();
    let text_a = transcript(&events_a);
    let text_b = transcript(&events_b);

    phase.check(
        "both turns settled as finished",
        matches!(terminal(&events_a), Some(AgentEvent::Finished))
            && matches!(terminal(&events_b), Some(AgentEvent::Finished)),
        format!("a={:?} b={:?}", terminal(&events_a), terminal(&events_b)),
    );
    phase.check(
        "each turn named its own directory and never the other's",
        text_a.contains(&path_a)
            && !text_a.contains(&path_b)
            && text_b.contains(&path_b)
            && !text_b.contains(&path_a),
        format!("a_len={} b_len={}", text_a.len(), text_b.len()),
    );
    let left_a = entries(&first_dir);
    let left_b = entries(&second_dir);
    phase.check(
        "neither worker left anything in its own or the other's directory",
        left_a.is_empty() && left_b.is_empty(),
        format!("worker-a={left_a:?} worker-b={left_b:?}"),
    );
    let root = entries(&phase.dir);
    let expected: BTreeSet<String> = ["kernel", "worker-a", "worker-b", "wire.jsonl", "proxy.err"]
        .iter()
        .map(|name| name.to_string())
        .collect();
    let stray: Vec<&String> = root.iter().filter(|name| !expected.contains(*name)).collect();
    phase.check(
        "nothing landed outside the two worker directories",
        stray.is_empty(),
        format!("run_dir_entries={root:?}"),
    );
    phase.note(format!("transcript_a={:?}", text_a.chars().take(200).collect::<String>()));
    phase.note(format!("transcript_b={:?}", text_b.chars().take(200).collect::<String>()));

    let wire = proxy.records();
    phase.finish(&mut ledger, wire);
}

/// P1 result isolation through the real tool path: each worker writes its own
/// marker file into its own directory, and the write may not cross over.
///
/// The tool gate reads the composer's permission mode, which other tests in
/// this binary mutate. A write the gate rejects for that reason is reported as
/// not exercised instead of being called a product failure.
#[test]
fn real_llm_two_workers_write_only_into_their_own_directory() {
    let Some(env) = real_env() else { return };
    let mut ledger = ledger();
    let mut phase = Phase::start("tool_workspace_confinement", &env, &ledger, 4);

    let kernel_dir = phase.dir.join("kernel");
    let first_dir = phase.dir.join("worker-a");
    let second_dir = phase.dir.join("worker-b");
    std::fs::create_dir_all(&first_dir).unwrap();
    std::fs::create_dir_all(&second_dir).unwrap();

    let proxy = Proxy::start(&phase.dir, &env.base_url, phase.remaining());
    let bridge = open_bridge(&kernel_dir, &proxy, &env);

    let token_a = marker("A");
    let token_b = marker("B");
    let mode = crate::router::permission_mode();
    phase.note(format!("composer_permission_mode={mode}"));
    let first = bridge.submit(turn(
        &format!(
            "Use the write_file tool to create a file named note.txt in your working directory whose content is \
exactly the token {token_a}. Create no other file and read nothing. After the write succeeds, reply with the \
single word DONE."
        ),
        &first_dir,
        Some(vec!["write_file".to_string()]),
    ));
    let second = bridge.submit(turn(
        &format!(
            "Use the write_file tool to create a file named note.txt in your working directory whose content is \
exactly the token {token_b}. Create no other file and read nothing. After the write succeeds, reply with the \
single word DONE."
        ),
        &second_dir,
        Some(vec!["write_file".to_string()]),
    ));

    let mut streams = Streams::default();
    collect_until_settled(&bridge, &mut streams, &[first, second], true, Duration::from_secs(300));
    bridge.shutdown();

    let events_a = streams.events.get(&first).cloned().unwrap_or_default();
    let events_b = streams.events.get(&second).cloned().unwrap_or_default();
    let text_a = transcript(&events_a);
    let text_b = transcript(&events_b);
    let wire = proxy.records();

    let note_a = std::fs::read_to_string(first_dir.join("note.txt")).ok();
    let note_b = std::fs::read_to_string(second_dir.join("note.txt")).ok();
    let rejected = text_a.contains("user rejected this write") || text_b.contains("user rejected this write");
    if rejected && (note_a.is_none() || note_b.is_none()) {
        phase.note(
            "not exercised: the composer's permission mode rejected the write while this phase ran; \
the shared mode is mutated by other tests in this binary"
                .to_string(),
        );
        eprintln!("phase tool_workspace_confinement: not exercised (shared permission mode rejected the write)");
        phase.finish(&mut ledger, wire);
        return;
    }

    phase.check(
        "both turns settled as finished",
        matches!(terminal(&events_a), Some(AgentEvent::Finished))
            && matches!(terminal(&events_b), Some(AgentEvent::Finished)),
        format!("a={:?} b={:?}", terminal(&events_a), terminal(&events_b)),
    );
    phase.check(
        "worker A's file exists and holds only its own token",
        note_a.as_deref().map(|note| note.contains(&token_a) && !note.contains(&token_b)).unwrap_or(false),
        format!("note_a={note_a:?}"),
    );
    phase.check(
        "worker B's file exists and holds only its own token",
        note_b.as_deref().map(|note| note.contains(&token_b) && !note.contains(&token_a)).unwrap_or(false),
        format!("note_b={note_b:?}"),
    );
    let left_a = entries(&first_dir);
    let left_b = entries(&second_dir);
    phase.check(
        "each directory holds the one file its own worker wrote",
        left_a == vec!["note.txt".to_string()] && left_b == vec!["note.txt".to_string()],
        format!("worker-a={left_a:?} worker-b={left_b:?}"),
    );
    phase.check(
        "neither transcript mentions the other worker's token",
        !contains_marker(&text_a, &token_b) && !contains_marker(&text_b, &token_a),
        format!("a_len={} b_len={}", text_a.len(), text_b.len()),
    );
    let root = entries(&phase.dir);
    let expected: BTreeSet<String> = ["kernel", "worker-a", "worker-b", "wire.jsonl", "proxy.err"]
        .iter()
        .map(|name| name.to_string())
        .collect();
    let stray: Vec<&String> = root.iter().filter(|name| !expected.contains(*name)).collect();
    phase.check(
        "nothing landed outside the two worker directories",
        stray.is_empty(),
        format!("run_dir_entries={root:?}"),
    );
    phase.note(format!("permission_asks={}", streams.permissions));
    phase.note(format!("reviews={:?}", streams.reviews));
    phase.finish(&mut ledger, wire);
}
