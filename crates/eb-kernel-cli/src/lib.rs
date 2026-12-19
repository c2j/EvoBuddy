//! Headless entry point for the EvoBuddy kernel (FEAT#55 phase 1).
//!
//! One invocation is one client: it takes the data-dir lock, creates a run and
//! a task, dispatches, streams the durable event log by cursor (never the
//! lossy live queue), answers approvals by explicit policy, optionally
//! cancels, and shuts the kernel down. Every kernel rule stays in
//! `eb-kernel` — this crate only sequences the calls.
//!
//! An invocation whose first argument names an operator command (`mailbox`,
//! `approve`, `wake`, `audit`, `cancel`) is the other kind of client: an
//! **observer** that addresses an existing run, owns nothing and cancels
//! nothing on exit; an explicit `cancel` command delegates a cancel target to
//! the kernel's own rules and audit ([`operator`]). The same commands are
//! available on stdin while a run is in
//! flight (`--operator-stdin`), which is the only way to answer an approval
//! from a separate entry: a pending approval does not survive an owner
//! restart, and one data directory has one owner.
//!
//! Output is JSON lines: one durable event per line, plus `{"cli":"note"}` and
//! a final `{"cli":"summary"}`. Exit codes:
//!
//! | code | meaning                                        |
//! |------|------------------------------------------------|
//! | 0    | dispatch succeeded / operator command accepted |
//! | 1    | dispatch failed, refused, or operator refused  |
//! | 2    | usage / configuration / data-dir lock error    |
//! | 3    | the attempt needs a human verdict (review)     |
//! | 4    | the attempt was cancelled                      |
//! | 5    | the wait timed out                             |

pub mod operator;

use eb_kernel::*;
use serde_json::{json, Value};
use std::collections::HashSet;
use std::fs::OpenOptions;
use std::io::{BufRead, Write};
use std::path::{Path, PathBuf};
use std::sync::mpsc::Receiver;
use std::sync::Arc;
use std::time::{Duration, Instant};

pub const USAGE: &str = "\
eb-kernel-cli — headless entry to the EvoBuddy kernel (FEAT#55 phase 1)

USAGE:
  eb-kernel-cli --data-dir DIR --workdir DIR --prompt TEXT [OPTIONS]
  eb-kernel-cli <mailbox|approve|wake|audit|cancel> --data-dir DIR [OPTIONS]

REQUIRED (run):
  --data-dir DIR        kernel state directory (owner.lock, state.json, events.jsonl)
  --workdir DIR         working directory for a worker (repeatable, one per --prompt)
  --prompt TEXT         task prompt (repeatable; parallel tasks need independent workdirs)

OPTIONS (run):
  --goal TEXT           run goal (default: \"cli run\")
  --factory ID          backend factory to dispatch to (default: acp)
  --acp-program PATH    ACP agent executable (default: $EVOBUDDY_ACP_PROGRAM)
  --acp-arg ARG         extra ACP agent argument (repeatable)
  --acp-timeout-secs N  silence before the agent is killed (default: 180)
  --requires-approval   the worker asks for permission decisions mid-turn
  --read-only           read-only worker
  --approval POLICY     allow | deny | stdin (default: none — asks stay pending)
  --operator-stdin      read operator commands from stdin while the run waits
                        (observer session; excludes --approval stdin)
  --cancel-after-ms N   cancel the dispatch N ms after it starts
  --cancel-grace-ms N   kernel cancel grace (default: 5000)
  --timeout-ms N        stop waiting after N ms (default: 120000)
  --events-out FILE     also append every event as JSON to FILE
  --quiet               do not print events to stdout (notes and summary stay)
  -h, --help            print this help
";

/// How the CLI answers a pending approval. `None` never answers: an ask stays
/// pending until it expires, which is the kernel's no-client rule.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ApprovalPolicy {
    None,
    Allow,
    Deny,
    Stdin,
}

#[derive(Clone, Debug)]
pub struct Options {
    pub help: bool,
    pub data_dir: Option<PathBuf>,
    /// One `--workdir` per `--prompt`, in order: two writable workers may not
    /// share a directory, so parallel tasks need independent ones.
    pub workdirs: Vec<PathBuf>,
    pub prompts: Vec<String>,
    pub goal: String,
    pub factory: String,
    pub acp_program: Option<String>,
    pub acp_args: Vec<String>,
    pub acp_timeout_secs: Option<u64>,
    pub requires_approval: bool,
    pub read_only: bool,
    pub approval: ApprovalPolicy,
    /// Read operator commands from stdin while the run waits. They execute on
    /// a second, observer session in this process.
    pub operator_stdin: bool,
    pub cancel_after: Option<Duration>,
    pub cancel_grace: Duration,
    pub timeout: Duration,
    pub events_out: Option<PathBuf>,
    pub quiet: bool,
}

impl Default for Options {
    fn default() -> Self {
        Self {
            help: false,
            data_dir: None,
            workdirs: Vec::new(),
            prompts: Vec::new(),
            goal: "cli run".into(),
            factory: "acp".into(),
            acp_program: None,
            acp_args: Vec::new(),
            acp_timeout_secs: None,
            requires_approval: false,
            read_only: false,
            approval: ApprovalPolicy::None,
            operator_stdin: false,
            cancel_after: None,
            cancel_grace: Duration::from_millis(5000),
            timeout: Duration::from_millis(120_000),
            events_out: None,
            quiet: false,
        }
    }
}

fn take_value(
    args: &[String],
    index: &mut usize,
    flag: &str,
    inline: Option<String>,
) -> Result<String, String> {
    if let Some(value) = inline {
        return Ok(value);
    }
    let value = args
        .get(*index)
        .cloned()
        .ok_or_else(|| format!("{flag} needs a value"))?;
    *index += 1;
    Ok(value)
}

fn no_value(flag: &str, inline: Option<String>) -> Result<(), String> {
    match inline {
        Some(value) => Err(format!("{flag} takes no value (got {value:?})")),
        None => Ok(()),
    }
}

fn parse_millis(flag: &str, raw: &str) -> Result<Duration, String> {
    raw.parse::<u64>()
        .map(Duration::from_millis)
        .map_err(|_| format!("{flag} needs a non-negative integer, got {raw:?}"))
}

pub fn parse(args: &[String]) -> Result<Options, String> {
    let mut options = Options::default();
    let mut index = 0usize;
    while index < args.len() {
        let arg = args[index].clone();
        index += 1;
        let (flag, inline) = match arg.split_once('=') {
            Some((flag, value)) => (flag.to_string(), Some(value.to_string())),
            None => (arg.clone(), None),
        };
        match flag.as_str() {
            "-h" | "--help" => {
                no_value(&flag, inline)?;
                options.help = true;
            }
            "--data-dir" => {
                options.data_dir = Some(PathBuf::from(take_value(args, &mut index, &flag, inline)?))
            }
            "--workdir" => {
                options.workdirs.push(PathBuf::from(take_value(args, &mut index, &flag, inline)?))
            }
            "--prompt" => options.prompts.push(take_value(args, &mut index, &flag, inline)?),
            "--goal" => options.goal = take_value(args, &mut index, &flag, inline)?,
            "--factory" => options.factory = take_value(args, &mut index, &flag, inline)?,
            "--acp-program" => {
                options.acp_program = Some(take_value(args, &mut index, &flag, inline)?)
            }
            "--acp-arg" => options.acp_args.push(take_value(args, &mut index, &flag, inline)?),
            "--acp-timeout-secs" => {
                let raw = take_value(args, &mut index, &flag, inline)?;
                options.acp_timeout_secs = Some(
                    raw.parse::<u64>()
                        .map_err(|_| format!("{flag} needs a non-negative integer, got {raw:?}"))?,
                );
            }
            "--requires-approval" => {
                no_value(&flag, inline)?;
                options.requires_approval = true;
            }
            "--read-only" => {
                no_value(&flag, inline)?;
                options.read_only = true;
            }
            "--approval" => {
                let raw = take_value(args, &mut index, &flag, inline)?;
                options.approval = match raw.as_str() {
                    "allow" => ApprovalPolicy::Allow,
                    "deny" => ApprovalPolicy::Deny,
                    "stdin" => ApprovalPolicy::Stdin,
                    other => return Err(format!("--approval must be allow|deny|stdin, got {other:?}")),
                };
            }
            "--operator-stdin" => {
                no_value(&flag, inline)?;
                options.operator_stdin = true;
            }
            "--cancel-after-ms" => {
                let raw = take_value(args, &mut index, &flag, inline)?;
                options.cancel_after = Some(parse_millis(&flag, &raw)?);
            }
            "--cancel-grace-ms" => {
                let raw = take_value(args, &mut index, &flag, inline)?;
                options.cancel_grace = parse_millis(&flag, &raw)?;
            }
            "--timeout-ms" => {
                let raw = take_value(args, &mut index, &flag, inline)?;
                options.timeout = parse_millis(&flag, &raw)?;
            }
            "--events-out" => {
                options.events_out = Some(PathBuf::from(take_value(args, &mut index, &flag, inline)?))
            }
            "--quiet" => {
                no_value(&flag, inline)?;
                options.quiet = true;
            }
            other => return Err(format!("unknown flag {other:?}\n\n{USAGE}")),
        }
    }
    Ok(options)
}

/// Everything the entry point needs from the outside world. Tests inject a
/// scripted backend here instead of a real agent process.
pub struct Io<'a> {
    pub out: &'a mut dyn Write,
    /// `Send` because `--operator-stdin` reads it from a scoped thread while
    /// the run loop keeps draining events.
    pub input: &'a mut (dyn BufRead + Send),
    pub factories: Vec<Arc<dyn AgentFactory>>,
}

fn write_line(out: &mut dyn Write, value: &Value) {
    let _ = writeln!(out, "{value}");
    let _ = out.flush();
}

fn note(out: &mut dyn Write, detail: impl Into<String>) {
    write_line(out, &json!({ "cli": "note", "detail": detail.into() }));
}

/// The ACP config for this invocation, or `None` when no agent is configured.
fn acp_config(options: &Options) -> Result<Option<AcpConfig>, String> {
    let from_env = AcpConfig::from_env();
    let program = options
        .acp_program
        .clone()
        .or_else(|| from_env.as_ref().map(|config| config.program.clone()));
    let Some(program) = program.filter(|value| !value.trim().is_empty()) else {
        return Ok(None);
    };
    let mut config = from_env.unwrap_or_else(|| AcpConfig::new(program.clone()));
    config.program = program;
    config.args.extend(options.acp_args.iter().cloned());
    if let Some(secs) = options.acp_timeout_secs {
        config.inactivity_timeout = Duration::from_secs(secs);
    }
    Ok(Some(config))
}

fn answer_approvals(
    kernel: &Kernel,
    ctl: &SessionHandle,
    options: &Options,
    input: &mut dyn BufRead,
    out: &mut dyn Write,
    seen: &mut HashSet<ApprovalId>,
) {
    for record in kernel.list_pending_approvals(ctl) {
        if !seen.insert(record.id.clone()) {
            continue;
        }
        let decision = match options.approval {
            ApprovalPolicy::None => {
                note(
                    out,
                    format!(
                        "approval {} is pending and no --approval policy was given; leaving it unanswered",
                        record.id
                    ),
                );
                continue;
            }
            ApprovalPolicy::Allow => Some(true),
            ApprovalPolicy::Deny => Some(false),
            ApprovalPolicy::Stdin => {
                write_line(
                    out,
                    &json!({
                        "cli": "ask",
                        "approval": record.id,
                        "grant_version": record.grant_version,
                        "scope": record.scope,
                        "detail": "answer allow|deny"
                    }),
                );
                let mut line = String::new();
                match input.read_line(&mut line) {
                    Ok(0) => {
                        note(out, "stdin is closed; leaving the ask unanswered");
                        continue;
                    }
                    Ok(_) => match line.trim().to_ascii_lowercase().as_str() {
                        "allow" | "y" | "yes" => Some(true),
                        "deny" | "n" | "no" => Some(false),
                        other => {
                            note(out, format!("unrecognised answer {other:?}; leaving the ask unanswered"));
                            continue;
                        }
                    },
                    Err(error) => {
                        note(out, format!("could not read the answer: {error}"));
                        continue;
                    }
                }
            }
        };
        let Some(allow) = decision else { continue };
        match kernel.respond_approval(ctl, &record.id, record.grant_version, allow) {
            Ok(()) => note(out, format!("answered approval {} with {}", record.id, if allow { "allow" } else { "deny" })),
            Err(error) => note(out, format!("could not answer approval {}: {error}", record.id)),
        }
    }
}

/// Print every event after `cursor` and advance it. Cursor reads come from the
/// durable log, so nothing is lost between polls.
fn drain_events(
    kernel: &Kernel,
    cursor: &mut EventCursor,
    out: &mut dyn Write,
    events_file: &mut Option<std::fs::File>,
    quiet: bool,
) -> Result<(), String> {
    for event in kernel.events_since(*cursor) {
        *cursor = event.next_cursor();
        let line = serde_json::to_string(&event)
            .map_err(|error| format!("could not encode event {}: {error}", event.seq))?;
        if !quiet {
            let _ = writeln!(out, "{line}");
        }
        if let Some(file) = events_file.as_mut() {
            let _ = writeln!(file, "{line}");
        }
    }
    let _ = out.flush();
    Ok(())
}

/// One invocation: an operator command, or a headless session. `Ok(code)` is
/// the process exit code; `Err` is a usage, configuration or data-dir lock
/// failure (exit code 2).
pub fn run(args: &[String], io: Io<'_>) -> Result<i32, String> {
    let Io { out, input, factories } = io;
    if operator::leading_command(args).is_some() {
        return operator::run_operator(args, out);
    }
    let args: Vec<String> = match args.first().map(String::as_str) {
        Some("run") => args[1..].to_vec(),
        Some(word) if !word.starts_with('-') => {
            return Err(format!("unknown command {word:?}\n\n{}", operator::USAGE));
        }
        _ => args.to_vec(),
    };
    let options = parse(&args)?;
    if options.help {
        let _ = write!(out, "{USAGE}\n{}", operator::USAGE);
        return Ok(0);
    }
    let data_dir = options
        .data_dir
        .clone()
        .ok_or_else(|| format!("--data-dir is required\n\n{USAGE}"))?;
    if options.workdirs.is_empty() {
        return Err(format!("--workdir is required\n\n{USAGE}"));
    }
    if options.prompts.is_empty() {
        return Err(format!("--prompt is required\n\n{USAGE}"));
    }
    if options.prompts.len() != options.workdirs.len() {
        return Err(format!(
            "--prompt and --workdir must come in pairs ({} prompt(s), {} workdir(s))",
            options.prompts.len(),
            options.workdirs.len()
        ));
    }
    if options.operator_stdin && options.approval == ApprovalPolicy::Stdin {
        return Err("--operator-stdin and --approval stdin both read stdin".into());
    }
    if !options.operator_stdin {
        return session(&options, &data_dir, out, input, factories, None);
    }
    // A scoped reader keeps the loop draining events and answering asks while
    // the operator is thinking; blocking on stdin here would stall both.
    let mut no_input = "".as_bytes();
    std::thread::scope(|scope| {
        let (lines, received) = std::sync::mpsc::channel::<String>();
        scope.spawn(move || {
            let mut line = String::new();
            loop {
                line.clear();
                match input.read_line(&mut line) {
                    Ok(0) | Err(_) => break,
                    Ok(_) => {
                        let command = line.trim().to_string();
                        if !command.is_empty() && lines.send(command).is_err() {
                            break;
                        }
                    }
                }
            }
        });
        session(&options, &data_dir, out, &mut no_input, factories, Some(&received))
    })
}

/// The run itself: own the directory, plan every task, dispatch, stream the
/// durable log, answer asks by policy, serve the operator console, settle and
/// shut down.
fn session(
    options: &Options,
    data_dir: &Path,
    out: &mut dyn Write,
    input: &mut (dyn BufRead + Send),
    factories: Vec<Arc<dyn AgentFactory>>,
    operator_lines: Option<&Receiver<String>>,
) -> Result<i32, String> {
    let mut factories = factories;
    let injected: Vec<String> = factories.iter().map(|f| f.id().to_string()).collect();
    match acp_config(options)? {
        Some(config) => factories.push(Arc::new(AcpFactory::new(config))),
        None => {
            if options.factory == "acp" && !injected.iter().any(|id| id == "acp") {
                return Err(
                    "no ACP agent program configured: pass --acp-program or set EVOBUDDY_ACP_PROGRAM"
                        .into(),
                );
            }
        }
    }

    let kernel = Kernel::open(
        data_dir,
        factories,
        KernelConfig { cancel_grace: options.cancel_grace, ..KernelConfig::default() },
    )
    .map_err(|error| format!("could not open {}: {error}", data_dir.display()))?;
    let ctl = kernel.control_session();
    let operator = operator_lines.map(|_| kernel.observer_session());

    let nonce = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or_default();
    let run_id = kernel
        .create_run(&ctl, &options.goal, IdempotencyKey::new(format!("cli-run-{nonce}")))
        .map_err(|error| format!("could not create the run: {error}"))?;

    // Every task is planned before the first worker is started: independent
    // workdirs must overlap, and no attempt may settle before the last intent
    // is durable.
    let mut tasks: Vec<TaskId> = Vec::new();
    for (position, (prompt, workdir)) in options
        .prompts
        .iter()
        .cloned()
        .zip(options.workdirs.iter().cloned())
        .enumerate()
    {
        let task_id = kernel
            .add_task(
                &ctl,
                &run_id,
                TaskSpec {
                    prompt,
                    workdir,
                    agent_factory: options.factory.clone(),
                    read_only: options.read_only,
                    requires_approval: options.requires_approval,
                    legacy_grant: None,
                    meta: Value::Null,
                },
                IdempotencyKey::new(format!("cli-task-{nonce}-{position}")),
            )
            .map_err(|error| format!("could not add task {position}: {error}"))?;
        tasks.push(task_id);
    }

    let items: Vec<(TaskId, IdempotencyKey)> = tasks
        .into_iter()
        .enumerate()
        .map(|(position, task)| {
            (task, IdempotencyKey::new(format!("cli-dispatch-{nonce}-{position}")))
        })
        .collect();
    let mut dispatches: Vec<(TaskId, DispatchId)> = Vec::new();
    let mut refused = false;
    for (position, result) in kernel.dispatch_batch(&ctl, &items).into_iter().enumerate() {
        match result {
            Ok(dispatch) => dispatches.push((items[position].0.clone(), dispatch)),
            Err(error) => {
                refused = true;
                note(out, format!("dispatch refused for task {position}: {error}"));
            }
        }
    }
    if dispatches.is_empty() {
        drop(operator);
        drop(ctl);
        kernel.shutdown();
        return Ok(1);
    }

    let mut events_file = match &options.events_out {
        Some(path) => Some(
            OpenOptions::new()
                .create(true)
                .append(true)
                .open(path)
                .map_err(|error| format!("could not open {}: {error}", path.display()))?,
        ),
        None => None,
    };

    let started = Instant::now();
    let mut cursor = EventCursor(0);
    let mut seen: HashSet<ApprovalId> = HashSet::new();
    let mut cancelled: HashSet<DispatchId> = HashSet::new();
    let mut timed_out = false;
    loop {
        drain_events(&kernel, &mut cursor, out, &mut events_file, options.quiet)?;

        answer_approvals(&kernel, &ctl, options, input, out, &mut seen);

        if let (Some(lines), Some(operator)) = (operator_lines, operator.as_ref()) {
            while let Ok(line) = lines.try_recv() {
                match operator::parse_line(&line) {
                    Ok(request) => {
                        if operator::execute(&kernel, operator, &request, out) != 0 {
                            note(out, format!("operator command {line:?} was refused"));
                        }
                    }
                    Err(error) => {
                        note(out, format!("operator command {line:?} is not usable: {error}"));
                    }
                }
            }
        }

        if let Some(after) = options.cancel_after {
            if started.elapsed() >= after {
                for (_, dispatch) in &dispatches {
                    if cancelled.contains(dispatch) {
                        continue;
                    }
                    let live = kernel
                        .get_dispatch(dispatch)
                        .map(|record| !record.status.is_terminal())
                        .unwrap_or(false);
                    if !live {
                        continue;
                    }
                    cancelled.insert(dispatch.clone());
                    match kernel.cancel_dispatch(&ctl, dispatch) {
                        Ok(()) => note(out, format!("cancel requested for {dispatch}")),
                        Err(error) => note(out, format!("could not cancel {dispatch}: {error}")),
                    }
                }
            }
        }

        // An attempt awaiting a human verdict counts as done: the CLI can
        // never give that verdict.
        let all_done = dispatches.iter().all(|(_, dispatch)| {
            let Some(record) = kernel.get_dispatch(dispatch) else { return true };
            if record.status == DispatchStatus::NeedsReview {
                return true;
            }
            record.status.is_terminal()
                && kernel
                    .worker(&record.worker)
                    .map(|worker| worker.status == WorkerStatus::Exited)
                    .unwrap_or(false)
        });
        if all_done {
            break;
        }
        if started.elapsed() >= options.timeout {
            timed_out = true;
            note(out, format!("timed out after {}ms", options.timeout.as_millis()));
            break;
        }
        std::thread::sleep(Duration::from_millis(25));
    }
    // The loop breaks on state, not on the log: whatever the last transitions
    // appended (the settle, an approval answer) must still be printed.
    drain_events(&kernel, &mut cursor, out, &mut events_file, options.quiet)?;

    let mut reports = Vec::new();
    let mut review = false;
    let mut failed = refused;
    let mut cancelled_any = false;
    for (task, dispatch) in &dispatches {
        let record = kernel.get_dispatch(dispatch);
        let status = record.as_ref().map(|d| d.status);
        match status {
            Some(DispatchStatus::NeedsReview) => review = true,
            Some(DispatchStatus::Cancelled) => cancelled_any = true,
            Some(DispatchStatus::Succeeded) => {}
            _ => failed = true,
        }
        reports.push(json!({
            "task": task,
            "dispatch": dispatch,
            "status": status,
            "outcome": record.as_ref().and_then(|d| d.outcome.clone()),
            "worker_status": record
                .as_ref()
                .and_then(|d| kernel.worker(&d.worker))
                .map(|worker| worker.status),
        }));
    }
    write_line(
        out,
        &json!({
            "cli": "summary",
            "run": run_id,
            "dispatches": reports,
            "timed_out": timed_out,
        }),
    );

    drop(operator);
    drop(ctl);
    kernel.shutdown();

    Ok(if timed_out {
        5
    } else if review {
        3
    } else if failed {
        1
    } else if cancelled_any {
        4
    } else {
        0
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(list: &[&str]) -> Vec<String> {
        list.iter().map(|value| value.to_string()).collect()
    }

    #[test]
    fn required_flags_are_reported_together() {
        let error = run(
            &args(&[]),
            Io { out: &mut Vec::new(), input: &mut "".as_bytes(), factories: Vec::new() },
        )
        .unwrap_err();
        assert!(error.contains("--data-dir is required"), "{error}");
    }

    #[test]
    fn unknown_flags_and_missing_values_are_usage_errors() {
        assert!(parse(&args(&["--nope"])).unwrap_err().contains("unknown flag"));
        assert!(parse(&args(&["--prompt"])).unwrap_err().contains("needs a value"));
        assert!(parse(&args(&["--quiet=yes"])).unwrap_err().contains("takes no value"));
        assert!(parse(&args(&["--timeout-ms", "soon"])).unwrap_err().contains("non-negative"));
        assert!(parse(&args(&["--approval", "maybe"])).unwrap_err().contains("allow|deny|stdin"));
    }

    #[test]
    fn flags_parse_in_both_spellings() {
        let options = parse(&args(&[
            "--data-dir=/tmp/d",
            "--workdir",
            "/tmp/w",
            "--prompt=hi",
            "--approval",
            "deny",
            "--cancel-after-ms",
            "250",
            "--read-only",
        ]))
        .unwrap();
        assert_eq!(options.data_dir, Some(PathBuf::from("/tmp/d")));
        assert_eq!(options.workdirs, vec![PathBuf::from("/tmp/w")]);
        assert_eq!(options.prompts, vec!["hi".to_string()]);
        assert_eq!(options.approval, ApprovalPolicy::Deny);
        assert_eq!(options.cancel_after, Some(Duration::from_millis(250)));
        assert!(options.read_only);
        assert_eq!(options.factory, "acp");
    }

    #[test]
    fn help_prints_the_usage_and_exits_zero() {
        let mut out = Vec::new();
        let code = run(
            &args(&["--help"]),
            Io { out: &mut out, input: &mut "".as_bytes(), factories: Vec::new() },
        )
        .unwrap();
        assert_eq!(code, 0);
        let text = String::from_utf8(out).unwrap();
        assert!(text.contains("--data-dir DIR"), "{text}");
    }

    #[test]
    fn an_unconfigured_acp_backend_is_refused_before_any_state_is_written() {
        let dir = std::env::temp_dir().join(format!("eb-kernel-cli-unconfigured-{}", std::process::id()));
        let error = run(
            &args(&[
                "--data-dir",
                dir.to_str().unwrap(),
                "--workdir",
                dir.to_str().unwrap(),
                "--prompt",
                "hi",
            ]),
            Io { out: &mut Vec::new(), input: &mut "".as_bytes(), factories: Vec::new() },
        )
        .unwrap_err();
        assert!(error.contains("no ACP agent program configured"), "{error}");
        assert!(!dir.join("state.json").exists(), "a refused invocation must not open the store");
    }
}
