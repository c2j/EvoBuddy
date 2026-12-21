//! Operator entries: the short-lived CLI side of the P2 mailbox, approvals and
//! cross-entry audit (docs §13.1).
//!
//! Every command here runs on an **observer** session. An observer addresses
//! an existing run explicitly, owns nothing, and its exit cancels nothing —
//! the P0.1 contract that keeps a one-shot command from cancelling a live run
//! by adopting it. Cancellation happens only through an explicit `cancel`
//! command, which delegates to the kernel's own `cancel_run` / `cancel_dispatch`
//! ownership and audit rules. For the same reason an operator invocation never
//! calls [`Kernel::shutdown`]: that cancels every non-terminal run in the
//! directory without an explicit target.
//!
//! The kernel owns every rule (identity binding, idempotency, refusal codes);
//! this module only sequences calls and prints what they returned.
//!
//! This is the kernel control plane's only external entry. An MCP transport is
//! a settled no (docs §13.16): it would be a second transport for exactly
//! these calls, and a separate process cannot reach a live owner's pending
//! approvals. A stdio MCP server maps onto this module only after the host
//! grows an in-process observer channel.

use eb_kernel::*;
use serde_json::{json, Value};
use std::io::Write;
use std::path::PathBuf;

/// Which operator entry was asked for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Command {
    Mailbox,
    Approve,
    Wake,
    Audit,
    Cancel,
}

impl Command {
    pub fn as_str(self) -> &'static str {
        match self {
            Command::Mailbox => "mailbox",
            Command::Approve => "approve",
            Command::Wake => "wake",
            Command::Audit => "audit",
            Command::Cancel => "cancel",
        }
    }
}

/// Message-state filter: `--state open` is the "still unprocessed" set, any
/// other name is one exact state, and no filter lists everything.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StateFilter {
    Any,
    Open,
    Exact(MessageState),
}

/// One parsed operator command. Shared by the standalone invocation and by the
/// `--operator-stdin` console of a live run.
#[derive(Clone, Debug)]
pub struct Request {
    pub command: Command,
    pub data_dir: Option<PathBuf>,
    pub run: Option<RunId>,
    pub dispatch: Option<DispatchId>,
    pub state: StateFilter,
    pub kind: Option<MessageKind>,
    pub approval: Option<ApprovalId>,
    pub verdict: Option<bool>,
    pub grant_version: Option<u64>,
    pub reason: String,
    pub limit: usize,
    pub key: Option<String>,
    pub op: Option<String>,
    pub session_kind: Option<String>,
    pub allowed: Option<bool>,
    pub target: Option<String>,
    pub since: u64,
    pub all: bool,
}

impl Default for Request {
    fn default() -> Self {
        Self {
            command: Command::Mailbox,
            data_dir: None,
            run: None,
            dispatch: None,
            state: StateFilter::Any,
            kind: None,
            approval: None,
            verdict: None,
            grant_version: None,
            reason: "cli operator".into(),
            limit: 64,
            key: None,
            op: None,
            session_kind: None,
            allowed: None,
            target: None,
            since: 0,
            all: false,
        }
    }
}

pub const USAGE: &str = "\
OPERATOR COMMANDS (observer session: owns nothing, exit cancels nothing)

  eb-kernel-cli --data-dir DIR mailbox [--run RUN] [--dispatch DISPATCH]
                                     [--state STATE] [--kind KIND]
  eb-kernel-cli --data-dir DIR approve --approval ID --verdict allow|deny
                                     [--grant-version N]
  eb-kernel-cli --data-dir DIR wake --run RUN [--reason TEXT] [--limit N] [--key KEY]
  eb-kernel-cli --data-dir DIR audit [--op OP] [--session-kind control|observer]
                                     [--allowed true|false] [--target TEXT] [--since SEQ]
  eb-kernel-cli --data-dir DIR cancel --run RUN
  eb-kernel-cli --data-dir DIR cancel --dispatch DISPATCH
  eb-kernel-cli --data-dir DIR cancel --all

  --state  queued|delivered|read|handled|settled|dropped|open|all (default: all)
  --kind   instruction|question|answer|result|status|wake
  --limit  how many unprocessed messages a wake redelivers (default: 64)
  --key    idempotency key for the wake marker (default: cli-wake:<run>:<reason>)

A wake redelivers unprocessed coordinator mail and writes one wake marker; it
never dispatches. Repeating it with the same key replays the same marker.

A cancel names exactly one target: --run cancels a whole run, --dispatch cancels
one dispatch, and --all cancels every non-terminal run in the directory. It maps
onto the kernel cancel_run / cancel_dispatch rules and audit entries; an operator
session still never cancels anything on exit.

The data directory must have no live owner: an operator invocation is a client
of the one state owner, never a second dispatcher. A live owner is reported as
a conflict (exit 2).
";

fn parse_id<T: std::str::FromStr<Err = ()>>(flag: &str, raw: &str) -> Result<T, String> {
    raw.parse::<T>()
        .map_err(|_| format!("{flag} needs an id of the right kind, got {raw:?}"))
}

fn parse_state(raw: &str) -> Result<StateFilter, String> {
    Ok(match raw {
        "all" => StateFilter::Any,
        "open" => StateFilter::Open,
        "queued" => StateFilter::Exact(MessageState::Queued),
        "delivered" => StateFilter::Exact(MessageState::Delivered),
        "read" => StateFilter::Exact(MessageState::Read),
        "handled" => StateFilter::Exact(MessageState::Handled),
        "settled" => StateFilter::Exact(MessageState::Settled),
        "dropped" => StateFilter::Exact(MessageState::Dropped),
        other => {
            return Err(format!(
                "--state must be queued|delivered|read|handled|settled|dropped|open|all, got {other:?}"
            ))
        }
    })
}

fn parse_kind(raw: &str) -> Result<MessageKind, String> {
    Ok(match raw {
        "instruction" => MessageKind::Instruction,
        "question" => MessageKind::Question,
        "answer" => MessageKind::Answer,
        "result" => MessageKind::Result,
        "status" => MessageKind::Status,
        "wake" => MessageKind::Wake,
        other => {
            return Err(format!(
                "--kind must be instruction|question|answer|result|status|wake, got {other:?}"
            ))
        }
    })
}

fn parse_bool(flag: &str, raw: &str) -> Result<bool, String> {
    match raw {
        "true" => Ok(true),
        "false" => Ok(false),
        other => Err(format!("{flag} must be true|false, got {other:?}")),
    }
}

fn command_of(word: &str) -> Option<Command> {
    match word {
        "mailbox" => Some(Command::Mailbox),
        "approve" => Some(Command::Approve),
        "wake" => Some(Command::Wake),
        "audit" => Some(Command::Audit),
        "cancel" => Some(Command::Cancel),
        _ => None,
    }
}

/// The operator command named by the first argument, if any. It has to come
/// first: everything else in an invocation is a flag or a flag's value.
pub fn leading_command(args: &[String]) -> Option<Command> {
    command_of(args.first()?.as_str())
}

/// Parse a standalone invocation (`--data-dir DIR <command> [flags]`) or one
/// console line (`<command> [flags]`, no data dir).
pub fn parse(args: &[String]) -> Result<Request, String> {
    let mut request = Request::default();
    let mut command: Option<Command> = None;
    let mut index = 0usize;
    while index < args.len() {
        let arg = args[index].clone();
        index += 1;
        let (flag, inline) = match arg.split_once('=') {
            Some((flag, value)) => (flag.to_string(), Some(value.to_string())),
            None => (arg.clone(), None),
        };
        let mut take = |flag: &str| -> Result<String, String> {
            if let Some(value) = inline.clone() {
                return Ok(value);
            }
            let value = args
                .get(index)
                .cloned()
                .ok_or_else(|| format!("{flag} needs a value"))?;
            index += 1;
            Ok(value)
        };
        match flag.as_str() {
            "--data-dir" => request.data_dir = Some(PathBuf::from(take(&flag)?)),
            "--run" => request.run = Some(parse_id(&flag, &take(&flag)?)?),
            "--dispatch" => request.dispatch = Some(parse_id(&flag, &take(&flag)?)?),
            "--state" => request.state = parse_state(&take(&flag)?)?,
            "--kind" => request.kind = Some(parse_kind(&take(&flag)?)?),
            "--approval" => request.approval = Some(parse_id(&flag, &take(&flag)?)?),
            "--verdict" => {
                let raw = take(&flag)?;
                request.verdict = Some(match raw.as_str() {
                    "allow" => true,
                    "deny" => false,
                    other => {
                        return Err(format!("--verdict must be allow|deny, got {other:?}"));
                    }
                });
            }
            "--grant-version" => {
                let raw = take(&flag)?;
                request.grant_version = Some(
                    raw.parse::<u64>()
                        .map_err(|_| format!("{flag} needs a non-negative integer, got {raw:?}"))?,
                );
            }
            "--reason" => request.reason = take(&flag)?,
            "--limit" => {
                let raw = take(&flag)?;
                request.limit = raw
                    .parse::<usize>()
                    .map_err(|_| format!("{flag} needs a non-negative integer, got {raw:?}"))?;
            }
            "--key" => request.key = Some(take(&flag)?),
            "--op" => request.op = Some(take(&flag)?),
            "--session-kind" => request.session_kind = Some(take(&flag)?),
            "--allowed" => {
                let raw = take(&flag)?;
                request.allowed = Some(parse_bool(&flag, &raw)?);
            }
            "--target" => request.target = Some(take(&flag)?),
            "--all" => {
                if inline.is_some() {
                    return Err("--all takes no value".into());
                }
                request.all = true;
            }
            "--since" => {
                let raw = take(&flag)?;
                request.since = raw
                    .parse::<u64>()
                    .map_err(|_| format!("{flag} needs a non-negative integer, got {raw:?}"))?;
            }
            other if other.starts_with('-') => {
                return Err(format!("unknown operator flag {other:?}\n\n{USAGE}"));
            }
            word => {
                if command.is_some() {
                    return Err(format!("unexpected argument {word:?}\n\n{USAGE}"));
                }
                command = Some(
                    command_of(word)
                        .ok_or_else(|| format!("unknown command {word:?}\n\n{USAGE}"))?,
                );
            }
        }
    }
    let command = command.ok_or_else(|| format!("no operator command given\n\n{USAGE}"))?;
    request.command = command;
    match command {
        Command::Approve => {
            if request.approval.is_none() {
                return Err(format!("approve needs --approval\n\n{USAGE}"));
            }
            if request.verdict.is_none() {
                return Err(format!("approve needs --verdict allow|deny\n\n{USAGE}"));
            }
        }
        Command::Wake => {
            if request.run.is_none() {
                return Err(format!("wake needs --run\n\n{USAGE}"));
            }
        }
        Command::Cancel => {
            let targets = request.run.is_some() as u8
                + request.dispatch.is_some() as u8
                + request.all as u8;
            if targets == 0 {
                return Err(format!("cancel needs --run, --dispatch, or --all\n\n{USAGE}"));
            }
            if targets > 1 {
                return Err(format!(
                    "cancel takes exactly one of --run, --dispatch, --all\n\n{USAGE}"
                ));
            }
        }
        Command::Mailbox | Command::Audit => {}
    }
    Ok(request)
}

/// One console line into a request. Quoting is not supported: the console is
/// for short operator commands, and anything richer belongs in a script that
/// invokes the standalone entry.
pub fn parse_line(line: &str) -> Result<Request, String> {
    let args: Vec<String> = line.split_whitespace().map(|word| word.to_string()).collect();
    if args.is_empty() {
        return Err("empty command".into());
    }
    parse(&args)
}

fn write_line(out: &mut dyn Write, value: &Value) {
    let _ = writeln!(out, "{value}");
    let _ = out.flush();
}

fn note(out: &mut dyn Write, detail: impl Into<String>) {
    write_line(out, &json!({ "cli": "note", "detail": detail.into() }));
}

fn message_line(out: &mut dyn Write, record: &MessageRecord) {
    write_line(
        out,
        &json!({ "cli": "message", "record": serde_json::to_value(record).unwrap_or(Value::Null) }),
    );
}

fn state_matches(filter: StateFilter, state: MessageState) -> bool {
    match filter {
        StateFilter::Any => true,
        StateFilter::Open => state.is_open(),
        StateFilter::Exact(exact) => state == exact,
    }
}

fn mailbox(kernel: &Kernel, request: &Request, out: &mut dyn Write) -> i32 {
    let mut records = kernel.all_messages();
    if let Some(run) = &request.run {
        records.retain(|record| &record.run == run);
    }
    if let Some(dispatch) = &request.dispatch {
        records.retain(|record| record.dispatch.as_ref() == Some(dispatch));
    }
    if let Some(kind) = request.kind {
        records.retain(|record| record.kind == kind);
    }
    records.retain(|record| state_matches(request.state, record.state));
    for record in &records {
        message_line(out, record);
    }
    write_line(
        out,
        &json!({
            "cli": "summary",
            "command": "mailbox",
            "ok": true,
            "count": records.len(),
        }),
    );
    0
}

fn audit_approve_refusal(
    kernel: &Kernel,
    session: &SessionHandle,
    approval: Option<&ApprovalId>,
    reason: &str,
    out: &mut dyn Write,
) {
    let target = approval.map(|id| id.to_string()).unwrap_or_default();
    match kernel.audit_entry(session, "approve", &target, false, Some(reason.to_string())) {
        Ok(()) => note(out, reason),
        Err(error) => note(
            out,
            format!("{reason}; the audit line could not be recorded ({error})"),
        ),
    }
}

fn approve(
    kernel: &Kernel,
    session: &SessionHandle,
    request: &Request,
    out: &mut dyn Write,
) -> i32 {
    let (Some(approval), Some(allow)) = (&request.approval, request.verdict) else {
        audit_approve_refusal(
            kernel,
            session,
            request.approval.as_ref(),
            "approve needs --approval and --verdict",
            out,
        );
        return 1;
    };
    // The version is the record's current one unless the caller pins it: a
    // pinned stale version is how an operator proves a revoked grant cannot be
    // resurrected by a late answer.
    let version = match request.grant_version {
        Some(version) => version,
        None => match kernel.approval(approval) {
            Some(record) => record.grant_version,
            None => {
                let reason = format!("approval {approval} not found");
                audit_approve_refusal(kernel, session, Some(approval), &reason, out);
                write_line(
                    out,
                    &json!({ "cli": "summary", "command": "approve", "ok": false }),
                );
                return 1;
            }
        },
    };
    let result = kernel.respond_approval(session, approval, version, allow);
    let ok = result.is_ok();
    match &result {
        Ok(()) => note(
            out,
            format!(
                "answered approval {approval} with {}",
                if allow { "allow" } else { "deny" }
            ),
        ),
        Err(error) => note(out, format!("could not answer approval {approval}: {error}")),
    }
    write_line(
        out,
        &json!({
            "cli": "summary",
            "command": "approve",
            "ok": ok,
            "approval": approval,
            "verdict": if allow { "allow" } else { "deny" },
        }),
    );
    if ok { 0 } else { 1 }
}

fn wake(kernel: &Kernel, session: &SessionHandle, request: &Request, out: &mut dyn Write) -> i32 {
    let Some(run) = &request.run else {
        note(out, "wake needs --run");
        return 1;
    };
    let recipient = Recipient::Coordinator { run: run.clone() };
    let mut ok = true;
    // Redelivery first: the wake marker says "there is unprocessed mail", so
    // the mail has to be handable before the marker means anything.
    match kernel.deliver_messages(session, recipient, request.limit) {
        Ok(records) => {
            for record in &records {
                message_line(out, record);
            }
            note(out, format!("redelivered {} message(s) to {run}", records.len()));
        }
        Err(error) => {
            ok = false;
            note(out, format!("could not redeliver mail for {run}: {error}"));
        }
    }
    let key = IdempotencyKey::new(match &request.key {
        Some(key) => key.clone(),
        None => format!("cli-wake:{run}:{}", request.reason),
    });
    let mut wake_message = Value::Null;
    match kernel.wake_coordinator(session, run, &request.reason, key) {
        Ok(Some(id)) => {
            wake_message = json!(id);
            note(out, format!("wrote wake marker {id} for {run}"));
        }
        Ok(None) => note(out, format!("nothing to wake for {run}")),
        Err(error) => {
            ok = false;
            note(out, format!("could not wake {run}: {error}"));
        }
    }
    write_line(
        out,
        &json!({
            "cli": "summary",
            "command": "wake",
            "ok": ok,
            "run": run,
            "wake": wake_message,
        }),
    );
    if ok { 0 } else { 1 }
}

fn cancel(
    kernel: &Kernel,
    session: &SessionHandle,
    request: &Request,
    out: &mut dyn Write,
) -> i32 {
    if let Some(dispatch) = &request.dispatch {
        let result = kernel.cancel_dispatch(session, dispatch);
        let ok = result.is_ok();
        match &result {
            Ok(()) => note(out, format!("cancel requested for dispatch {dispatch}")),
            Err(error) => note(out, format!("could not cancel dispatch {dispatch}: {error}")),
        }
        write_line(
            out,
            &json!({
                "cli": "summary",
                "command": "cancel",
                "ok": ok,
                "kind": "dispatch",
                "count": usize::from(ok),
                "dispatch": dispatch,
            }),
        );
        return if ok { 0 } else { 1 };
    }
    if let Some(run) = &request.run {
        let result = kernel.cancel_run(session, run);
        let ok = result.is_ok();
        match &result {
            Ok(()) => note(out, format!("cancel requested for run {run}")),
            Err(error) => note(out, format!("could not cancel run {run}: {error}")),
        }
        write_line(
            out,
            &json!({
                "cli": "summary",
                "command": "cancel",
                "ok": ok,
                "kind": "run",
                "count": usize::from(ok),
                "run": run,
            }),
        );
        return if ok { 0 } else { 1 };
    }

    // --all: every run ever created is in the durable log; only live ones are
    // targeted, so a terminal run is skipped instead of refusing the sweep.
    let mut runs = Vec::new();
    for persisted in kernel.events_since(EventCursor(0)) {
        if let KernelEvent::RunCreated { run } = persisted.event {
            if !runs.contains(&run) {
                runs.push(run);
            }
        }
    }
    let mut ok = true;
    let mut cancelled = Vec::new();
    for run in runs {
        let live = kernel.run(&run).is_some_and(|record| !record.status.is_terminal());
        if !live {
            continue;
        }
        match kernel.cancel_run(session, &run) {
            Ok(()) => cancelled.push(json!(run)),
            Err(error) => {
                ok = false;
                note(out, format!("could not cancel run {run}: {error}"));
            }
        }
    }
    let count = cancelled.len();
    note(out, format!("cancelled {count} live run(s)"));
    write_line(
        out,
        &json!({
            "cli": "summary",
            "command": "cancel",
            "ok": ok,
            "kind": "all",
            "count": count,
            "cancelled": cancelled,
        }),
    );
    if ok { 0 } else { 1 }
}

fn audit(kernel: &Kernel, request: &Request, out: &mut dyn Write) -> i32 {
    let mut count = 0usize;
    for persisted in kernel.events_since(EventCursor(request.since)) {
        let KernelEvent::EntryAudited {
            op,
            target,
            session,
            kind,
            allowed,
            reason,
        } = &persisted.event
        else {
            continue;
        };
        if let Some(wanted) = &request.op {
            if op != wanted {
                continue;
            }
        }
        if let Some(wanted) = &request.session_kind {
            if kind != wanted {
                continue;
            }
        }
        if let Some(wanted) = request.allowed {
            if *allowed != wanted {
                continue;
            }
        }
        if let Some(wanted) = &request.target {
            if !target.contains(wanted.as_str()) {
                continue;
            }
        }
        count += 1;
        write_line(
            out,
            &json!({
                "cli": "audit",
                "seq": persisted.seq,
                "ts_ms": persisted.ts_ms,
                "op": op,
                "target": target,
                "session": session,
                "kind": kind,
                "allowed": allowed,
                "reason": reason,
            }),
        );
    }
    write_line(
        out,
        &json!({ "cli": "summary", "command": "audit", "ok": true, "count": count }),
    );
    0
}

/// Run one parsed command against an open kernel and an observer session.
/// Returns the process exit code (0 accepted, 1 refused by the kernel).
pub fn execute(
    kernel: &Kernel,
    session: &SessionHandle,
    request: &Request,
    out: &mut dyn Write,
) -> i32 {
    match request.command {
        Command::Mailbox => mailbox(kernel, request, out),
        Command::Approve => approve(kernel, session, request, out),
        Command::Wake => wake(kernel, session, request, out),
        Command::Audit => audit(kernel, request, out),
        Command::Cancel => cancel(kernel, session, request, out),
    }
}

/// Standalone operator invocation: open the directory as the state owner, act
/// as an observer, release it. Never [`Kernel::shutdown`] — an observer must
/// not cancel runs it does not own.
pub fn run_operator(args: &[String], out: &mut dyn Write) -> Result<i32, String> {
    let request = parse(args)?;
    let data_dir = request
        .data_dir
        .clone()
        .ok_or_else(|| format!("--data-dir is required\n\n{USAGE}"))?;
    let kernel = Kernel::open(&data_dir, Vec::new(), KernelConfig::default())
        .map_err(|error| format!("could not open {}: {error}", data_dir.display()))?;
    let session = kernel.observer_session();
    let code = execute(&kernel, &session, &request, out);
    session.close();
    drop(kernel);
    Ok(code)
}
