//! The in-flight agent turn.
//!
//! An [`AnswerSource`] runs off the GTK main thread and reports progress through
//! an [`AgentSink`]. This module owns the receiving side: it drains events on
//! the main loop, applies them to [`crate::model::App`], and asks for a repaint.
//! Plugin code never sees a widget.
//!
//! The demo agent emits its whole turn synchronously inside `start`, so the
//! first drain usually completes before this function returns. The fake agent
//! (`EB_FAKE_AGENT=1`) sleeps between chunks, which is what exercises the timer
//! and cancellation paths.

use std::cell::{Cell, RefCell};
use std::rc::Rc;
use std::sync::mpsc::{self, Receiver, SyncSender};
use std::sync::Arc;
use std::time::Duration;

use gtk::prelude::*;

use eb_api::{
    AgentEvent, AgentSink, AnswerHandle, AnswerSource, PermissionDecision, PermissionPrompter,
    PermissionRequest, PermissionScope,
};

use crate::kernel_bridge::{HostRequest, KernelBridge, LegacyPlanRef, ReviewChoice, TurnRequest};
use crate::model::{Artifact, Store};
use crate::shell::Refresher;

/// The queued dispatched task that should run next.
struct DispatchCandidate {
    index: usize,
    route: Option<String>,
    prompt: String,
}

/// Pick the oldest queued dispatch rather than trusting the tasks array order.
///
/// The kernel orders its own schedule queue with `queue::order_candidates`:
/// fairness_window → class → priority → enqueue_seq. Host turns all submit
/// through one `dispatch_batch` lane instead of `schedule_run`, so class,
/// priority and the fairness window are uniform here and the rule collapses to
/// the oldest enqueue key first. For approved plan items that key is the
/// approval timestamp (`schedule::item_approved_at`); scheduled prompt jobs
/// without a plan link fall back to the task's `updated_at`. Equal keys stay
/// FIFO by task index, which is the host's enqueue order.
fn next_dispatch_candidate(
    tasks: &[crate::model::Task],
    approved_at: impl Fn(&str) -> Option<u64>,
) -> Option<DispatchCandidate> {
    tasks
        .iter()
        .enumerate()
        .filter_map(|(index, task)| {
            if !(task.dispatch_queued && task.origin.as_deref() == Some("dispatched")) {
                return None;
            }
            let prompt = task.turns.iter().rev().find_map(|turn| match turn {
                crate::model::Turn::User { text, .. } => Some(text.clone()),
                crate::model::Turn::Agent { .. } => None,
            })?;
            let approved = task
                .plan_item_id
                .as_deref()
                .and_then(&approved_at)
                .or(task.updated_at)
                .unwrap_or(0);
            Some((
                approved,
                index,
                DispatchCandidate {
                    index,
                    route: task.agent_route.clone(),
                    prompt,
                },
            ))
        })
        .min_by_key(|(approved, index, _)| (*approved, *index))
        .map(|(_, _, candidate)| candidate)
}

/// One in-flight turn, identified by the token the kernel bridge handed out.
struct Active {
    task: usize,
    token: u64,
}

/// How much of the active-turn set a cancel entry targets.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum CancelTarget {
    Current,
    Task(usize),
    All,
}

/// The tokens a cancel entry asks the kernel bridge to stop. The bridge maps
/// each token to `cancel_dispatch` once the turn has a dispatch, or
/// `cancel_run` while its run exists without a dispatch yet.
fn cancel_tokens(
    active: &[Active],
    route: &crate::model::Route,
    target: CancelTarget,
) -> Vec<u64> {
    match target {
        CancelTarget::Current => match *route {
            crate::model::Route::Task(task) => active
                .iter()
                .filter(|slot| slot.task == task)
                .map(|slot| slot.token)
                .collect(),
            _ => Vec::new(),
        },
        CancelTarget::Task(task) => active
            .iter()
            .filter(|slot| slot.task == task)
            .map(|slot| slot.token)
            .collect(),
        CancelTarget::All => active.iter().map(|slot| slot.token).collect(),
    }
}

/// How long the main thread waits for `AnswerSource::start` to hand back a
/// handle. Generous compared with a well-behaved source (which returns after a
/// spawn), small enough that a contract-breaking source surfaces as an error
/// bubble instead of a frozen window.
const START_ACK_TIMEOUT: Duration = Duration::from_secs(10);

/// A single thread that owns the agent runtime. `AnswerSource::start` runs here,
/// not on the GTK main thread; the current-thread tokio runtime also stays
/// alive so an agent that spawns tasks can make progress between starts.
pub struct AgentRuntime {
    tx: Option<tokio::sync::mpsc::UnboundedSender<Job>>,
    thread: Option<std::thread::JoinHandle<()>>,
}

type Job = Box<dyn FnOnce() + Send + 'static>;

impl AgentRuntime {
    pub fn new() -> Self {
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<Job>();
        let thread = std::thread::Builder::new()
            .name("evobuddy-agent".to_string())
            .spawn(move || {
                let runtime = tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                    .expect("agent runtime");
                runtime.block_on(async move {
                    while let Some(job) = rx.recv().await {
                        job();
                    }
                });
            })
            .expect("agent runtime thread");
        AgentRuntime {
            tx: Some(tx),
            thread: Some(thread),
        }
    }

    /// Run `source.start` on the runtime thread and wait for its handle. The
    /// contract says `start` returns promptly; the wait keeps the handle/stream
    /// handoff synchronous, which the rest of the host relies on.
    ///
    /// The wait is bounded: a source that ignores the contract and blocks
    /// inside `start` would otherwise freeze the GTK main thread here forever,
    /// which is how the intermittent hangs used to present.
    pub fn start(
        &self,
        source: Arc<dyn AnswerSource>,
        prompt: String,
        sink: AgentSink,
        permissions: Arc<dyn PermissionPrompter>,
        workspace: Option<std::path::PathBuf>,
        route: Option<String>,
        context: eb_api::TurnContext,
    ) -> Result<Box<dyn AnswerHandle>, String> {
        let (reply_tx, reply_rx) = std::sync::mpsc::sync_channel(1);
        let tx = self
            .tx
            .as_ref()
            .ok_or_else(|| "the agent runtime is gone".to_string())?;
        tx.send(Box::new(move || {
            let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                source.start_in_context(
                    &prompt,
                    sink,
                    permissions,
                    workspace,
                    route.as_deref(),
                    context,
                )
            }))
            .map_err(|_| "the agent panicked while starting".to_string());
            let _ = reply_tx.send(result);
        }))
        .map_err(|_| "the agent runtime is gone".to_string())?;
        await_start(reply_rx, START_ACK_TIMEOUT)
    }
}

/// Wait for `source.start` to hand back its handle, with a bound. The wait
/// happens on the GTK main thread, so a source that blocks inside `start`
/// would otherwise freeze the window indefinitely — which is how the
/// intermittent hangs used to present.
fn await_start(
    reply: Receiver<Result<Box<dyn AnswerHandle>, String>>,
    budget: Duration,
) -> Result<Box<dyn AnswerHandle>, String> {
    reply.recv_timeout(budget).map_err(|error| match error {
        mpsc::RecvTimeoutError::Disconnected => {
            "the agent runtime dropped the start request".to_string()
        }
        mpsc::RecvTimeoutError::Timeout => {
            "the agent did not acknowledge the start; it may still be running in the background"
                .to_string()
        }
    })?
}

impl Drop for AgentRuntime {
    fn drop(&mut self) {
        // Close the queue first, then wait for the loop to observe it and exit.
        self.tx.take();
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

impl Default for AgentRuntime {
    fn default() -> Self {
        Self::new()
    }
}

/// Why a stateful source may no longer have its previous session.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct ContextRebuild {
    /// The turn's workspace (and therefore the ACP `session.cwd`) changed.
    workspace_changed: bool,
    /// The external session process is gone (restored task or protocol
    /// failure); a load-capable agent may reload it, others start fresh.
    session_rebuilt: bool,
}

/// Whether this turn's prompt should carry the prior visible conversation.
///
/// The custom route is a stateless HTTP chat call, so it needs the composed
/// context on every turn after the first; stateful sources (ACP keeps a
/// server-side session, dsh bridges one) need it when the conversation
/// migrates across agents or when their session is rebuilt.
fn needs_migrated_context(
    route: &str,
    has_prior_answer: bool,
    last_route: Option<&str>,
    had_turns: bool,
    rebuild: ContextRebuild,
) -> bool {
    if route == "custom" {
        return has_prior_answer;
    }
    let route_changed =
        (last_route.is_some() || had_turns) && last_route.as_deref() != Some(route);
    route_changed
        || (has_prior_answer && (rebuild.workspace_changed || rebuild.session_rebuilt))
}

/// Plain-text form of one prior turn, in the same summarized shape used for
/// cross-agent migration. Returns `Ok(None)` for turns with nothing visible
/// and `Err(())` when the turn cannot fit in `remaining_bytes` (checked by
/// length before allocating, so one huge block cannot amplify memory).
fn transcript_chunk(
    turn: &crate::model::Turn,
    remaining_bytes: usize,
) -> Result<Option<String>, ()> {
    match turn {
        crate::model::Turn::User { text, .. } => {
            let trimmed = text.trim();
            let needed = "User: ".len().saturating_add(trimmed.len()).saturating_add(1);
            if needed > remaining_bytes {
                return Err(());
            }
            Ok(Some(format!("User: {trimmed}\n")))
        }
        crate::model::Turn::Agent { blocks, .. } => {
            let mut estimated = 0usize;
            for block in blocks {
                estimated = match block {
                    crate::model::Block::Text(text) => {
                        let trimmed = text.trim();
                        let separator = usize::from(estimated > 0);
                        estimated
                            .saturating_add(separator)
                            .saturating_add(trimmed.len())
                    }
                    crate::model::Block::Tool { primary, .. } => estimated
                        .saturating_add("\n[tool: ".len())
                        .saturating_add(primary.len())
                        .saturating_add(1),
                    crate::model::Block::Exec { command, .. } => estimated
                        .saturating_add("\n[exec: ".len())
                        .saturating_add(command.len())
                        .saturating_add(1),
                    crate::model::Block::Diff { path, .. } => estimated
                        .saturating_add("\n[diff: ".len())
                        .saturating_add(path.len())
                        .saturating_add(1),
                    crate::model::Block::Group { blocks, .. } => blocks
                        .iter()
                        .filter_map(|nested| match nested {
                            crate::model::Block::Tool { primary, .. } => Some(primary),
                            _ => None,
                        })
                        .fold(estimated, |total, primary| {
                            total
                                .saturating_add("\n[tool: ".len())
                                .saturating_add(primary.len())
                                .saturating_add(1)
                        }),
                    crate::model::Block::Plan { entries } => estimated
                        .saturating_add("\n[plan: ".len())
                        .saturating_add(entries.len().to_string().len())
                        .saturating_add(" steps]".len()),
                    crate::model::Block::Table { .. } => estimated.saturating_add("\n[table]".len()),
                    // Reasoning is deliberately not replayed into the next
                    // agent's context; only the answer's substance migrates.
                    crate::model::Block::Thought { .. } => estimated,
                };
            }
            if estimated == 0 {
                return Ok(None);
            }
            let needed = estimated
                .saturating_add("Assistant: ".len())
                .saturating_add(1);
            if needed > remaining_bytes {
                return Err(());
            }
            let mut body = String::with_capacity(estimated);
            for block in blocks {
                match block {
                    crate::model::Block::Text(text) => {
                        if !body.is_empty() {
                            body.push('\n');
                        }
                        body.push_str(text.trim());
                    }
                    crate::model::Block::Tool { primary, .. } => {
                        body.push_str(&format!("\n[tool: {primary}]"));
                    }
                    crate::model::Block::Exec { command, .. } => {
                        body.push_str(&format!("\n[exec: {command}]"));
                    }
                    crate::model::Block::Diff { path, .. } => {
                        body.push_str(&format!("\n[diff: {path}]"));
                    }
                    crate::model::Block::Group { blocks, .. } => {
                        for nested in blocks {
                            if let crate::model::Block::Tool { primary, .. } = nested {
                                body.push_str(&format!("\n[tool: {primary}]"));
                            }
                        }
                    }
                    crate::model::Block::Plan { entries } => {
                        body.push_str(&format!("\n[plan: {} steps]", entries.len()));
                    }
                    crate::model::Block::Table { .. } => body.push_str("\n[table]"),
                    crate::model::Block::Thought { .. } => {}
                }
            }
            if body.trim().is_empty() {
                Ok(None)
            } else {
                Ok(Some(format!("Assistant: {}\n", body.trim())))
            }
        }
    }
}

/// Build the bounded plain-text history of all turns except the current
/// user/agent pair. Enforces the same #42/#99 replay bounds used by the
/// workspace session loader: 10 000 events, 4 MiB of payload, and one
/// explicit truncation marker so no history is lost silently.
fn bounded_transcript(task: &crate::model::Task) -> String {
    let mut context = String::new();
    let mut events = 0usize;
    let mut bytes = 0usize;
    let mut truncated = false;
    let end = task.turns.len().saturating_sub(2);
    for turn in task.turns.iter().take(end) {
        if events >= crate::workspace_ui::MAX_REPLAY_EVENTS {
            truncated = true;
            break;
        }
        let remaining = crate::workspace_ui::MAX_REPLAY_BYTES.saturating_sub(bytes);
        match transcript_chunk(turn, remaining) {
            Ok(Some(chunk)) => {
                bytes += chunk.len();
                events += 1;
                context.push_str(&chunk);
            }
            Ok(None) => {}
            Err(()) => {
                truncated = true;
                break;
            }
        }
    }
    if truncated {
        if !context.is_empty() && !context.ends_with('\n') {
            context.push('\n');
        }
        context.push_str(crate::workspace_ui::REPLAY_TRUNCATED_MARKER);
        context.push('\n');
    }
    context
}

/// Cap the composed transcript to the model's context window. When the
/// bounded transcript was already truncated, the #99 marker sits at the tail
/// and survives this oldest-first cut.
fn capped_transcript(mut context: String) -> String {
    // The cap is context-window aware when the custom model's window has
    // been configured or detected; otherwise it stays at the historical
    // 24 000 characters. See custom_model::transcript_char_cap.
    let max = crate::custom_model::transcript_char_cap();
    if context.len() > max {
        let start = context.len() - max;
        let start = context
            .char_indices()
            .map(|(index, _)| index)
            .find(|index| *index >= start)
            .unwrap_or(context.len());
        context = format!("[… earlier context omitted …]\n{}", &context[start..]);
    }
    context
}

fn prior_context(task: &crate::model::Task) -> String {
    capped_transcript(bounded_transcript(task))
}

fn migrated_prompt(task: &crate::model::Task, prompt: &str) -> String {
    migrated_prompt_with(task, prompt, None)
}

fn migrated_prompt_with(task: &crate::model::Task, prompt: &str, note: Option<&str>) -> String {
    let context = prior_context(task);
    match note {
        Some(note) => format!(
            "The conversation is being continued in a different agent. The following is the prior visible conversation, provided so you can continue without losing context. Do not repeat it verbatim.\n\n{context}\n---\nNew request:\n{prompt}{note}"
        ),
        None => format!(
            "The conversation is being continued in a different agent. The following is the prior visible conversation, provided so you can continue without losing context. Do not repeat it verbatim.\n\n{context}\n---\nNew request:\n{prompt}"
        ),
    }
}

pub struct Runner {
    store: Store,
    refresher: Refresher,
    /// The kernel adapter. Every turn is a kernel run/task/dispatch; the
    /// bridge owns the worker side and the event pump.
    bridge: KernelBridge,
    /// Every in-flight turn, one per task that is currently streaming. The
    /// list is ordered oldest-submit first; a new submit never displaces an
    /// earlier task's turn.
    active: RefCell<Vec<Active>>,
    /// One timer drains every active stream; starting another timer per
    /// submit would double-drain the same streams.
    polling: Cell<bool>,
    /// Set while a one-click transfer owns the source: new turns, scheduled
    /// dispatches and guards are refused until the transfer finishes.
    transfer_active: Cell<bool>,
    window: gtk::ApplicationWindow,
    permission_anchor: RefCell<Option<gtk::Widget>>,
    /// Window-level anchor used when the composer's anchor is unmapped, as it
    /// is while the maximised panel hides the conversation stack.
    permission_fallback_anchor: RefCell<Option<gtk::Widget>>,
    immediate_refresh: RefCell<Option<Rc<dyn Fn()>>>,
}

/// A permission request the kernel is holding, waiting for the window.
struct PermissionJob {
    request: PermissionRequest,
    scope: PermissionScope,
    reply: SyncSender<PermissionDecision>,
}

/// Paths of files a reported block wrote, in report order. `Diff` blocks carry
/// the path directly; tool rows often carry it in the title ("Write /abs/path").
fn collect_written_paths(block: &crate::model::Block) -> Vec<String> {
    use crate::model::Block;
    match block {
        Block::Diff { path, .. } => vec![path.clone()],
        Block::Tool { primary, .. } => {
            let trimmed = primary.trim();
            for prefix in ["Write ", "Edit ", "Create ", "Wrote ", "Created "] {
                if let Some(path) = trimmed.strip_prefix(prefix) {
                    let path = path.trim().trim_matches('"');
                    if path.is_empty() {
                        return Vec::new();
                    }
                    // Candidates in report order; `resolve_file_artifact`
                    // walks them newest-first and keeps only paths that exist
                    // on disk, so a wrong guess is harmless. The whole
                    // remainder catches paths with spaces ("Write /App
                    // Support/x.py"); the first token catches trailing notes
                    // ("Write /x.py created").
                    let mut candidates = Vec::new();
                    if let Some(token) = path.split_whitespace().next() {
                        if token != path {
                            candidates.push(token.to_string());
                        }
                    }
                    candidates.push(path.to_string());
                    return candidates;
                }
            }
            Vec::new()
        }
        Block::Group { blocks, .. } => blocks.iter().flat_map(collect_written_paths).collect(),
        _ => Vec::new(),
    }
}

/// Read the newest written file that exists under any of `bases` (absolute
/// paths win as-is). The newest candidate wins: within a batch the last
/// written file is the one the user just produced.
fn resolve_file_artifact(paths: &[String], bases: &[std::path::PathBuf]) -> Option<Artifact> {
    const MAX: usize = 512 * 1024;
    for path in paths.iter().rev() {
        for base in bases {
            let resolved = if std::path::Path::new(path).is_absolute() {
                std::path::PathBuf::from(path)
            } else {
                base.join(path)
            };
            // This runs on the GTK main thread while a turn drains, so the read
            // is bounded up front: slurping a multi-gigabyte log first and
            // slicing afterwards would freeze the window (and clipping a String
            // mid-character panics).
            let Ok(file) = std::fs::File::open(&resolved) else {
                continue;
            };
            let mut buffer = Vec::new();
            let mut preview = std::io::Read::take(file, MAX as u64);
            if std::io::Read::read_to_end(&mut preview, &mut buffer).is_err() {
                continue;
            }
            let content = match String::from_utf8(buffer) {
                Ok(text) => text,
                Err(error) => {
                    let valid = error.utf8_error().valid_up_to();
                    let bytes = error.into_bytes();
                    // A clipped final character is still a text file; a break
                    // deeper in means it is binary, so keep looking.
                    if bytes.len() - valid > 3 {
                        continue;
                    }
                    std::str::from_utf8(&bytes[..valid])
                        .unwrap_or_default()
                        .to_string()
                }
            };
            let name = resolved
                .file_name()
                .map(|name| name.to_string_lossy().into_owned())
                .unwrap_or_else(|| path.clone());
            return Some(Artifact {
                name,
                code: content,
            });
        }
    }
    None
}

impl Runner {
    pub fn new(
        store: Store,
        refresher: Refresher,
        bridge: KernelBridge,
        window: gtk::ApplicationWindow,
    ) -> Rc<Self> {
        let runner = Rc::new(Runner {
            store,
            refresher,
            bridge,
            active: RefCell::new(Vec::new()),
            polling: Cell::new(false),
            transfer_active: Cell::new(false),
            window,
            permission_anchor: RefCell::new(None),
            permission_fallback_anchor: RefCell::new(None),
            immediate_refresh: RefCell::new(None),
        });

        // Kernel-mediated asks (permission, legacy re-confirmation, review)
        // can arrive while no agent event is being drained; poll independently
        // of the 16ms stream timer.
        let poll = runner.clone();
        gtk::glib::timeout_add_local(Duration::from_millis(50), move || {
            poll.poll_host_requests();
            gtk::glib::ControlFlow::Continue
        });
        runner
    }

    /// Anchor permission prompts to an in-window widget. Without this the
    /// fallback modal dialog is used; the popover avoids a separate OS window
    /// that can map behind the main window on some window managers.
    pub fn set_permission_anchor(&self, widget: gtk::Widget) {
        *self.permission_anchor.borrow_mut() = Some(widget);
    }

    /// Anchor permission prompts to a window-level widget that stays mapped
    /// even when the conversation stack (and the composer anchor with it) is
    /// hidden by the maximised panel.
    pub fn set_permission_fallback_anchor(&self, widget: gtk::Widget) {
        *self.permission_fallback_anchor.borrow_mut() = Some(widget);
    }

    fn permission_anchor_for_ask(&self) -> Option<gtk::Widget> {
        let primary = self.permission_anchor.borrow().clone();
        if primary.as_ref().is_some_and(|anchor| anchor.is_mapped()) {
            return primary;
        }
        let fallback = self.permission_fallback_anchor.borrow().clone();
        if fallback.as_ref().is_some_and(|anchor| anchor.is_mapped()) {
            return fallback;
        }
        primary.or(fallback)
    }

    /// Install the direct repaint the agent uses after applying events.
    pub fn set_immediate_refresh(&self, refresh: Rc<dyn Fn()>) {
        *self.immediate_refresh.borrow_mut() = Some(refresh);
    }

    fn refresh_now(&self) {
        if std::env::var_os("EB_DEBUG").is_some() {
            eprintln!("runner: refresh_now {:?}", std::thread::current().id());
        }
        if let Some(refresh) = self.immediate_refresh.borrow().as_ref() {
            refresh();
        } else {
            self.refresher.request_now();
        }
    }

    /// Start an answer for `text`. Turns already streaming in *other* tasks
    /// keep running; they drain into their own task in the background. Only a
    /// send into the very task that is mid-stream replaces that turn: it is
    /// marked cancelled before the new turn begins.
    pub fn submit(self: &Rc<Self>, text: String) {
        self.submit_inner(text, false);
    }

    /// Start a fresh sidebar task even when a conversation is open. Used by
    /// harnesses that explicitly need the "second task" screenshot.
    pub fn submit_as_new(self: &Rc<Self>, text: String) {
        self.submit_inner(text, true);
    }

    fn submit_inner(self: &Rc<Self>, text: String, force_new_task: bool) {
        if self.transfer_active.get() {
            return;
        }
        if std::env::var_os("EB_DEBUG").is_some() {
            eprintln!("runner: submit start {:?}", std::thread::current().id());
        }
        // Supersede only the turn belonging to the task this send continues.
        // A fresh task (welcome page, "New Task") leaves every background turn
        // running.
        {
            let app = self.store.borrow();
            match app.route {
                crate::model::Route::Task(index)
                    if !force_new_task && app.tasks.get(index).is_some() =>
                {
                    drop(app);
                    self.supersede_task(index);
                }
                _ => {}
            }
        }

        let task = {
            let mut app = self.store.borrow_mut();
            let current = match app.route {
                crate::model::Route::Task(index) if app.tasks.get(index).is_some() => Some(index),
                _ => None,
            };
            match (force_new_task, current) {
                (false, Some(index)) => app.begin_turn(index, &text),
                _ => {
                    let created = app.begin_task(&text);
                    if created.is_some() {
                        crate::preview_web_server::clear_stack();
                    }
                    created
                }
            }
        };
        let Some(task) = task else {
            self.refresher.request();
            return;
        };
        self.launch_turn(task, text);
    }

    /// Start the agent for a task that already holds the user's prompt.
    ///
    /// A dispatched plan item does not move the open route. Its tool calls are
    /// pre-approved because the user already approved the plan item.
    fn launch_turn(self: &Rc<Self>, task: usize, text: String) {
        if self.transfer_active.get() {
            return;
        }
        let dispatched = self
            .store
            .borrow()
            .tasks
            .get(task)
            .and_then(|task| task.origin.clone())
            == Some("dispatched".into());
        if dispatched {
            let item_id = {
                let mut app = self.store.borrow_mut();
                let Some(task_ref) = app.tasks.get_mut(task) else {
                    return;
                };
                task_ref.dispatch_queued = false;
                if let Some(turn) = task_ref
                    .turns
                    .iter_mut()
                    .rev()
                    .find(|turn| matches!(turn, crate::model::Turn::Agent { .. }))
                {
                    if let crate::model::Turn::Agent {
                        status, streaming, ..
                    } = turn
                    {
                        *streaming = true;
                        if status.as_deref() == Some("Queued") {
                            *status = None;
                        }
                    }
                }
                task_ref.plan_item_id.clone()
            };
            if let Some(item_id) = item_id {
                crate::schedule::mark_started(&item_id);
            }
            crate::state::save(&self.store);
        }
        // Carry the composer's model choice into a brand-new task. Without
        // this, the first turn falls back to the global default while the
        // picker still shows the model the user picked.
        {
            let model_choice = self.store.borrow().model;
            let mut app = self.store.borrow_mut();
            if let Some(task_ref) = app.tasks.get_mut(task) {
                if task_ref.agent_route.is_none() {
                    task_ref.agent_route =
                        crate::router::route_for_menu(model_choice).map(str::to_string);
                }
            }
        }
        // A workspace selected on the welcome page is the destination for the
        // new task. Otherwise the first prompt creates a Temporary one below.
        {
            let mut app = self.store.borrow_mut();
            // A dispatched item keeps the workspace recorded on the plan. The
            // composer's current pick belongs to the conversation on screen.
            if !dispatched
                && app
                    .tasks
                    .get(task)
                    .is_some_and(|task| task.workspace_id.is_none())
            {
                let selected = app.workspace;
                if selected >= 2 && selected <= app.workspaces.len() + 1 {
                    let id = app.workspaces[selected - 2].id.clone();
                    if let Some(task) = app.tasks.get_mut(task) {
                        task.workspace_id = Some(id);
                    }
                } else if selected == 1 {
                    // Explicitly unassigned: do not auto-create a workspace.
                }
            }
        }
        // Resolve the task's Workspace, or create a Temporary one on its first
        // prompt. The workspace owns the execution root; the task stores only
        // the id.
        let (mut workspace_id, title) = {
            let app = self.store.borrow();
            let task_ref = app.tasks.get(task);
            (
                task_ref.and_then(|task| task.workspace_id.clone()),
                task_ref.map(|task| task.title.clone()).unwrap_or_default(),
            )
        };
        let existing_root = workspace_id.as_deref().and_then(|id| {
            self.store
                .borrow()
                .workspaces
                .iter()
                .find(|workspace| workspace.id == id)
                .map(|workspace| workspace.root.clone())
        });
        // A cross-workspace run searches every agent's and custom model's
        // conversations, so it deliberately binds to no workspace. Two paths
        // set the flag: plan-dispatched items read the item's scope, and
        // cross prompt jobs carry `cross_workspace` on the task itself.
        let cross_workspace = dispatched && {
            let app = self.store.borrow();
            app.tasks
                .get(task)
                .map(|task| task.cross_workspace)
                .unwrap_or(false)
        } || dispatched && {
            let item_id = self
                .store
                .borrow()
                .tasks
                .get(task)
                .and_then(|task| task.plan_item_id.clone());
            item_id
                .and_then(|id| crate::schedule::item_workspace_scope(&id))
                .as_deref()
                == Some("cross")
        };
        let workspace = match existing_root {
            Some(root) if !cross_workspace => Some(std::path::PathBuf::from(root)),
            Some(_) => None,
            // Cross runs bind to no workspace: never inherit one and never
            // create one named after the task.
            None if cross_workspace => None,
            // The welcome picker's "unassigned" choice applies to a prompt the
            // user is typing, not to a plan item that simply has no workspace yet.
            None if !dispatched && self.store.borrow().workspace == 1 => None,
            None => {
                let created = crate::workspace::create(&title);
                if let Some(workspace) = &created {
                    let root = workspace.root.clone();
                    let id = workspace.id.clone();
                    let mut app = self.store.borrow_mut();
                    app.workspaces.push(workspace.clone());
                    if let Some(task_ref) = app.tasks.get_mut(task) {
                        task_ref.workspace_id = Some(id.clone());
                    }
                    drop(app);
                    workspace_id = Some(id);
                    crate::state::save(&self.store);
                    Some(std::path::PathBuf::from(root))
                } else {
                    None
                }
            }
        };
        // Show the user's message before the bridge round-trips below: a wedged
        // dsh bridge can cost the main thread a bounded second per call, and a
        // window that appears to ignore the keystroke reads as a hang.
        self.refresh_now();
        // Bind a stable dsh session to this task before the first event, unless
        // an external ACP agent owns the conversation.
        let acp_owned = {
            let app = self.store.borrow();
            let route = app.tasks.get(task).and_then(|task| task.agent_route.clone());
            crate::router::effective_route(route.as_deref()).starts_with("acp")
        };
        if !acp_owned {
            let session_id = format!(
                "task-{task}-{}",
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map(|time| time.as_millis())
                    .unwrap_or(0)
            );
            crate::bridge::ensure();
            if let Err(error) = crate::bridge::create_session(&session_id) {
                eprintln!("phase1: create_session failed: {error}");
            } else {
                let item_id = {
                    let mut app = self.store.borrow_mut();
                    let Some(task_ref) = app.tasks.get_mut(task) else {
                        return;
                    };
                    task_ref.session_id = Some(session_id.clone());
                    task_ref.plan_item_id.clone()
                };
                if let Some(item_id) = item_id {
                    crate::schedule::note_session(&item_id, &session_id);
                }
                crate::state::save(&self.store);
            }
            let prompt = self.store.borrow().tasks.get(task).and_then(|task| {
                task.turns.iter().rev().find_map(|turn| match turn {
                    crate::model::Turn::User { text, .. } => Some(text.clone()),
                    _ => None,
                })
            });
            if let Some(prompt) = prompt {
                let _ = crate::bridge::begin_turn(&prompt);
            }
        }
        // Paint the user's turn before waiting for any agent handshake.
        self.refresh_now();
        let (
            route_override,
            last_route,
            had_turns,
            last_workspace_id,
            restored_session,
            has_prior_answer,
            acp_session_id,
        ) = {
            let app = self.store.borrow();
            let task_ref = app.tasks.get(task);
            (
                task_ref.and_then(|task| task.agent_route.clone()),
                task_ref.and_then(|task| task.last_route.clone()),
                task_ref.map(|task| task.turns.len() > 2).unwrap_or(false),
                task_ref.and_then(|task| task.last_workspace_id.clone()),
                task_ref.map(|task| task.session_rebuilt).unwrap_or(false),
                task_ref
                    .map(|task_ref| {
                        task_ref
                            .turns
                            .iter()
                            .any(|turn| matches!(turn, crate::model::Turn::Agent { .. }))
                    })
                    .unwrap_or(false),
                task_ref.and_then(|task| task.acp_session_id.clone()),
            )
        };
        let route = crate::router::effective_route(route_override.as_deref());
        let acp_route = route.starts_with("acp");
        // The custom source is a stateless HTTP chat call, so every turn
        // after the first must carry the prior visible conversation itself;
        // stateful sources (ACP keeps a session, dsh bridges one) only need
        // the composed context when the conversation migrates across agents or
        // its session had to be rebuilt (workspace/cwd switch, restart, dead
        // agent process).
        let workspace_changed = has_prior_answer
            && last_workspace_id.as_deref() != workspace_id.as_deref();
        let live_session_rebuilt = has_prior_answer
            && acp_route
            && crate::router::acp_session_will_rebuild(
                &route,
                &workspace
                    .clone()
                    .unwrap_or_else(|| std::env::current_dir().unwrap_or_default()),
                acp_session_id.as_deref(),
            );
        let migrate = needs_migrated_context(
            route.as_str(),
            has_prior_answer,
            last_route.as_deref(),
            had_turns,
            ContextRebuild {
                workspace_changed,
                session_rebuilt: has_prior_answer
                    && (restored_session || live_session_rebuilt),
            },
        );

        // Resolve the task's expert and skills. A task created before this
        // field existed (`context_seeded == false`) inherits the process
        // defaults once, then keeps them; later catalog changes no longer
        // rewrite sessions that already started.
        let (expert, skills) = {
            let mut app = self.store.borrow_mut();
            match app.tasks.get_mut(task) {
                Some(task_ref) => {
                    if !task_ref.context_seeded {
                        task_ref.expert =
                            crate::catalog::active_expert().map(str::to_string);
                        task_ref.skills = Some(crate::catalog::enabled_skill_names());
                        task_ref.context_seeded = true;
                    }
                    (
                        task_ref.expert.clone(),
                        task_ref.skills.clone().unwrap_or_default(),
                    )
                }
                None => (None, Vec::new()),
            }
        };
        // ACP routes keep the transcript out of the prompt: the plugin first
        // tries `session/load` (capability-gated) and only falls back to this
        // bounded transcript when it has to start a fresh session. Other
        // stateful/custom prompts still receive the composed prompt directly.
        let replay_transcript = if migrate && acp_route {
            let app = self.store.borrow();
            app.tasks
                .get(task)
                .map(prior_context)
                .filter(|transcript| !transcript.trim().is_empty())
        } else {
            None
        };
        let turn_context = eb_api::TurnContext {
            allowed_tools: crate::catalog::allowed_tools(expert.as_deref())
                .map(|names| names.iter().map(|name| name.to_string()).collect()),
            session_id: acp_session_id,
            replay_transcript,
        };

        let agent_text = crate::catalog::prompt_for_context(&text, expert.as_deref(), &skills);
        let agent_text = if migrate && !acp_route {
            let app = self.store.borrow();
            match app.tasks.get(task) {
                Some(task_ref) => {
                    // The composed context mentions prior tool calls in a
                    // `[tool: ...]` notation. On a toolless channel the model
                    // imitates that notation and fabricates execution logs
                    // (observed in the wild), so the note is explicit.
                    let note = (route == "custom").then(|| {
                        "\nNote: this channel HAS real tools (read_file, write_file, list_dir, run_command) working on the task workspace. To act, emit a function/tool call — results are executed for real and returned to you. Never narrate a command or its output without an actual tool call and its result."
                    });
                    migrated_prompt_with(task_ref, &agent_text, note)
                }
                None => agent_text,
            }
        } else {
            agent_text
        };
        // A dispatched plan item carries the old always-allow approval. The
        // kernel migrates it into a re-confirmation question: nothing runs on
        // the strength of the old record.
        let legacy_plan = if dispatched {
            let item_id = self
                .store
                .borrow()
                .tasks
                .get(task)
                .and_then(|task| task.plan_item_id.clone());
            item_id.and_then(|id| {
                let (approved_at, approximated) = crate::schedule::item_approved_at(&id)?;
                if approximated {
                    eprintln!(
                        "kernel-bridge: plan item {id} has no recorded approval time; the audit record uses the plan's creation time"
                    );
                }
                Some(LegacyPlanRef {
                    plan_id: id,
                    workspace: workspace
                        .clone()
                        .unwrap_or_else(|| std::env::current_dir().unwrap_or_default()),
                    approved_at_ms: approved_at.saturating_mul(1000),
                })
            })
        } else {
            None
        };

        let plan_item_id = self
            .store
            .borrow()
            .tasks
            .get(task)
            .and_then(|task| task.plan_item_id.clone());
        let token = self.bridge.submit(TurnRequest {
            prompt: agent_text,
            workspace: workspace.clone(),
            route: Some(route.clone()),
            context: turn_context,
            legacy_plan,
            plan_item_id,
        });
        if let Some(task_ref) = self.store.borrow_mut().tasks.get_mut(task) {
            task_ref.last_route = Some(route.clone());
            task_ref.last_workspace_id = workspace_id.clone();
            task_ref.session_rebuilt = false;
        }
        crate::state::save(&self.store);
        self.active.borrow_mut().push(Active { task, token });

        self.drain();
        self.schedule();
        self.refresh_now();

        // The screenshot harnesses photograph the finished conversation right
        // after the submit, so they wait for the kernel round trip here. A
        // real send never blocks the main thread this way.
        if harness_settles_synchronously() {
            self.settle_bounded(Duration::from_secs(10));
        }

        if let Some(ms) = cancel_after_ms() {
            let runner = self.clone();
            gtk::glib::timeout_add_local_once(Duration::from_millis(ms), move || {
                runner.cancel();
            });
        }
    }

    /// Claim due schedules, then start at most one approved plan item.
    ///
    /// One-shot jobs still submit through the normal composer path. Plan runs
    /// are recorded here and only become conversations after the user approves
    /// them. Returns notice text for a plan that was just written or expired.
    pub fn poll_schedule(self: &Rc<Self>) -> Vec<String> {
        let snaps = {
            let app = self.store.borrow();
            crate::schedule::snapshots(&app.tasks, &app.workspaces)
        };
        let mut notices = Vec::new();
        for event in crate::schedule::tick(crate::schedule::unix_now(), &snaps) {
            match event {
                crate::schedule::Tick::RunPrompt {
                    title,
                    prompt,
                    scope,
                } => {
                    eprintln!("scheduler: running '{title}' (scope={scope})");
                    if prompt.is_empty() {
                        continue;
                    }
                    // Scheduler prompt jobs are agent conversations, not
                    // workspace-bound work: run them all as background tasks
                    // bound to no workspace, so a scheduled run never creates
                    // or lands in a workspace. Cross jobs additionally fold
                    // in the cross-workspace digest.
                    let prompt = if scope == "cross" {
                        let app = self.store.borrow();
                        let snaps = crate::schedule::snapshots(&app.tasks, &app.workspaces);
                        format!(
                            "{prompt}\n\n[cross-workspace context]\n{}",
                            crate::schedule::cross_digest(&snaps)
                        )
                    } else {
                        prompt
                    };
                    let index = self
                        .store
                        .borrow_mut()
                        .begin_background_task(&title, &prompt);
                    if let Some(index) = index {
                        if let Some(task) = self.store.borrow_mut().tasks.get_mut(index) {
                            task.cross_workspace = true;
                        }
                        crate::state::save(&self.store);
                        self.refresher.request();
                        self.pump_dispatches();
                    }
                }
                crate::schedule::Tick::PlanReady { title, items } => {
                    eprintln!("scheduler: plan '{title}' ready ({items} items)");
                    notices.push(format!("Daily plan \"{title}\" is ready ({items} items)."));
                }
                crate::schedule::Tick::PlanExpired { title } => {
                    eprintln!("scheduler: plan '{title}' timed out");
                    notices.push(format!(
                        "Plan \"{title}\" timed out and will merge into the next one."
                    ));
                }
            }
        }
        self.pump_dispatches();
        notices
    }

    /// Create sidebar rows for approved items and start one when the agent slot
    /// is free. ACP has a single session, so a dispatched turn waits while any
    /// ACP turn — including the user's — is still running.
    pub fn pump_dispatches(self: &Rc<Self>) {
        if self.transfer_active.get() {
            return;
        }
        let mut created = false;
        for item in crate::schedule::dispatch_queue() {
            let exists = self
                .store
                .borrow()
                .tasks
                .iter()
                .any(|task| task.plan_item_id.as_deref() == Some(item.item_id.as_str()));
            if exists {
                continue;
            }
            let Some(index) = self
                .store
                .borrow_mut()
                .begin_background_task(&item.title, &item.prompt)
            else {
                continue;
            };
            {
                let mut app = self.store.borrow_mut();
                if let Some(task) = app.tasks.get_mut(index) {
                    task.plan_item_id = Some(item.item_id.clone());
                    task.workspace_id = item.workspace_id.clone();
                    task.agent_route = item.agent_route.clone();
                }
            }
            crate::schedule::note_session(&item.item_id, &format!("task:{index}"));
            created = true;
        }
        if created {
            crate::state::save(&self.store);
            self.refresher.request();
        }
        let candidate = {
            let app = self.store.borrow();
            next_dispatch_candidate(&app.tasks, |item_id| {
                crate::schedule::item_approved_at(item_id).map(|(at, _)| at)
            })
        };
        let Some(DispatchCandidate {
            index,
            route,
            prompt,
        }) = candidate
        else {
            return;
        };
        if self.dispatch_blocked(index, route.as_deref()) {
            return;
        }
        self.launch_turn(index, prompt);
    }

    fn dispatch_blocked(&self, index: usize, route: Option<&str>) -> bool {
        let active = self.active.borrow();
        if active.iter().any(|slot| slot.task == index) {
            return true;
        }
        let app = self.store.borrow();
        let starting_acp = crate::router::effective_route(route).starts_with("acp");
        active.iter().any(|slot| {
            let Some(task) = app.tasks.get(slot.task) else {
                return false;
            };
            if task.origin.as_deref() == Some("dispatched") {
                return true;
            }
            starting_acp
                && crate::router::effective_route(task.agent_route.as_deref()).starts_with("acp")
        })
    }

    /// Cancel the turns streaming in the task the user is looking at; the
    /// producer reports the terminal event and the normal drain path marks the
    /// turn finished. Background turns in other tasks are untouched.
    pub fn cancel(&self) {
        if std::env::var_os("EB_DEBUG").is_some() {
            eprintln!("agent: cancel requested");
        }
        self.cancel_target(CancelTarget::Current);
    }

    /// Cancel every active turn belonging to `task` (specified-task entry).
    pub fn cancel_task(&self, task: usize) {
        self.cancel_target(CancelTarget::Task(task));
    }

    /// Cancel every active turn in every task (cancel-all entry).
    pub fn cancel_all(&self) {
        self.cancel_target(CancelTarget::All);
    }

    fn cancel_target(&self, target: CancelTarget) {
        let tokens = {
            let app = self.store.borrow();
            let active = self.active.borrow();
            cancel_tokens(&active, &app.route, target)
        };
        for token in tokens {
            self.bridge.cancel(token);
        }
    }

    /// Answer everything only the window can decide: a permission ask the
    /// kernel is holding, a migrated plan approval, or a dispatch under review.
    fn poll_host_requests(&self) {
        self.apply_review_resolutions();
        for request in self.bridge.take_host_requests() {
            if std::env::var_os("EB_DEBUG").is_some() {
                eprintln!("kernel-bridge: host request {}", request.label());
            }
            match request {
                HostRequest::Permission {
                    request,
                    scope,
                    reply,
                } => self.ask_permission(PermissionJob {
                    request,
                    scope,
                    reply,
                }),
                HostRequest::LegacyConfirm {
                    grant,
                    plan_id,
                    baseline,
                    reply,
                } => self.ask_legacy_confirm(&grant.to_string(), plan_id, &baseline, reply),
                HostRequest::Review {
                    dispatch,
                    reason,
                    reply,
                } => self.ask_review(&dispatch.to_string(), &reason, reply),
            }
        }
    }

    /// Write landed kernel review verdicts back to their host tasks. This is
    /// what turns a restored interrupted turn into a failed/confirmed one (or
    /// keeps it interrupted while the dispatch is still running) for carryover.
    fn apply_review_resolutions(&self) {
        let resolutions = self.bridge.take_review_resolutions();
        if resolutions.is_empty() {
            return;
        }
        let changed = {
            let mut app = self.store.borrow_mut();
            let mut changed = false;
            for resolution in &resolutions {
                changed |= crate::state::apply_review_resolution(&mut app.tasks, resolution);
            }
            changed
        };
        if changed {
            crate::state::save(&self.store);
            self.refresh_now();
        }
    }

    fn ask_permission(&self, job: PermissionJob) {
        let options = job.request.options.clone();
        // Headless harness path: answer without opening a window. The default
        // (unset) is the in-window popover below.
        if let Ok(mode) = std::env::var("EB_PERMISSION_AUTO") {
            let wanted: &[&str] = if mode == "allow" {
                &["allow_once", "allow_always"]
            } else {
                &["reject_once", "reject_always"]
            };
            let selected = options
                .iter()
                .find(|option| wanted.contains(&option.kind.as_str()))
                .map(|option| PermissionDecision::Selected(option.id.clone()))
                .unwrap_or(PermissionDecision::Cancelled);
            let _ = job.reply.send(selected);
            return;
        }
        if let Some(anchor) = self.permission_anchor_for_ask() {
            self.ask_permission_popover(job, anchor);
            return;
        }
        let dialog = gtk::MessageDialog::new(
            Some(&self.window),
            gtk::DialogFlags::MODAL | gtk::DialogFlags::DESTROY_WITH_PARENT,
            gtk::MessageType::Question,
            gtk::ButtonsType::None,
            &job.request.title,
        );
        dialog.set_title("Permission required");
        dialog.format_secondary_text(Some(&scope_line(&job.scope)));
        if std::env::var_os("EB_DEBUG").is_some() {
            eprintln!(
                "permission: showing {:?} ({} options) parent_visible={}",
                job.request.title,
                options.len(),
                self.window.is_visible()
            );
        }
        for (index, option) in options.iter().enumerate() {
            dialog.add_button(&option.label, gtk::ResponseType::Other(index as u16));
        }
        dialog.add_button("Reject", gtk::ResponseType::Cancel);
        dialog.set_keep_above(true);
        dialog.set_position(gtk::WindowPosition::CenterOnParent);
        dialog.show_all();
        dialog.present();
        if std::env::var_os("EB_DEBUG").is_some() {
            eprintln!(
                "permission: dialog visible={} mapped={} allocation={:?}",
                dialog.is_visible(),
                dialog.is_mapped(),
                dialog.allocation()
            );
        }
        let response = dialog.run();
        dialog.close();

        let decision = match response {
            gtk::ResponseType::Other(index) => options
                .get(index as usize)
                .map(|option| PermissionDecision::Selected(option.id.clone()))
                .unwrap_or(PermissionDecision::Cancelled),
            _ => PermissionDecision::Cancelled,
        };
        if std::env::var_os("EB_DEBUG").is_some() {
            eprintln!("permission: decision {decision:?}");
        }
        let _ = job.reply.send(decision);
    }

    fn ask_permission_popover(&self, job: PermissionJob, anchor: gtk::Widget) {
        let popover = gtk::Popover::new(Some(&anchor));
        popover.set_modal(true);
        popover.set_position(gtk::PositionType::Top);
        popover.set_constrain_to(gtk::PopoverConstraint::Window);

        let content = gtk::Box::new(gtk::Orientation::Vertical, 8);
        content.set_margin_top(12);
        content.set_margin_bottom(12);
        content.set_margin_start(12);
        content.set_margin_end(12);
        let title = gtk::Label::new(Some(&job.request.title));
        title.set_xalign(0.0);
        title.set_line_wrap(true);
        title.set_width_chars(1);
        title.set_max_width_chars(60);
        content.pack_start(&title, false, false, 0);

        let scope = gtk::Label::new(Some(&scope_line(&job.scope)));
        scope.set_xalign(0.0);
        scope.set_line_wrap(true);
        scope.set_width_chars(1);
        scope.set_max_width_chars(60);
        content.pack_start(&scope, false, false, 0);

        let buttons = gtk::Box::new(gtk::Orientation::Horizontal, 8);
        buttons.set_halign(gtk::Align::End);
        let decision = Rc::new(RefCell::new(None));
        let main_loop = gtk::glib::MainLoop::new(None, false);
        let mut auto_click: Option<gtk::Button> = None;
        let click_mode = std::env::var("EB_PERMISSION_CLICK").ok();
        for option in &job.request.options {
            let button = gtk::Button::with_label(&option.label);
            if auto_click.is_none()
                && click_mode.as_deref() == Some("allow")
                && option.kind.starts_with("allow")
            {
                auto_click = Some(button.clone());
            }
            button.connect_clicked({
                let decision = decision.clone();
                let popover = popover.clone();
                let main_loop = main_loop.clone();
                let id = option.id.clone();
                move |_| {
                    *decision.borrow_mut() = Some(PermissionDecision::Selected(id.clone()));
                    popover.popdown();
                    main_loop.quit();
                }
            });
            buttons.pack_start(&button, false, false, 0);
        }
        // ACP normally includes a reject option already; only add the escape
        // hatch when it does not.
        if !job
            .request
            .options
            .iter()
            .any(|option| option.kind.starts_with("reject"))
        {
            let reject = gtk::Button::with_label("Reject");
            reject.connect_clicked({
                let decision = decision.clone();
                let popover = popover.clone();
                let main_loop = main_loop.clone();
                move |_| {
                    *decision.borrow_mut() = Some(PermissionDecision::Cancelled);
                    popover.popdown();
                    main_loop.quit();
                }
            });
            if auto_click.is_none() && click_mode.as_deref() == Some("reject") {
                auto_click = Some(reject.clone());
            }
            buttons.pack_start(&reject, false, false, 0);
        }
        content.pack_start(&buttons, false, false, 0);

        popover.connect_closed({
            let main_loop = main_loop.clone();
            move |_| main_loop.quit()
        });
        popover.add(&content);
        content.show_all();
        if std::env::var_os("EB_DEBUG").is_some() {
            eprintln!(
                "permission: popover {:?} ({} options)",
                job.request.title,
                job.request.options.len()
            );
        }
        popover.popup();
        if let Some(button) = auto_click {
            gtk::glib::timeout_add_local_once(Duration::from_millis(100), move || {
                button.clicked();
            });
        }
        main_loop.run();
        let decision = decision
            .borrow_mut()
            .take()
            .unwrap_or(PermissionDecision::Cancelled);
        if std::env::var_os("EB_DEBUG").is_some() {
            eprintln!("permission: decision {decision:?}");
        }
        let _ = job.reply.send(decision);
    }

    /// A plan item approved under the old always-allow model. The kernel
    /// migrated that approval into a question; nothing runs until the user
    /// answers it here, and the answer is spent by this one turn.
    fn ask_legacy_confirm(
        &self,
        grant: &str,
        plan_id: String,
        baseline: &eb_kernel::ApprovalScope,
        reply: SyncSender<bool>,
    ) {
        if let Ok(mode) = std::env::var("EB_PERMISSION_AUTO") {
            let _ = reply.send(mode == "allow");
            return;
        }
        let dialog = gtk::MessageDialog::new(
            Some(&self.window),
            gtk::DialogFlags::MODAL | gtk::DialogFlags::DESTROY_WITH_PARENT,
            gtk::MessageType::Question,
            gtk::ButtonsType::None,
            &format!("Re-confirm the authorization for plan item {plan_id}"),
        );
        dialog.set_title("Authorization required");
        dialog.format_secondary_text(Some(&format!(
            "This item was approved under the old always-allow model, which recorded no scope. \
             It now authorizes nothing until you re-confirm what it may do.\n\n{}",
            scope_line(&PermissionScope {
                tool_class: Some(baseline.tool_class.clone()),
                path: baseline.path_prefix.clone(),
            })
        )));
        dialog.add_button("Re-confirm for this run", gtk::ResponseType::Accept);
        dialog.add_button("Refuse", gtk::ResponseType::Cancel);
        dialog.set_keep_above(true);
        dialog.set_position(gtk::WindowPosition::CenterOnParent);
        dialog.show_all();
        dialog.present();
        let confirmed = dialog.run() == gtk::ResponseType::Accept;
        dialog.close();
        eprintln!(
            "kernel-bridge: migrated grant {grant} for plan item {plan_id} answered: {}",
            if confirmed { "re-confirmed" } else { "refused" }
        );
        let _ = reply.send(confirmed);
    }

    /// A dispatch whose execution state the kernel could not prove. It stays
    /// under review until the user says what happened — never auto-settled.
    ///
    /// An unknown execution state is not a permission question, so
    /// `EB_PERMISSION_AUTO` does not answer it. Only the probe-only
    /// `EB_REVIEW_AUTO` may, and only when it names a verdict; any other value
    /// (`false`, `off`, a typo) answers nothing and leaves the dialog to a
    /// person. `EB_REVIEW_CLICK` drives that same dialog unattended by
    /// clicking one of its buttons, which is what proves the dialog path
    /// rather than the short-circuit above it.
    fn ask_review(&self, dispatch: &str, reason: &str, reply: SyncSender<ReviewChoice>) {
        if let Ok(mode) = std::env::var("EB_REVIEW_AUTO") {
            let choice = match mode.as_str() {
                "confirmed-exited" => Some(ReviewChoice::ConfirmedExited),
                "still-running" => Some(ReviewChoice::StillRunning),
                "abandon" => Some(ReviewChoice::Abandon),
                _ => None,
            };
            match choice {
                Some(choice) => {
                    eprintln!(
                        "kernel-bridge: review of {dispatch} answered by EB_REVIEW_AUTO ({mode})"
                    );
                    let _ = reply.send(choice);
                    return;
                }
                None => eprintln!(
                    "kernel-bridge: EB_REVIEW_AUTO={mode:?} names no verdict; the review of \
                     {dispatch} goes to the dialog"
                ),
            }
        }
        let dialog = gtk::MessageDialog::new(
            Some(&self.window),
            gtk::DialogFlags::MODAL | gtk::DialogFlags::DESTROY_WITH_PARENT,
            gtk::MessageType::Warning,
            gtk::ButtonsType::None,
            &format!("This turn ended in an unknown state ({reason})"),
        );
        dialog.set_title("Review required");
        dialog.format_secondary_text(Some(&format!(
            "The kernel could not prove whether dispatch {dispatch} is still running. \
             Nothing was re-dispatched or settled automatically."
        )));
        let add = |label: &str, response: gtk::ResponseType| {
            (dialog.add_button(label, response), response)
        };
        let stopped = add("It has stopped", gtk::ResponseType::Accept);
        let running = add("It is still running", gtk::ResponseType::Yes);
        let abandon = add("Abandon it", gtk::ResponseType::Cancel);
        dialog.set_keep_above(true);
        dialog.set_position(gtk::WindowPosition::CenterOnParent);
        dialog.show_all();
        dialog.present();
        if std::env::var_os("EB_DEBUG").is_some() {
            eprintln!(
                "review: dialog for {dispatch} visible={} mapped={}",
                dialog.is_visible(),
                dialog.is_mapped()
            );
        }
        if let Some(mode) = std::env::var("EB_REVIEW_CLICK").ok() {
            let picked = match mode.as_str() {
                "confirmed-exited" => Some(stopped),
                "still-running" => Some(running),
                "abandon" => Some(abandon),
                other => {
                    eprintln!(
                        "review: EB_REVIEW_CLICK={other:?} names no button; the dialog of \
                         {dispatch} stays open"
                    );
                    None
                }
            };
            if let Some((button, response)) = picked {
                let dialog = dialog.clone();
                let dispatch = dispatch.to_string();
                gtk::glib::timeout_add_local_once(Duration::from_millis(250), move || {
                    eprintln!("review: harness clicking the dialog of {dispatch}");
                    match button.downcast::<gtk::Button>() {
                        Ok(button) => button.clicked(),
                        Err(_) => dialog.response(response),
                    }
                });
            }
        }
        let choice = match dialog.run() {
            gtk::ResponseType::Accept => ReviewChoice::ConfirmedExited,
            gtk::ResponseType::Yes => ReviewChoice::StillRunning,
            _ => ReviewChoice::Abandon,
        };
        dialog.close();
        eprintln!("kernel-bridge: review of {dispatch} answered by the dialog: {choice:?}");
        let _ = reply.send(choice);
    }

    /// Whether any answer is still streaming. The fake-agent harness polls
    /// this and quits when every stream reaches a terminal event.
    pub fn is_busy(&self) -> bool {
        !self.active.borrow().is_empty()
    }

    /// Claim the source for a one-click transfer. Fails closed while any turn
    /// is still in flight, and blocks new turns until [`Self::end_transfer`].
    pub fn begin_transfer(self: &Rc<Self>) -> Result<(), String> {
        if self.transfer_active.get() {
            return Err("a transfer is already in progress".into());
        }
        self.drain();
        let in_flight = self.active.borrow().len();
        if in_flight != 0 {
            return Err(format!(
                "{in_flight} turn(s) still in flight; stop the running turn before transferring"
            ));
        }
        crate::state::begin_transfer_freeze()?;
        self.transfer_active.set(true);
        Ok(())
    }

    pub fn end_transfer(&self) {
        self.transfer_active.set(false);
        crate::state::end_transfer_freeze();
    }

    pub fn is_transfer_active(&self) -> bool {
        self.transfer_active.get()
    }

    /// Flush persisted state and capture the host-side half of the quiescence
    /// evidence. Refuses to claim a flush while events or host requests are
    /// still buffered, or while a turn is in flight.
    pub fn transfer_flush_evidence(&self) -> Result<eb_transfer::FlushEvidence, String> {
        if !self.transfer_active.get() || !crate::state::transfer_freeze_active() {
            return Err("transfer guard is not held".into());
        }
        let in_flight = self.active.borrow().len();
        if in_flight != 0 {
            return Err(format!("{in_flight} turn(s) still in flight during flush"));
        }
        let saved = crate::state::save_transfer_flush(&self.store)?;
        let buffered = self.bridge.buffered_event_count();
        if buffered != 0 {
            return Err(format!(
                "{buffered} kernel event(s) are still buffered; source is not quiescent"
            ));
        }
        let pending = self.bridge.pending_host_requests();
        if pending != 0 {
            return Err(format!(
                "{pending} host request(s) are still pending; answer or cancel them first"
            ));
        }
        let cursor = self.bridge.latest_cursor();
        Ok(eb_transfer::FlushEvidence {
            state_saved: true,
            state_path: saved.state_path,
            state_sha256: saved.state_sha256,
            kernel_cursor: cursor,
            kernel_events_flushed: true,
            pending_host_requests: 0,
            detail: format!(
                "in-flight turns=0; host state saved and hashed; kernel event buffer drained at cursor {cursor}; pending host requests=0"
            ),
        })
    }


    /// Apply one agent event. An `Artifact` is a file report only: it must
    /// not clear the Read/tool preview or the shared WebView stack — the
    /// Files list and the reading's `pending_update` hint are the V1
    /// surface for written files.
    fn apply_event(&self, task: usize, event: AgentEvent) -> bool {
        self.store.borrow_mut().apply_agent_event(task, event)
    }

    fn supersede_task(&self, task: usize) {
        let stale: Vec<Active> = {
            let mut slot = self.active.borrow_mut();
            let mut stale = Vec::new();
            let mut index = 0;
            while index < slot.len() {
                if slot[index].task == task {
                    stale.push(slot.remove(index));
                } else {
                    index += 1;
                }
            }
            stale
        };
        for active in stale {
            self.apply_event(
                task,
                AgentEvent::Failed {
                    message: "Cancelled".to_string(),
                },
            );
            self.bridge.cancel(active.token);
        }
    }

    /// Wait, bounded, for every turn to reach a terminal event. Only the
    /// screenshot harnesses call this: they photograph the finished
    /// conversation immediately after submitting.
    fn settle_bounded(self: &Rc<Self>, budget: Duration) {
        let deadline = std::time::Instant::now() + budget;
        while std::time::Instant::now() < deadline {
            self.drain();
            if self.active.borrow().is_empty() {
                return;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        eprintln!("runner: a turn was still running when the harness stopped waiting");
    }

    /// The file a just-reported block wrote, if it exists on disk. `Diff`
    /// blocks carry the path directly; tool rows often carry it in the title
    /// ("Write /abs/path").
    fn written_file_artifact(&self, task: usize, event: &AgentEvent) -> Option<Artifact> {
        let AgentEvent::Block { block } = event else {
            return None;
        };
        let paths = collect_written_paths(block);
        if paths.is_empty() {
            return None;
        }
        let app = self.store.borrow();
        let task = app.tasks.get(task)?;
        let workspace_root = task.workspace_id.as_deref().and_then(|id| {
            app.workspaces
                .iter()
                .find(|workspace| workspace.id == id)
                .map(|workspace| workspace.root.clone())
        });
        let mut bases: Vec<std::path::PathBuf> = Vec::new();
        if let Some(root) = workspace_root {
            bases.push(std::path::PathBuf::from(root));
        }
        bases.push(std::path::PathBuf::from("."));
        resolve_file_artifact(&paths, &bases)
    }

    fn task_of(&self, token: u64) -> Option<usize> {
        self.active
            .borrow()
            .iter()
            .find(|active| active.token == token)
            .map(|active| active.task)
    }

    fn drain(self: &Rc<Self>) {
        let events = self.bridge.drain_events();
        if events.is_empty() {
            return;
        }
        let mut applied = false;
        let mut closed: Vec<(u64, usize)> = Vec::new();
        for item in events {
            let Some(task) = self.task_of(item.token) else {
                // A turn the host already superseded or closed.
                continue;
            };
            let event = item.event;
            if std::env::var_os("EB_DEBUG").is_some() {
                eprintln!("agent: task {task} event {event:?}");
            }
            let done = matches!(event, AgentEvent::Finished | AgentEvent::Failed { .. });
            // WorkBuddy surfaces every file the agent writes in the artifact
            // panel. V1 keeps that record but treats it as a file report
            // only: the Files list is the surface, never a preview/panel
            // takeover.
            self.apply_event(task, event.clone());
            if let Some(artifact) = self.written_file_artifact(task, &event) {
                self.apply_event(task, AgentEvent::Artifact { artifact });
            }
            // The dsh bridge projects one session at a time. Only the turn
            // whose task still owns the bridge's active session may write its
            // live deltas there; a background task must not append into the
            // conversation the user is looking at.
            let mirrored = {
                let app = self.store.borrow();
                app.tasks
                    .get(task)
                    .and_then(|task| task.session_id.clone())
                    .is_some_and(|id| crate::bridge::active_session().as_deref() == Some(id.as_str()))
            };
            if !done && mirrored {
                let text = self
                    .store
                    .borrow()
                    .tasks
                    .get(task)
                    .and_then(|task| {
                        task.turns.iter().rev().find_map(|turn| match turn {
                            crate::model::Turn::Agent { blocks, .. } => Some(
                                blocks
                                    .iter()
                                    .filter_map(|block| match block {
                                        crate::model::Block::Text(text) => Some(text.clone()),
                                        _ => None,
                                    })
                                    .collect::<Vec<_>>()
                                    .join("\n"),
                            ),
                            _ => None,
                        })
                    })
                    .unwrap_or_default();
                if !text.is_empty() {
                    let _ = crate::bridge::append_attempt(&text);
                }
            }
            applied = true;
            if done {
                closed.push((item.token, task));
            }
        }
        if !closed.is_empty() {
            let mut slot = self.active.borrow_mut();
            slot.retain(|active| !closed.iter().any(|(token, _)| *token == active.token));
        }
        let closed_tasks: Vec<usize> = closed.into_iter().map(|(_, task)| task).collect();
        let closed_any = !closed_tasks.is_empty();
        for task in &closed_tasks {
            self.commit_finished_turn(*task);
        }
        if closed_any {
            // Persist the completed turns so switching tasks after a restart
            // shows the conversations, not just the titles.
            crate::state::save(&self.store);
        }
        if applied {
            // Agent events must paint even when no UI handler follows them.
            // `request_now` avoids relying on an idle callback that can be
            // starved while a modal permission popover owns a nested loop.
            self.refresh_now();
        }
        if closed_any {
            // The slot just freed. Start the next approved plan item, if one
            // is queued and the shared agent session is idle.
            self.pump_dispatches();
        }
    }

    /// Commit a finished turn to the task's dsh session — but only while that
    /// session is still the bridge's active one. If the user has since opened
    /// another task, the bridge has moved on and this projection is skipped.
    fn commit_finished_turn(&self, task: usize) {
        let (session_id, prompt, answer, tools) = {
            let app = self.store.borrow();
            let Some(task_ref) = app.tasks.get(task) else {
                return;
            };
            let prompt = task_ref
                .turns
                .iter()
                .rev()
                .find_map(|turn| match turn {
                    crate::model::Turn::User { text, .. } => Some(text.clone()),
                    _ => None,
                })
                .unwrap_or_default();
            let mut answer = String::new();
            let mut tools: Vec<(String, String, String)> = Vec::new();
            if let Some(crate::model::Turn::Agent { blocks, .. }) = task_ref
                .turns
                .iter()
                .rev()
                .find(|turn| matches!(turn, crate::model::Turn::Agent { .. }))
            {
                collect_blocks(blocks, &mut answer, &mut tools);
            }
            (task_ref.session_id.clone(), prompt, answer, tools)
        };
        if let Some(session_id) = session_id {
            if crate::bridge::active_session().as_deref() == Some(session_id.as_str())
                && !answer.is_empty()
            {
                let _ = crate::bridge::finish_turn(&answer, &tools);
            }
        }
    }

    fn schedule(self: &Rc<Self>) {
        if self.active.borrow().is_empty() || self.polling.replace(true) {
            return;
        }
        let runner = self.clone();
        let mut ticks = 0u32;
        gtk::glib::timeout_add_local(Duration::from_millis(16), move || {
            runner.drain();
            ticks = ticks.wrapping_add(1);
            // Deltas repaint from drain(), but the elapsed status needs a
            // clock even when the agent is silent. One repaint per ~0.5s is
            // enough; repainting every 16ms burns a full core while waiting.
            if ticks % 30 == 0 {
                // EB_FAKE_STREAM=1 fabricates a Delta on every elapsed
                // repaint, exercising the streaming render path (in-place
                // text updates) without a live agent.
                if std::env::var_os("EB_FAKE_STREAM").is_some() {
                    // Once per stream, write a real file and report it the way
                    // an agent edit does — exercises the artifact pop-open.
                    static FAKE_FILE: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
                    if !FAKE_FILE.get().copied().unwrap_or(false) {
                        let _ = FAKE_FILE.set(true);
                        // Exercise the streamed-thought render path (the same
                        // shape ACP's agent_thought_chunk produces).
                        if let Some(active) = runner.active.borrow().last() {
                            runner.apply_event(
                                active.task,
                                eb_api::AgentEvent::Thought {
                                    text: "Considering the edit… ".into(),
                                },
                            );
                        }
                        let dir = std::env::temp_dir().join("evobuddy-fake-stream");
                        let _ = std::fs::create_dir_all(&dir);
                        let file = dir.join("quine.c");
                        let _ = std::fs::write(
                            &file,
                            "#include <stdio.h>\nint main(){char *s=\"#include <stdio.h>%cint main()%c{%char *s=%c%s%c;printf(s,10,34,s,34);}\";printf(s,10,34,s,34);}\n",
                        );
                        let fake_block = eb_api::AgentEvent::Block {
                            block: crate::model::Block::Diff {
                                path: file.display().to_string(),
                                added: 2,
                                removed: 0,
                                lines: Vec::new(),
                            },
                        };
                        if let Some(active) = runner.active.borrow().last() {
                            let task = active.task;
                            runner.apply_event(task, fake_block.clone());
                            // Same interception the drain applies to real
                            // agents: the written file pops the panel open.
                            if let Some(artifact) = runner.written_file_artifact(task, &fake_block)
                            {
                                runner.apply_event(task, eb_api::AgentEvent::Artifact { artifact });
                            }
                        }
                    }
                    let applied = if let Some(active) = runner.active.borrow().last() {
                        runner.apply_event(
                            active.task,
                            eb_api::AgentEvent::Delta {
                                text: " tick".into(),
                            },
                        )
                    } else {
                        false
                    };
                    if std::env::var_os("EB_DEBUG").is_some() {
                        eprintln!("fake-stream: delta applied={applied}");
                    }
                }
                runner.refresher.request();
            }
            if !runner.active.borrow().is_empty() {
                gtk::glib::ControlFlow::Continue
            } else {
                runner.polling.set(false);
                gtk::glib::ControlFlow::Break
            }
        });
    }
}

impl Drop for Runner {
    fn drop(&mut self) {
        for active in std::mem::take(self.active.get_mut()) {
            self.bridge.cancel(active.token);
        }
    }
}

/// Flatten ACP/agent blocks into the text and tool rows stored in dsh.
fn collect_blocks(
    blocks: &[crate::model::Block],
    answer: &mut String,
    tools: &mut Vec<(String, String, String)>,
) {
    for block in blocks {
        match block {
            crate::model::Block::Text(text) => {
                if !answer.is_empty() && !text.is_empty() {
                    answer.push('\n');
                }
                answer.push_str(text);
            }
            crate::model::Block::Tool {
                primary, detail, ..
            } => {
                tools.push((
                    primary.clone(),
                    detail.clone().unwrap_or_default(),
                    String::new(),
                ));
            }
            crate::model::Block::Exec {
                command,
                output,
                exit_code,
            } => {
                tools.push((
                    "exec".into(),
                    serde_json::json!({ "command": command }).to_string(),
                    serde_json::json!({ "output": output, "exitCode": exit_code }).to_string(),
                ));
            }
            crate::model::Block::Diff {
                path,
                added,
                removed,
                lines,
            } => {
                let lines: Vec<_> = lines
                    .iter()
                    .map(|line| match line {
                        crate::model::DiffLine::Add(text) => {
                            serde_json::json!({ "kind": "add", "text": text })
                        }
                        crate::model::DiffLine::Remove(text) => {
                            serde_json::json!({ "kind": "remove", "text": text })
                        }
                        crate::model::DiffLine::Context(text) => {
                            serde_json::json!({ "kind": "context", "text": text })
                        }
                    })
                    .collect();
                tools.push((
                    "diff".into(),
                    serde_json::json!({ "path": path, "added": added, "removed": removed })
                        .to_string(),
                    serde_json::json!({ "lines": lines }).to_string(),
                ));
            }
            crate::model::Block::Group { blocks, .. } => collect_blocks(blocks, answer, tools),
            _ => {}
        }
    }
}

/// The screenshot harnesses photograph the conversation right after a
/// submit, so they wait for the kernel round trip instead of polling.
fn harness_settles_synchronously() -> bool {
    std::env::var_os("EB_DEMO").is_some() || std::env::var_os("EB_DEMO_BLOCKS").is_some()
}

/// What the kernel will actually grant, shown next to every ask so the user
/// sees the bound instead of a bare "Allow?".
fn scope_line(scope: &PermissionScope) -> String {
    let class = scope.tool_class.as_deref().unwrap_or("unknown");
    match &scope.path {
        Some(path) => format!("Tool class: {class} — limited to {}", path.display()),
        None => format!("Tool class: {class} — no path reported, so this grant is unbounded"),
    }
}

fn cancel_after_ms() -> Option<u64> {
    std::env::var("EB_CANCEL_AFTER_MS")
        .ok()
        .and_then(|value| value.parse::<u64>().ok())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn custom_route_always_carries_context_after_the_first_turn() {
        // First message: nothing to carry.
        assert!(!needs_migrated_context(
            "custom",
            false,
            None,
            false,
            ContextRebuild::default()
        ));
        // Every later turn: the stateless HTTP call needs the history.
        assert!(needs_migrated_context(
            "custom",
            true,
            Some("custom"),
            true,
            ContextRebuild::default()
        ));
        assert!(needs_migrated_context(
            "custom",
            true,
            None,
            true,
            ContextRebuild::default()
        ));
    }

    #[test]
    fn migrated_prompt_carries_the_tool_note_for_custom() {
        let mut task = task_with_turns();
        if let crate::model::Turn::Agent { blocks, .. } = &mut task.turns[1] {
            blocks.push(crate::model::Block::Tool {
                status: "Ran".into(),
                primary: "gcc quine.c".into(),
                detail: None,
                path: None,
            });
        }
        // migrated_prompt keeps every turn but the last pair, so one more
        // user turn makes the tool-bearing turn part of the context.
        task.turns.push(crate::model::Turn::User {
            text: "run it".into(),
            time: "now".into(),
        });
        let prompt = migrated_prompt_with(&task, "next", Some("\nNote: tools are real"));
        assert!(prompt.contains("[tool: gcc quine.c]"));
        assert!(prompt.ends_with("New request:\nnext\nNote: tools are real"));
        // The plain migration keeps the original shape without the note.
        assert!(!migrated_prompt(&task, "next").contains("tools are real"));
    }

    #[test]
    fn stateful_routes_only_migrate_across_agents() {
        // Same agent, its own session keeps the context.
        assert!(!needs_migrated_context(
            "acp:opencode",
            true,
            Some("acp:opencode"),
            true,
            ContextRebuild::default()
        ));
        // The conversation moved to another agent: carry it.
        assert!(needs_migrated_context(
            "acp:grok",
            true,
            Some("acp:opencode"),
            true,
            ContextRebuild::default()
        ));
        assert!(needs_migrated_context(
            "acp:opencode",
            true,
            None,
            true,
            ContextRebuild::default()
        ));
    }

    #[test]
    fn stateful_routes_migrate_when_workspace_or_session_is_rebuilt() {
        // Same agent and workspace: no migration without a rebuild signal.
        assert!(!needs_migrated_context(
            "acp:opencode",
            true,
            Some("acp:opencode"),
            true,
            ContextRebuild::default()
        ));
        // Workspace/cwd change forces a different ACP session cwd.
        assert!(needs_migrated_context(
            "acp:opencode",
            true,
            Some("acp:opencode"),
            true,
            ContextRebuild {
                workspace_changed: true,
                session_rebuilt: false,
            }
        ));
        // Restart / dead session rebuild.
        assert!(needs_migrated_context(
            "acp:opencode",
            true,
            Some("acp:opencode"),
            true,
            ContextRebuild {
                workspace_changed: false,
                session_rebuilt: true,
            }
        ));
        // First turn has no transcript to replay even if the task was restored.
        assert!(!needs_migrated_context(
            "acp:opencode",
            false,
            None,
            false,
            ContextRebuild {
                workspace_changed: true,
                session_rebuilt: true,
            }
        ));
    }

    #[test]
    fn transcript_builder_enforces_replay_event_budget_and_marker() {
        let mut task = task_with_turns();
        let end = crate::workspace_ui::MAX_REPLAY_EVENTS;
        task.turns.clear();
        for index in 0..=end {
            task.turns.push(crate::model::Turn::User {
                text: format!("question {index}"),
                time: "now".into(),
            });
            task.turns.push(crate::model::Turn::Agent {
                name: "ACP".into(),
                status: None,
                blocks: vec![crate::model::Block::Text(format!("answer {index}"))],
                streaming: false,
                time: None,
                interrupted: false,
            });
        }
        // Current pair is excluded, leaving exactly end + ... prior turns.
        task.turns.push(crate::model::Turn::User {
            text: "current".into(),
            time: "now".into(),
        });
        task.turns.push(crate::model::Turn::Agent {
            name: "ACP".into(),
            status: None,
            blocks: Vec::new(),
            streaming: false,
            time: None,
            interrupted: false,
        });
        let transcript = bounded_transcript(&task);
        assert!(
            transcript.contains(crate::workspace_ui::REPLAY_TRUNCATED_MARKER),
            "event bound did not append the shared truncation marker"
        );
        assert!(
            transcript.contains("User: question 0"),
            "oldest events must be retained until the bound is reached"
        );
        assert!(
            !transcript.contains("question 10000"),
            "events past the bound must be dropped"
        );
    }

    #[test]
    fn transcript_builder_enforces_replay_byte_budget_and_marker() {
        let mut task = task_with_turns();
        task.turns[0] = crate::model::Turn::User {
            text: "a".repeat(crate::workspace_ui::MAX_REPLAY_BYTES + 1),
            time: "now".into(),
        };
        let transcript = bounded_transcript(&task);
        assert_eq!(
            transcript.trim(),
            crate::workspace_ui::REPLAY_TRUNCATED_MARKER,
            "an oversized event must be rejected with the shared marker"
        );
        assert!(
            transcript.len() < 1024,
            "oversized history must not be materialized"
        );
    }

    fn task_with_turns() -> crate::model::Task {
        crate::model::Task {
            title: "demo".into(),
            meta: String::new(),
            turns: vec![
                crate::model::Turn::User {
                    text: "first question".into(),
                    time: "now".into(),
                },
                crate::model::Turn::Agent {
                    name: "ACP".into(),
                    status: Some("Finished".into()),
                    blocks: vec![crate::model::Block::Text("first answer".into())],
                    streaming: false,
                    time: None,
                    interrupted: false,
                },
                crate::model::Turn::User {
                    text: "current question".into(),
                    time: "now".into(),
                },
                crate::model::Turn::Agent {
                    name: "EvoBuddy".into(),
                    status: None,
                    blocks: Vec::new(),
                    streaming: true,
                    time: None,
                    interrupted: false,
                },
            ],
            artifact: None,
            artifacts: Vec::new(),
            files: eb_api::files::FileRegistry::default(),
            reading: None,
            session_id: None,
            acp_session_id: None,
            workspace_id: None,
            last_workspace_id: None,
            session_rebuilt: false,
            agent_route: Some("acp:grok".into()),
            last_route: Some("acp:opencode".into()),
            expert: None,
            skills: None,
            context_seeded: false,
            usage: None,
            pending_permission: None,
            started_at: None,
            updated_at: None,
            pinned: false,
            archived: false,
            failure_unseen: false,
            unread: false,
            origin: None,
            plan_item_id: None,
            dispatch_queued: false,
            adopted: false,
            cross_workspace: false,
        }
    }

    /// End-to-end host+plugin fixture check (fixture agent, not a live
    /// provider): switching workspace changes the ACP cwd, rebuilds the
    /// session, and the prior transcript reaches the fresh session's prompt.
    #[test]
    fn workspace_switch_rebuild_replays_prior_transcript_to_no_load_agent() {
        let python = std::process::Command::new("python3")
            .arg("--version")
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
            .map(|status| status.success())
            .unwrap_or(false);
        if !python {
            eprintln!("skipping fixture E2E test: python3 not available");
            return;
        }
        let stamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|time| time.as_nanos())
            .unwrap_or(0);
        let dir = std::env::temp_dir().join(format!(
            "eb-agent-replay-{}-{stamp}",
            std::process::id()
        ));
        let dir_b = dir.join("workspace-b");
        std::fs::create_dir_all(&dir_b).unwrap();
        let fixture = format!(
            "{}/../plugins/eb-plugin-acp-agent/tests/fixtures/fake_acp.py",
            env!("CARGO_MANIFEST_DIR")
        );
        let agent = eb_plugin_acp_agent::AcpAgent::new(eb_plugin_acp_agent::AcpConfig {
            program: "python3".to_string(),
            args: vec![fixture],
            cwd: dir.clone(),
            auto_approve: false,
            name: "fixture".to_string(),
            debug: false,
            env: vec![
                ("FAKE_ACP_SCENARIO".to_string(), "grok_no_load".to_string()),
                ("FAKE_ACP_ECHO_PROMPT".to_string(), "1".to_string()),
            ],
            auth_method: None,
            tail: eb_plugin_acp_agent::TailPolicy {
                first: std::time::Duration::from_millis(200),
                quiet: std::time::Duration::from_secs(2),
                busy: std::time::Duration::from_secs(4),
                max: std::time::Duration::from_secs(10),
            },
            log: None,
        });

        let mut task = task_with_turns();
        task.turns[0] = crate::model::Turn::User {
            text: "remember the launch code is 7".into(),
            time: "now".into(),
        };
        task.turns[1] = crate::model::Turn::Agent {
            name: "ACP".into(),
            status: Some("Finished".into()),
            blocks: vec![crate::model::Block::Text("noted 7.".into())],
            streaming: false,
            time: None,
            interrupted: false,
        };
        task.turns[2] = crate::model::Turn::User {
            text: "what is the launch code?".into(),
            time: "now".into(),
        };
        task.agent_route = Some("acp:grok".into());
        task.last_route = Some("acp:grok".into());
        task.last_workspace_id = Some("ws-a".into());
        task.workspace_id = Some("ws-b".into());
        let has_prior_answer = true;
        let workspace_changed = task.last_workspace_id != task.workspace_id;
        assert!(workspace_changed);
        assert!(needs_migrated_context(
            "acp:grok",
            has_prior_answer,
            task.last_route.as_deref(),
            task.turns.len() > 2,
            ContextRebuild {
                workspace_changed,
                session_rebuilt: false,
            }
        ));
        let transcript = prior_context(&task);
        assert!(transcript.contains("User: remember the launch code is 7"));
        let turn_context = eb_api::TurnContext {
            allowed_tools: None,
            session_id: None,
            replay_transcript: Some(transcript),
        };

        use eb_api::AnswerSource as _;
        let (sink, stream) = eb_api::AgentSink::channel();
        let _handle = agent.start_in_context(
            "what is the launch code?",
            sink,
            std::sync::Arc::new(eb_api::DenyAll),
            Some(dir_b),
            Some("acp:grok"),
            turn_context,
        );
        let mut events = Vec::new();
        loop {
            match stream.recv_timeout(std::time::Duration::from_secs(10)) {
                Ok(event) => {
                    let terminal = matches!(
                        event,
                        eb_api::AgentEvent::Finished | eb_api::AgentEvent::Failed { .. }
                    );
                    events.push(event);
                    if terminal {
                        break;
                    }
                }
                Err(error) => panic!("fixture stream ended early: {error:?} ({events:?})"),
            }
        }
        assert!(
            events.iter().all(|event| !matches!(event, eb_api::AgentEvent::Replay { .. })),
            "fallback transcript must not surface as Replay events: {events:?}"
        );
        let text: String = events
            .iter()
            .filter_map(|event| match event {
                eb_api::AgentEvent::Delta { text } => Some(text.as_str()),
                _ => None,
            })
            .collect();
        assert!(text.contains("remember the launch code is 7"), "text: {text:?}");
        assert!(text.contains("noted 7."), "text: {text:?}");
        assert!(
            text.contains("New request:\nwhat is the launch code?"),
            "text: {text:?}"
        );
        assert!(text.contains("Hello from ACP."), "text: {text:?}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn migrated_prompt_contains_prior_turns_not_current_turn() {
        let prompt = migrated_prompt(&task_with_turns(), "current question");
        assert!(prompt.contains("first question"));
        assert!(prompt.contains("first answer"));
        assert!(!prompt.contains("User: current question"));
        assert!(prompt.ends_with("New request:\ncurrent question"));
    }

    #[test]
    fn migrated_prompt_bounds_very_long_context() {
        let mut task = task_with_turns();
        task.turns[1] = crate::model::Turn::Agent {
            name: "ACP".into(),
            status: None,
            blocks: vec![crate::model::Block::Text("x".repeat(40_000))],
            streaming: false,
            time: None,
            interrupted: false,
        };
        let prompt = migrated_prompt(&task, "next");
        assert!(prompt.len() < 30_000);
        assert!(prompt.contains("earlier context omitted"));
    }

    /// The regression the intermittent hangs came from: a source that blocks
    /// inside `start` must cost the main thread its budget, not the window.
    #[test]
    fn the_start_handshake_wait_is_bounded() {
        let (_tx, rx) = mpsc::sync_channel(1);
        let started = std::time::Instant::now();
        let error = match await_start(rx, Duration::from_millis(30)) {
            Ok(_) => panic!("a silent agent must not hang the caller"),
            Err(error) => error,
        };
        assert!(error.contains("did not acknowledge"), "{error}");
        assert!(
            started.elapsed() < Duration::from_secs(2),
            "{:?}",
            started.elapsed()
        );

        let (tx, rx) = mpsc::sync_channel(1);
        tx.send(Ok(Box::new(eb_api::NoopHandle) as Box<dyn AnswerHandle>))
            .unwrap();
        assert!(await_start(rx, Duration::from_secs(1)).is_ok());

        let (_tx, rx) = mpsc::sync_channel::<Result<Box<dyn AnswerHandle>, String>>(1);
        drop(_tx);
        let error = match await_start(rx, Duration::from_secs(1)) {
            Ok(_) => panic!("a dropped reply is an error"),
            Err(error) => error,
        };
        assert!(error.contains("dropped the start request"), "{error}");
    }

    #[test]
    fn cancel_entries_cover_current_specified_and_all_tasks() {
        let active = vec![
            Active { task: 0, token: 10 },
            Active { task: 1, token: 11 },
            Active { task: 2, token: 12 },
        ];
        let route = crate::model::Route::Task(0);
        assert_eq!(
            cancel_tokens(&active, &route, CancelTarget::Current),
            vec![10]
        );
        assert_eq!(
            cancel_tokens(&active, &route, CancelTarget::Task(2)),
            vec![12]
        );
        assert_eq!(
            cancel_tokens(&active, &route, CancelTarget::All),
            vec![10, 11, 12]
        );
        assert!(
            cancel_tokens(&active, &crate::model::Route::Welcome, CancelTarget::Current).is_empty(),
            "a non-task route has no current turn to cancel"
        );

        // Every active slot of one task is stopped, not only the newest one.
        let repeated = vec![
            Active { task: 0, token: 1 },
            Active { task: 1, token: 2 },
            Active { task: 1, token: 3 },
        ];
        let route = crate::model::Route::Task(1);
        assert_eq!(
            cancel_tokens(&repeated, &route, CancelTarget::Current),
            vec![2, 3]
        );
        assert_eq!(
            cancel_tokens(&repeated, &route, CancelTarget::Task(1)),
            vec![2, 3]
        );
        assert_eq!(
            cancel_tokens(&repeated, &route, CancelTarget::All),
            vec![1, 2, 3]
        );
    }

    fn queued_dispatched_task(app: &mut crate::model::App, title: &str, prompt: &str) -> usize {
        app.begin_background_task(title, prompt).unwrap()
    }

    #[test]
    fn dispatch_selects_oldest_approved_item_even_when_it_is_later_in_tasks_array() {
        let mut app = crate::model::App::new();
        // Array order is newer-first: the older approval lives at index 1.
        let newer = queued_dispatched_task(&mut app, "Newer", "newer prompt");
        app.tasks[newer].plan_item_id = Some("item-new".into());
        app.tasks[newer].updated_at = Some(200);
        app.tasks[newer].agent_route = Some("custom".into());
        let older = queued_dispatched_task(&mut app, "Older", "older prompt");
        app.tasks[older].plan_item_id = Some("item-old".into());
        app.tasks[older].updated_at = Some(100);
        app.tasks[older].agent_route = Some("acp:grok".into());

        let approved = |id: &str| match id {
            "item-new" => Some(200),
            "item-old" => Some(100),
            _ => None,
        };
        let picked = next_dispatch_candidate(&app.tasks, approved).expect("a queued candidate");
        assert_eq!(picked.index, older, "approval time must beat tasks array order");
        assert_eq!(picked.prompt, "older prompt");
        assert_eq!(picked.route.as_deref(), Some("acp:grok"));
    }

    #[test]
    fn dispatch_ties_break_fifo_and_fallback_to_task_timestamp() {
        let mut app = crate::model::App::new();
        let first = queued_dispatched_task(&mut app, "First", "first prompt");
        app.tasks[first].plan_item_id = Some("item-first".into());
        let second = queued_dispatched_task(&mut app, "Second", "second prompt");
        app.tasks[second].plan_item_id = Some("item-second".into());
        // Same-second approvals keep FIFO enqueue order.
        let same = next_dispatch_candidate(&app.tasks, |_| Some(500)).unwrap();
        assert_eq!(same.index, first);

        // Scheduled prompt tasks without plan items use updated_at as their
        // enqueue key, still by timestamp even when later in the array.
        app.tasks[first].plan_item_id = None;
        app.tasks[first].updated_at = Some(900);
        app.tasks[second].plan_item_id = None;
        app.tasks[second].updated_at = Some(400);
        let fallback = next_dispatch_candidate(&app.tasks, |_| Some(1)).unwrap();
        assert_eq!(fallback.index, second);
    }

    /// Artifact resolution reads on the main thread, so a huge or binary file
    /// must cost a bounded read instead of an allocation, a panic, or a stall.
    #[test]
    fn artifact_reads_are_bounded_and_character_safe() {
        const MAX: usize = 512 * 1024;
        let dir = std::env::temp_dir().join("evobuddy-bounded-artifact");
        std::fs::create_dir_all(&dir).unwrap();

        // A multi-byte character straddling the read limit used to make
        // `String::truncate` panic on the UI thread.
        let big = dir.join("huge.txt");
        let mut text = "a".repeat(MAX - 1);
        text.push_str("éé");
        std::fs::write(&big, &text).unwrap();
        let artifact = resolve_file_artifact(
            &[big.display().to_string()],
            &[std::path::PathBuf::from(".")],
        )
        .expect("the bounded prefix is still text");
        assert!(artifact.code.len() < MAX);
        assert_eq!(artifact.name, "huge.txt");

        // Invalid UTF-8 deeper in the file means it is not a preview at all.
        let binary = dir.join("blob.bin");
        let mut bytes = vec![b'x'; 64];
        bytes[32] = 0xff;
        bytes[33] = 0xfe;
        std::fs::write(&binary, &bytes).unwrap();
        assert!(resolve_file_artifact(
            &[binary.display().to_string()],
            &[std::path::PathBuf::from(".")],
        )
        .is_none());
    }
}

use super::*;

/// A Diff block naming a written file must surface that file's content as
/// the artifact WorkBuddy-style: the panel pops open with the source.
#[test]
fn written_files_surface_as_artifacts() {
    let dir = std::env::temp_dir().join("evobuddy-artifact-test");
    std::fs::create_dir_all(&dir).unwrap();
    let file = dir.join("quine.c");
    std::fs::write(&file, "#include <stdio.h>\nint main(){}\n").unwrap();

    let block = crate::model::Block::Diff {
        path: file.display().to_string(),
        added: 2,
        removed: 0,
        lines: Vec::new(),
    };
    let paths = collect_written_paths(&block);
    assert_eq!(paths, vec![file.display().to_string()]);

    let artifact = resolve_file_artifact(&paths, &[std::path::PathBuf::from(".")])
        .expect("written file resolves");
    assert_eq!(artifact.name, "quine.c");
    assert!(artifact.code.contains("#include <stdio.h>"));
}

#[test]
fn tool_rows_with_paths_surface_too() {
    let block = crate::model::Block::Tool {
        status: "Ran".into(),
        primary: "Write /tmp/evobuddy-tool-path/example.txt".into(),
        detail: None,
        path: None,
    };
    assert_eq!(
        collect_written_paths(&block),
        vec!["/tmp/evobuddy-tool-path/example.txt".to_string()]
    );
    // A path with spaces used to be dropped outright; now the whole
    // remainder is a candidate and existence decides.
    let spaced = std::env::temp_dir()
        .join("evobuddy tool path")
        .join("example.txt")
        .display()
        .to_string();
    let block = crate::model::Block::Tool {
        status: "Ran".into(),
        primary: format!("Write {spaced}"),
        detail: None,
        path: None,
    };
    assert_eq!(
        collect_written_paths(&block),
        vec![
            spaced.split(' ').next().unwrap().to_string(),
            spaced.clone(),
        ]
    );
    let dir = std::env::temp_dir().join("evobuddy tool path");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("example.txt"), "spaced").unwrap();
    let artifact = resolve_file_artifact(
        &collect_written_paths(&block),
        &[std::path::PathBuf::from(".")],
    )
    .expect("spaced path resolves");
    assert_eq!(artifact.name, "example.txt");
    assert_eq!(artifact.code, "spaced");
    // A trailing note after the path still resolves via the first token.
    let plain = std::env::temp_dir()
        .join("evobuddy-note")
        .join("x.txt")
        .display()
        .to_string();
    let dir = std::env::temp_dir().join("evobuddy-note");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("x.txt"), "noted").unwrap();
    let block = crate::model::Block::Tool {
        status: "Ran".into(),
        primary: format!("Write {plain} created"),
        detail: None,
        path: None,
    };
    let artifact = resolve_file_artifact(
        &collect_written_paths(&block),
        &[std::path::PathBuf::from(".")],
    )
    .expect("noted path resolves");
    assert_eq!(artifact.code, "noted");
    // relative paths resolve against the given bases
    let block = crate::model::Block::Diff {
        path: "src/main.rs".into(),
        added: 1,
        removed: 0,
        lines: Vec::new(),
    };
    let paths = collect_written_paths(&block);
    // cargo test runs with the package root as cwd
    assert!(resolve_file_artifact(&paths, &[std::path::PathBuf::from(".")]).is_some());
}
