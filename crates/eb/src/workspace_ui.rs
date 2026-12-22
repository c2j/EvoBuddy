//! Dialogs and state transitions for the sidebar's Workspace actions.

use gtk::prelude::*;

use crate::model::{Block, DiffLine, Store, WorkspaceState};
use crate::shell::Refresher;
use crate::sidebar::WorkspaceAction;
use crate::widgets::{class, text};

/// Hard bounds on one `session/load` replay materialised into a transcript.
///
/// The replay stream comes from an external agent and is untrusted. Recorded
/// real histories for #42 were ~109 KiB / 37 updates (opencode) and ~64 KiB /
/// 36 updates (jcode), so 10,000 events and 4 MiB of payload leave orders of
/// magnitude of headroom while keeping a malicious history's memory and
/// persisted task bounded (a few MiB, not an unbounded vector).
pub(crate) const MAX_REPLAY_EVENTS: usize = 10_000;
pub(crate) const MAX_REPLAY_BYTES: usize = 4 * 1024 * 1024;
pub(crate) const REPLAY_TRUNCATED_MARKER: &str =
    "[历史回放已截断：内容超过回放上限，后续历史未载入]";

/// WorkBuddy-style "+ New Workspace": ask for a name, create
/// `<default storage path>/<name>`, and select it.
pub fn prompt_new(window: &gtk::ApplicationWindow, store: &Store, refresher: &Refresher) {
    let dialog = gtk::Dialog::with_buttons(
        Some("New Workspace"),
        Some(window),
        gtk::DialogFlags::MODAL | gtk::DialogFlags::DESTROY_WITH_PARENT,
        &[
            ("Cancel", gtk::ResponseType::Cancel),
            ("Create", gtk::ResponseType::Accept),
        ],
    );
    dialog.set_default_response(gtk::ResponseType::Accept);
    let entry = gtk::Entry::new();
    entry.set_placeholder_text(Some("Workspace name"));
    entry.set_activates_default(true);
    entry.set_margin_top(12);
    entry.set_margin_bottom(12);
    entry.set_margin_start(12);
    entry.set_margin_end(12);
    dialog.content_area().pack_start(&entry, false, false, 0);
    dialog.show_all();
    let response = dialog.run();
    let name = entry.text().to_string();
    dialog.close();
    if response != gtk::ResponseType::Accept {
        return;
    }
    let Some(workspace) = crate::workspace::create_named(&name) else {
        return;
    };
    select_new(workspace, store, refresher);
}

/// WorkBuddy-style "Open Local Folder": adopt a user-chosen directory as a
/// kept workspace without touching its contents.
pub fn open_local(window: &gtk::ApplicationWindow, store: &Store, refresher: &Refresher) {
    let chooser = gtk::FileChooserDialog::new(
        Some("Open Local Folder"),
        Some(window),
        gtk::FileChooserAction::SelectFolder,
    );
    chooser.add_button("Cancel", gtk::ResponseType::Cancel);
    chooser.add_button("Open", gtk::ResponseType::Accept);
    chooser.set_select_multiple(false);
    chooser.show_all();
    let response = chooser.run();
    let folder = chooser.filename();
    chooser.close();
    if response != gtk::ResponseType::Accept {
        return;
    }
    let Some(path) = folder else {
        return;
    };
    let Some(workspace) = crate::workspace::create_at(&path) else {
        return;
    };
    select_new(workspace, store, refresher);
}

/// Insert a freshly created workspace, select it for the current task (or the
/// picker itself on the landing page), and persist.
fn select_new(workspace: crate::model::Workspace, store: &Store, refresher: &Refresher) {
    let mut app = store.borrow_mut();
    // One entity per root: adopting an already-open folder reselects it.
    if let Some(position) = app
        .workspaces
        .iter()
        .position(|existing| existing.root == workspace.root)
    {
        app.workspace = position + 2;
    } else {
        let id = workspace.id.clone();
        app.workspaces.push(workspace);
        app.workspace = app.workspaces.len() + 1;
    }
    let selected = app.workspaces[app.workspace.saturating_sub(2)].id.clone();
    if let crate::model::Route::Task(index) = app.route {
        if let Some(task) = app.tasks.get_mut(index) {
            task.workspace_id = Some(selected);
            task.updated_at = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|time| time.as_secs())
                .ok();
        }
    }
    drop(app);
    crate::state::save(store);
    refresher.request();
}

/// Local-time workspace name used as the Save-to-Workspace prefill, e.g.
/// `2026-10-20-20-11-39`. Shells out to `date`; falls back to Unix seconds.
fn timestamp_name() -> String {
    #[cfg(unix)]
    {
        if let Ok(output) = std::process::Command::new("date")
            .arg("+%Y-%m-%d-%H-%M-%S")
            .output()
        {
            if output.status.success() {
                let name = String::from_utf8_lossy(&output.stdout).trim().to_string();
                if !name.is_empty() {
                    return name;
                }
            }
        }
    }
    let seconds = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|time| time.as_secs())
        .unwrap_or(0);
    format!("workspace-{seconds}")
}

/// WorkBuddy's "Save to Workspace": move an unassigned task into a Kept
/// workspace created under the default storage path.
fn save_task_to_workspace(
    window: &gtk::ApplicationWindow,
    store: &Store,
    refresher: &Refresher,
    index: usize,
) {
    let unassigned = ({
        let app = store.borrow();
        app.tasks
            .get(index)
            .is_some_and(|task| task.workspace_id.is_none())
    });
    if !unassigned {
        return;
    }
    let dialog = gtk::Dialog::with_buttons(
        Some("Save to Workspace"),
        Some(window),
        gtk::DialogFlags::MODAL | gtk::DialogFlags::DESTROY_WITH_PARENT,
        &[
            ("Cancel", gtk::ResponseType::Cancel),
            ("Save", gtk::ResponseType::Accept),
        ],
    );
    dialog.set_default_response(gtk::ResponseType::Accept);
    let content = dialog.content_area();
    content.set_margin_top(12);
    content.set_margin_bottom(12);
    content.set_margin_start(16);
    content.set_margin_end(16);
    let title = text("After Saving to Workspace", "eb-settings-name");
    content.pack_start(&title, false, false, 0);
    let bullets = gtk::Label::new(Some(
        "• Run multiple tasks at the same time without interference
         • Conversations and files are saved automatically
         • Come back anytime and continue where you left off",
    ));
    bullets.set_line_wrap(true);
    bullets.set_xalign(0.0);
    class(&bullets, "eb-settings-description");
    content.pack_start(&bullets, false, false, 8);
    let name_label = text("Workspace name", "eb-settings-description");
    content.pack_start(&name_label, false, false, 8);
    let entry = gtk::Entry::new();
    entry.set_text(&timestamp_name());
    entry.set_activates_default(true);
    content.pack_start(&entry, false, false, 4);
    dialog.show_all();
    let response = dialog.run();
    let name = entry.text().to_string();
    dialog.close();
    if response != gtk::ResponseType::Accept {
        return;
    }
    let name = name.trim();
    if name.is_empty() {
        return;
    }
    let Some(workspace) = crate::workspace::create_named(name) else {
        return;
    };
    let mut app = store.borrow_mut();
    // One entity per root: reselect an existing workspace if the directory
    // already hosts one.
    let position = match app
        .workspaces
        .iter()
        .position(|existing| existing.root == workspace.root)
    {
        Some(position) => position,
        None => {
            app.workspaces.push(workspace);
            app.workspaces.len() - 1
        }
    };
    let id = app.workspaces[position].id.clone();
    if let Some(task) = app.tasks.get_mut(index) {
        task.workspace_id = Some(id);
        task.updated_at = Some(now());
    }
    if app.route == crate::model::Route::Task(index) {
        app.workspace = position + 2;
    }
    drop(app);
    crate::state::save(store);
    refresher.request();
}

/// Share Task: copy the transcript (title plus every turn) to the clipboard.
/// Genuinely useful today; a proper share sheet can replace this later.
fn share_task(store: &Store, index: usize) {
    let text = {
        let app = store.borrow();
        let Some(task) = app.tasks.get(index) else {
            return;
        };
        let mut out = format!("{}\n", task.title);
        for turn in &task.turns {
            match turn {
                crate::model::Turn::User { text, .. } => {
                    out.push_str("\n— user —\n");
                    out.push_str(text);
                }
                crate::model::Turn::Agent { name, blocks, .. } => {
                    out.push_str("\n— ");
                    out.push_str(name);
                    out.push_str(" —\n");
                    for block in blocks {
                        if let crate::model::Block::Text(text) = block {
                            out.push_str(text);
                        }
                    }
                }
                _ => {}
            }
        }
        out
    };
    let clipboard = gtk::Clipboard::get(&gtk::gdk::SELECTION_CLIPBOARD);
    clipboard.set_text(&text);
}

/// Open in a separate window: a read-only transcript window for the task. The
/// window intentionally outlives this call — GTK keeps top levels alive until
/// the user closes them.
fn open_in_window(store: &Store, index: usize) {
    let (title, body) = {
        let app = store.borrow();
        let Some(task) = app.tasks.get(index) else {
            return;
        };
        let mut out = String::new();
        for turn in &task.turns {
            match turn {
                crate::model::Turn::User { text, .. } => {
                    out.push_str("— user —\n");
                    out.push_str(text);
                    out.push_str("\n\n");
                }
                crate::model::Turn::Agent { name, blocks, .. } => {
                    out.push_str("— ");
                    out.push_str(name);
                    out.push_str(" —\n");
                    for block in blocks {
                        if let crate::model::Block::Text(text) = block {
                            out.push_str(text);
                        }
                    }
                    out.push_str("\n\n");
                }
                _ => {}
            }
        }
        (task.title.clone(), out)
    };
    let window = gtk::Window::new(gtk::WindowType::Toplevel);
    window.set_title(&format!("{title} — EvoBuddy"));
    window.set_default_size(720, 560);
    let scroller = gtk::ScrolledWindow::new(gtk::Adjustment::NONE, gtk::Adjustment::NONE);
    scroller.set_policy(gtk::PolicyType::Never, gtk::PolicyType::Automatic);
    let view = gtk::TextView::new();
    view.set_editable(false);
    view.set_cursor_visible(false);
    view.set_wrap_mode(gtk::WrapMode::Word);
    view.set_margin_top(12);
    view.set_margin_bottom(12);
    view.set_margin_start(12);
    view.set_margin_end(12);
    view.buffer()
        .expect("text view always has a buffer")
        .set_text(&body);
    scroller.add(&view);
    window.add(&scroller);
    window.show_all();
}

/// Task row `...` menu actions (WorkBuddy parity subset).
pub fn run_task(
    window: &gtk::ApplicationWindow,
    store: &Store,
    refresher: &Refresher,
    agent: &std::rc::Rc<crate::agent::Runner>,
    action: crate::sidebar::TaskAction,
    index: usize,
) {
    match action {
        crate::sidebar::TaskAction::Pin => {
            let mut app = store.borrow_mut();
            if let Some(task) = app.tasks.get_mut(index) {
                task.pinned = !task.pinned;
                task.updated_at = Some(now());
            }
            drop(app);
            crate::state::save(store);
            refresher.request();
        }
        crate::sidebar::TaskAction::Rename => rename_task(window, store, refresher, index),
        crate::sidebar::TaskAction::ContinueSession => {
            continue_session(window, store, refresher, index);
        }
        crate::sidebar::TaskAction::SaveToWorkspace => {
            save_task_to_workspace(window, store, refresher, index);
        }
        crate::sidebar::TaskAction::ShareTask => share_task(store, index),
        crate::sidebar::TaskAction::Transfer => {
            crate::transfer::start(window, store, refresher, agent, index);
        }
        crate::sidebar::TaskAction::OpenWindow => open_in_window(store, index),
        crate::sidebar::TaskAction::Archive => {
            let mut app = store.borrow_mut();
            if let Some(task) = app.tasks.get_mut(index) {
                task.archived = !task.archived;
                task.updated_at = Some(now());
            }
            drop(app);
            crate::state::save(store);
            refresher.request();
        }
        crate::sidebar::TaskAction::OpenFolder => open_task_folder(store, index),
        crate::sidebar::TaskAction::Cancel => agent.cancel_task(index),
        crate::sidebar::TaskAction::CancelAll => agent.cancel_all(),
        crate::sidebar::TaskAction::Delete => delete_task(window, store, refresher, index),
    }
}

fn rename_task(
    window: &gtk::ApplicationWindow,
    store: &Store,
    refresher: &Refresher,
    index: usize,
) {
    let Some(current) = ({
        let app = store.borrow();
        app.tasks.get(index).map(|task| task.title.clone())
    }) else {
        return;
    };
    let dialog = gtk::Dialog::with_buttons(
        Some("Rename task"),
        Some(window),
        gtk::DialogFlags::MODAL | gtk::DialogFlags::DESTROY_WITH_PARENT,
        &[
            ("Cancel", gtk::ResponseType::Cancel),
            ("Save", gtk::ResponseType::Accept),
        ],
    );
    dialog.set_default_response(gtk::ResponseType::Accept);
    let entry = gtk::Entry::new();
    entry.set_text(&current);
    entry.set_activates_default(true);
    entry.set_margin_top(12);
    entry.set_margin_bottom(12);
    entry.set_margin_start(12);
    entry.set_margin_end(12);
    dialog.content_area().pack_start(&entry, false, false, 0);
    dialog.show_all();
    let response = dialog.run();
    let title = entry.text().to_string();
    dialog.close();
    if response != gtk::ResponseType::Accept {
        return;
    }
    let title = title.trim();
    if title.is_empty() {
        return;
    }
    let mut app = store.borrow_mut();
    if let Some(task) = app.tasks.get_mut(index) {
        task.title = title.to_string();
        task.updated_at = Some(now());
    }
    drop(app);
    crate::state::save(store);
    refresher.request();
}

enum SessionListOutcome {
    Ready(Vec<eb_plugin_acp_agent::AcpSessionInfo>),
    Manual(String),
    Failed(String),
}

fn task_load_context(
    store: &Store,
    index: usize,
) -> Option<(Option<String>, std::path::PathBuf, Option<String>)> {
    let app = store.borrow();
    let task = app.tasks.get(index)?;
    let workspace_id = task.workspace_id.clone();
    let workspace = workspace_id
        .as_deref()
        .and_then(|id| {
            app.workspaces
                .iter()
                .find(|workspace| workspace.id == id)
                .map(|workspace| std::path::PathBuf::from(&workspace.root))
        })
        .unwrap_or_else(|| {
            std::env::current_dir().unwrap_or_else(|_| std::path::PathBuf::from("."))
        });
    let route = task
        .agent_route
        .clone()
        .or_else(|| task.last_route.clone());
    Some((route, workspace, workspace_id))
}

fn continue_session(
    window: &gtk::ApplicationWindow,
    store: &Store,
    refresher: &Refresher,
    index: usize,
) {
    let Some((route_hint, workspace, workspace_id)) = task_load_context(store, index) else {
        return;
    };
    let (agent, route) = match crate::router::acp_agent_for_route(route_hint.as_deref()) {
        Ok(value) => value,
        Err(error) => {
            show_message(window, "Continue Session", &error);
            return;
        }
    };
    let agent_name = crate::agents::find(route.strip_prefix("acp:").unwrap_or(&route))
        .map(|entry| entry.label().to_string())
        .unwrap_or_else(|| route.clone());
    let outcome: std::sync::Arc<std::sync::Mutex<Option<SessionListOutcome>>> =
        std::sync::Arc::new(std::sync::Mutex::new(None));
    {
        let outcome = outcome.clone();
        let agent = agent.clone();
        let workspace = workspace.clone();
        let agent_name = agent_name.clone();
        std::thread::Builder::new()
            .name("evobuddy-acp-list".to_string())
            .spawn(move || {
                let result = match agent.capabilities(&workspace) {
                    Ok(caps) => {
                        if !caps.load_session {
                            SessionListOutcome::Failed(format!(
                                "{agent_name} does not advertise session/load; this agent keeps its current session behavior."
                            ))
                        } else if !caps.list_sessions {
                            SessionListOutcome::Manual(format!(
                                "{agent_name} supports session/load but not session/list. Enter the session ID to continue."
                            ))
                        } else {
                            match agent.list_sessions(&workspace) {
                                Ok(sessions) if sessions.is_empty() => {
                                    SessionListOutcome::Failed(format!(
                                        "{agent_name} returned no historical sessions."
                                    ))
                                }
                                Ok(sessions) => SessionListOutcome::Ready(sessions),
                                Err(error) => SessionListOutcome::Failed(error),
                            }
                        }
                    }
                    Err(error) => SessionListOutcome::Failed(error),
                };
                *outcome.lock().unwrap() = Some(result);
            })
            .expect("spawn session list");
    }
    let started = std::time::Instant::now();
    let poll_outcome = outcome.clone();
    let poll_window = window.clone();
    let poll_store = store.clone();
    let poll_refresher = refresher.clone();
    gtk::glib::timeout_add_local(std::time::Duration::from_millis(100), move || {
        let result = poll_outcome.lock().unwrap().take();
        let Some(result) = result else {
            if started.elapsed() > std::time::Duration::from_secs(30) {
                show_message(
                    &poll_window,
                    "Continue Session",
                    "Listing historical sessions timed out.",
                );
                return gtk::glib::ControlFlow::Break;
            }
            return gtk::glib::ControlFlow::Continue;
        };
        match result {
            SessionListOutcome::Ready(sessions) => {
                if let Some(selected) = choose_session(&poll_window, &sessions) {
                    let title = selected
                        .title
                        .clone()
                        .filter(|value| !value.trim().is_empty())
                        .unwrap_or_else(|| selected.session_id.clone());
                    start_session_load(
                        &poll_window,
                        &poll_store,
                        &poll_refresher,
                        agent.clone(),
                        route.clone(),
                        agent_name.clone(),
                        workspace.clone(),
                        workspace_id.clone(),
                        selected.session_id,
                        title,
                    );
                }
            }
            SessionListOutcome::Manual(prompt) => {
                if let Some(session_id) = prompt_session_id(&poll_window, &prompt) {
                    start_session_load(
                        &poll_window,
                        &poll_store,
                        &poll_refresher,
                        agent.clone(),
                        route.clone(),
                        agent_name.clone(),
                        workspace.clone(),
                        workspace_id.clone(),
                        session_id.clone(),
                        session_id,
                    );
                }
            }
            SessionListOutcome::Failed(error) => {
                show_message(&poll_window, "Continue Session", &error);
            }
        }
        gtk::glib::ControlFlow::Break
    });
}

fn choose_session(
    window: &gtk::ApplicationWindow,
    sessions: &[eb_plugin_acp_agent::AcpSessionInfo],
) -> Option<eb_plugin_acp_agent::AcpSessionInfo> {
    let dialog = gtk::Dialog::with_buttons(
        Some("Continue Session"),
        Some(window),
        gtk::DialogFlags::MODAL | gtk::DialogFlags::DESTROY_WITH_PARENT,
        &[
            ("Cancel", gtk::ResponseType::Cancel),
            ("Load", gtk::ResponseType::Accept),
        ],
    );
    dialog.set_default_response(gtk::ResponseType::Accept);
    let content = dialog.content_area();
    content.set_margin_top(12);
    content.set_margin_bottom(12);
    content.set_margin_start(16);
    content.set_margin_end(16);
    let label = text("Choose a historical session to load:", "eb-settings-name");
    content.pack_start(&label, false, false, 0);
    let combo = gtk::ComboBoxText::new();
    for (position, session) in sessions.iter().enumerate() {
        let title = session
            .title
            .as_deref()
            .filter(|value| !value.trim().is_empty())
            .unwrap_or(&session.session_id);
        let updated = session.updated_at.as_deref().unwrap_or("");
        let label = if updated.is_empty() {
            format!("{title} — {}", session.session_id)
        } else {
            format!("{title} — {} ({updated})", session.session_id)
        };
        combo.append(Some(&position.to_string()), &label);
    }
    combo.set_active(Some(0));
    content.pack_start(&combo, false, false, 8);
    dialog.show_all();
    let response = dialog.run();
    let active = combo.active_id();
    dialog.close();
    if response != gtk::ResponseType::Accept {
        return None;
    }
    active
        .and_then(|id| id.parse::<usize>().ok())
        .and_then(|position| sessions.get(position).cloned())
}

fn prompt_session_id(window: &gtk::ApplicationWindow, prompt: &str) -> Option<String> {
    let dialog = gtk::Dialog::with_buttons(
        Some("Continue Session"),
        Some(window),
        gtk::DialogFlags::MODAL | gtk::DialogFlags::DESTROY_WITH_PARENT,
        &[
            ("Cancel", gtk::ResponseType::Cancel),
            ("Load", gtk::ResponseType::Accept),
        ],
    );
    dialog.set_default_response(gtk::ResponseType::Accept);
    let content = dialog.content_area();
    content.set_margin_top(12);
    content.set_margin_bottom(12);
    content.set_margin_start(16);
    content.set_margin_end(16);
    let label = gtk::Label::new(Some(prompt));
    label.set_line_wrap(true);
    label.set_xalign(0.0);
    class(&label, "eb-settings-description");
    content.pack_start(&label, false, false, 0);
    let entry = gtk::Entry::new();
    entry.set_placeholder_text(Some("Session ID"));
    entry.set_activates_default(true);
    content.pack_start(&entry, false, false, 8);
    dialog.show_all();
    let response = dialog.run();
    let session_id = entry.text().to_string();
    dialog.close();
    if response != gtk::ResponseType::Accept {
        return None;
    }
    let session_id = session_id.trim();
    (!session_id.is_empty()).then(|| session_id.to_string())
}

fn start_session_load(
    window: &gtk::ApplicationWindow,
    store: &Store,
    refresher: &Refresher,
    agent: std::sync::Arc<eb_plugin_acp_agent::AcpAgent>,
    route: String,
    agent_name: String,
    workspace: std::path::PathBuf,
    workspace_id: Option<String>,
    session_id: String,
    title: String,
) {
    let outcome: std::sync::Arc<
        std::sync::Mutex<Option<Result<Vec<eb_api::AgentEvent>, String>>>,
    > = std::sync::Arc::new(std::sync::Mutex::new(None));
    {
        let outcome = outcome.clone();
        let session_id_worker = session_id.clone();
        let workspace_worker = workspace.clone();
        std::thread::Builder::new()
            .name("evobuddy-acp-load".to_string())
            .spawn(move || {
                let result = collect_loaded_events(agent, &session_id_worker, &workspace_worker);
                *outcome.lock().unwrap() = Some(result);
            })
            .expect("spawn session load");
    }
    let started = std::time::Instant::now();
    let poll_outcome = outcome.clone();
    let poll_window = window.clone();
    let poll_store = store.clone();
    let poll_refresher = refresher.clone();
    gtk::glib::timeout_add_local(std::time::Duration::from_millis(100), move || {
        let result = poll_outcome.lock().unwrap().take();
        let Some(result) = result else {
            if started.elapsed() > std::time::Duration::from_secs(180) {
                show_message(
                    &poll_window,
                    "Continue Session",
                    "Loading the historical session timed out.",
                );
                return gtk::glib::ControlFlow::Break;
            }
            return gtk::glib::ControlFlow::Continue;
        };
        match result {
            Ok(events) => {
                let mut app = poll_store.borrow_mut();
                let index = app.begin_loaded_task(
                    &title,
                    &agent_name,
                    &route,
                    &session_id,
                    workspace_id.clone(),
                );
                for event in events {
                    app.apply_agent_event(index, event);
                }
                if let Some(task) = app.tasks.get_mut(index) {
                    task.updated_at = Some(now());
                }
                drop(app);
                crate::state::save(&poll_store);
                poll_refresher.request();
            }
            Err(error) => show_message(&poll_window, "Continue Session", &error),
        }
        gtk::glib::ControlFlow::Break
    });
}

fn collect_loaded_events(
    agent: std::sync::Arc<eb_plugin_acp_agent::AcpAgent>,
    session_id: &str,
    workspace: &std::path::Path,
) -> Result<Vec<eb_api::AgentEvent>, String> {
    let (sink, stream) = eb_api::AgentSink::channel();
    let (done_tx, done_rx) = std::sync::mpsc::channel();
    let session_id_worker = session_id.to_string();
    let workspace_worker = workspace.to_path_buf();
    std::thread::Builder::new()
        .name("evobuddy-acp-load-worker".to_string())
        .spawn(move || {
            let result = agent.load_session(
                &session_id_worker,
                &workspace_worker,
                std::sync::Arc::new(eb_api::DenyAll),
                &sink,
            );
            drop(sink);
            let _ = done_tx.send(result);
        })
        .map_err(|error| format!("spawn session load worker: {error}"))?;
    let mut collector = ReplayCollector::new();
    loop {
        match stream.recv_timeout(std::time::Duration::from_millis(100)) {
            Ok(event) => collector.push(event),
            Err(eb_api::AgentStreamError::Timeout)
            | Err(eb_api::AgentStreamError::Empty) => continue,
            Err(eb_api::AgentStreamError::Closed) => break,
        }
    }
    match done_rx.recv_timeout(std::time::Duration::from_secs(10)) {
        Ok(Ok(())) => Ok(collector.finish()),
        Ok(Err(error)) => Err(error),
        Err(_) => Err("session load worker did not report a result".to_string()),
    }
}

/// Bounded sink for a replay stream. Once either cap is exceeded the rest of
/// the stream is drained and dropped (the producer must not block), and one
/// explicit marker is appended so the transcript never silently loses history.
struct ReplayCollector {
    events: Vec<eb_api::AgentEvent>,
    bytes: usize,
    truncated: bool,
}

impl ReplayCollector {
    fn new() -> Self {
        Self {
            events: Vec::new(),
            bytes: 0,
            truncated: false,
        }
    }

    fn push(&mut self, event: eb_api::AgentEvent) {
        if self.truncated {
            return;
        }
        let bytes = replay_event_bytes(&event);
        if self.events.len() >= MAX_REPLAY_EVENTS
            || self.bytes.saturating_add(bytes) > MAX_REPLAY_BYTES
        {
            self.truncated = true;
            self.events.push(eb_api::AgentEvent::Replay {
                event: Box::new(eb_api::AgentEvent::Block {
                    block: Block::Text(REPLAY_TRUNCATED_MARKER.to_string()),
                }),
            });
            return;
        }
        self.events.push(event);
        self.bytes += bytes;
    }

    fn finish(self) -> Vec<eb_api::AgentEvent> {
        self.events
    }
}

fn replay_event_bytes(event: &eb_api::AgentEvent) -> usize {
    use eb_api::AgentEvent;
    match event {
        AgentEvent::Started { name } => name.len(),
        AgentEvent::Status { text } | AgentEvent::Delta { text } | AgentEvent::Thought { text } => {
            text.len()
        }
        AgentEvent::Block { block } => block_bytes(block),
        AgentEvent::Artifact { artifact } => artifact.name.len() + artifact.code.len(),
        AgentEvent::FileReport { touches } => touches.iter().map(|touch| touch.path.len()).sum(),
        AgentEvent::PermissionRequested { request, .. } => {
            request.title.len()
                + request
                    .options
                    .iter()
                    .map(|option| option.id.len() + option.label.len() + option.kind.len())
                    .sum::<usize>()
        }
        AgentEvent::Session { id } => id.len(),
        AgentEvent::Replay { event } => replay_event_bytes(event),
        AgentEvent::Usage { .. } | AgentEvent::Finished => 0,
        AgentEvent::Failed { message } => message.len(),
    }
}

fn block_bytes(block: &Block) -> usize {
    match block {
        Block::Text(text) => text.len(),
        Block::Thought { text, .. } => text.len(),
        Block::Tool {
            status,
            primary,
            detail,
            path,
        } => {
            status.len()
                + primary.len()
                + detail.as_deref().map_or(0, str::len)
                + path.as_deref().map_or(0, str::len)
        }
        Block::Diff { path, lines, .. } => {
            path.len()
                + lines
                    .iter()
                    .map(|line| match line {
                        DiffLine::Add(text)
                        | DiffLine::Remove(text)
                        | DiffLine::Context(text) => text.len(),
                    })
                    .sum::<usize>()
        }
        Block::Exec { command, output, .. } => command.len() + output.len(),
        Block::Group { title, blocks, .. } => {
            title.len() + blocks.iter().map(block_bytes).sum::<usize>()
        }
        Block::Plan { entries } => entries
            .iter()
            .map(|entry| entry.content.len() + entry.status.len())
            .sum(),
        Block::Table { headers, rows } => {
            headers.iter().map(String::len).sum::<usize>()
                + rows.iter().flatten().map(String::len).sum::<usize>()
        }
    }
}

fn show_message(window: &gtk::ApplicationWindow, title: &str, message: &str) {
    let dialog = gtk::MessageDialog::new(
        Some(window),
        gtk::DialogFlags::MODAL | gtk::DialogFlags::DESTROY_WITH_PARENT,
        gtk::MessageType::Error,
        gtk::ButtonsType::None,
        message,
    );
    dialog.set_title(title);
    dialog.add_button("OK", gtk::ResponseType::Ok);
    dialog.set_default_response(gtk::ResponseType::Ok);
    dialog.show_all();
    let _ = dialog.run();
    dialog.close();
}

fn open_task_folder(store: &Store, index: usize) {
    let root = {
        let app = store.borrow();
        app.tasks.get(index).and_then(|task| {
            let id = task.workspace_id.as_deref()?;
            app.workspaces
                .iter()
                .find(|workspace| workspace.id == id)
                .map(|workspace| workspace.root.clone())
        })
    };
    let Some(root) = root else {
        return;
    };
    #[cfg(target_os = "macos")]
    let _ = std::process::Command::new("open").arg(&root).spawn();
    #[cfg(not(target_os = "macos"))]
    let _ = std::process::Command::new("xdg-open").arg(&root).spawn();
}

fn delete_task(
    window: &gtk::ApplicationWindow,
    store: &Store,
    refresher: &Refresher,
    index: usize,
) {
    let Some(title) = ({
        let app = store.borrow();
        app.tasks.get(index).map(|task| task.title.clone())
    }) else {
        return;
    };
    let dialog = gtk::MessageDialog::new(
        Some(window),
        gtk::DialogFlags::MODAL | gtk::DialogFlags::DESTROY_WITH_PARENT,
        gtk::MessageType::Warning,
        gtk::ButtonsType::None,
        &format!(
            "Delete task “{title}”?

Its conversation turns are removed. A workspace left without tasks is cleaned up."
        ),
    );
    dialog.add_button("Cancel", gtk::ResponseType::Cancel);
    dialog.add_button("Delete", gtk::ResponseType::Accept);
    dialog.set_default_response(gtk::ResponseType::Cancel);
    dialog.show_all();
    let response = dialog.run();
    dialog.close();
    if response != gtk::ResponseType::Accept {
        return;
    }
    {
        let mut app = store.borrow_mut();
        if index < app.tasks.len() {
            app.tasks.remove(index);
        }
        // The catalog page targets the last opened task; keep that pointer
        // valid when an earlier row disappears.
        app.active_task = match app.active_task {
            Some(active) if active == index => None,
            Some(active) if active > index => Some(active - 1),
            other => other,
        };
        match app.route {
            crate::model::Route::Task(open) if open >= app.tasks.len() => {
                app.route = if app.tasks.is_empty() {
                    crate::model::Route::Welcome
                } else {
                    crate::model::Route::Task(app.tasks.len() - 1)
                };
                app.nav = if app.tasks.is_empty() { Some(0) } else { None };
            }
            _ => {}
        }
        let crate::model::App {
            workspaces, tasks, ..
        } = &mut *app;
        crate::workspace::cleanup_temporary(workspaces, tasks);
    }
    crate::state::save(store);
    refresher.request();
}

pub fn run(
    window: &gtk::ApplicationWindow,
    store: &Store,
    refresher: &Refresher,
    action: WorkspaceAction,
    id: &str,
) {
    match action {
        WorkspaceAction::NewTask => {
            let mut app = store.borrow_mut();
            if let Some(position) = app
                .workspaces
                .iter()
                .position(|workspace| workspace.id == id)
            {
                app.workspace = position + 2;
                app.new_task();
                crate::preview_web_server::clear_stack();
            }
            drop(app);
            refresher.request();
        }
        WorkspaceAction::OpenFolder => {
            let root = {
                let app = store.borrow();
                app.workspaces
                    .iter()
                    .find(|workspace| workspace.id == id)
                    .map(|workspace| workspace.root.clone())
            };
            if let Some(root) = root {
                #[cfg(target_os = "macos")]
                let _ = std::process::Command::new("open").arg(&root).spawn();
                #[cfg(not(target_os = "macos"))]
                let _ = std::process::Command::new("xdg-open").arg(&root).spawn();
            }
        }
        WorkspaceAction::Rename => rename(window, store, refresher, id),
        WorkspaceAction::Delete => {
            delete(window, store, refresher, id);
        }
    }
}

fn rename(window: &gtk::ApplicationWindow, store: &Store, refresher: &Refresher, id: &str) {
    let Some((current, temporary)) = ({
        let app = store.borrow();
        app.workspaces
            .iter()
            .find(|workspace| workspace.id == id)
            .map(|workspace| {
                (
                    workspace.name.clone(),
                    workspace.state == WorkspaceState::Temporary,
                )
            })
    }) else {
        return;
    };
    let title = "Rename workspace";
    let dialog = gtk::Dialog::with_buttons(
        Some(title),
        Some(window),
        gtk::DialogFlags::MODAL | gtk::DialogFlags::DESTROY_WITH_PARENT,
        &[
            ("Cancel", gtk::ResponseType::Cancel),
            ("Save", gtk::ResponseType::Accept),
        ],
    );
    dialog.set_default_response(gtk::ResponseType::Accept);
    let entry = gtk::Entry::new();
    entry.set_text(&current);
    entry.set_activates_default(true);
    entry.set_margin_top(12);
    entry.set_margin_bottom(12);
    entry.set_margin_start(12);
    entry.set_margin_end(12);
    dialog.content_area().pack_start(&entry, false, false, 0);
    dialog.show_all();
    let response = dialog.run();
    let name = entry.text().to_string();
    dialog.close();
    if response != gtk::ResponseType::Accept {
        return;
    }
    let name = name.trim();
    if name.is_empty() {
        return;
    }
    let mut app = store.borrow_mut();
    if let Some(workspace) = app
        .workspaces
        .iter_mut()
        .find(|workspace| workspace.id == id)
    {
        workspace.name = name.to_string();
        workspace.updated_at = now();
        // Renaming an explicit workspace makes it durable (WorkBuddy has no
        // separate Keep action).
        if temporary {
            workspace.state = WorkspaceState::Kept;
        }
    }
    drop(app);
    crate::state::save(store);
    refresher.request();
}

fn delete(window: &gtk::ApplicationWindow, store: &Store, refresher: &Refresher, id: &str) {
    let Some(name) = ({
        let app = store.borrow();
        app.workspaces
            .iter()
            .find(|workspace| workspace.id == id)
            .map(crate::workspace::display_name)
    }) else {
        return;
    };
    let dialog = gtk::MessageDialog::new(
        Some(window),
        gtk::DialogFlags::MODAL | gtk::DialogFlags::DESTROY_WITH_PARENT,
        gtk::MessageType::Warning,
        gtk::ButtonsType::None,
        &format!(
            "Delete workspace “{name}”?\n\nIts tasks stay, but become unassigned. The workspace directory is removed."
        ),
    );
    dialog.add_button("Cancel", gtk::ResponseType::Cancel);
    dialog.add_button("Delete", gtk::ResponseType::Accept);
    dialog.set_default_response(gtk::ResponseType::Cancel);
    dialog.show_all();
    let response = dialog.run();
    dialog.close();
    if response != gtk::ResponseType::Accept {
        return;
    }

    let root = {
        let mut app = store.borrow_mut();
        let Some(position) = app
            .workspaces
            .iter()
            .position(|workspace| workspace.id == id)
        else {
            return;
        };
        let workspace = app.workspaces.remove(position);
        for task in &mut app.tasks {
            if task.workspace_id.as_deref() == Some(id) {
                task.workspace_id = None;
            }
        }
        // Keep the picker on Auto after its selected workspace disappears.
        app.workspace = 0;
        workspace.root
    };
    crate::workspace::remove_root(&root);
    crate::state::save(store);
    refresher.request();
}

fn now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|time| time.as_secs())
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use eb_plugin_acp_agent::{AcpAgent, AcpConfig, TailPolicy};
    use std::path::{Path, PathBuf};
    use std::sync::Arc;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn python_available() -> bool {
        std::process::Command::new("python3")
            .arg("--version")
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
            .map(|status| status.success())
            .unwrap_or(false)
    }

    fn temp_workspace(label: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "eb-workspace-{label}-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn fixture_agent(scenario: &str, extra_env: Vec<(String, String)>) -> Arc<AcpAgent> {
        let fixture = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../plugins/eb-plugin-acp-agent/tests/fixtures/fake_acp.py");
        let mut env = vec![("FAKE_ACP_SCENARIO".to_string(), scenario.to_string())];
        env.extend(extra_env);
        Arc::new(AcpAgent::new(AcpConfig {
            program: "python3".to_string(),
            args: vec![fixture.to_string_lossy().to_string()],
            cwd: std::env::temp_dir(),
            auto_approve: false,
            name: "test".to_string(),
            debug: false,
            env,
            auth_method: None,
            tail: TailPolicy::default(),
            log: None,
        }))
    }

    fn has_truncation_marker(events: &[eb_api::AgentEvent]) -> bool {
        events.iter().any(|event| match event {
            eb_api::AgentEvent::Replay { event } => matches!(
                event.as_ref(),
                eb_api::AgentEvent::Block {
                    block: Block::Text(text)
                } if text.contains("已截断")
            ),
            _ => false,
        })
    }

    #[test]
    fn long_replay_is_truncated_with_an_explicit_marker() {
        if !python_available() {
            eprintln!("skipping workspace replay test: python3 not available");
            return;
        }
        let dir = temp_workspace("long-replay");
        let agent = fixture_agent(
            "long_replay",
            vec![("FAKE_ACP_LONG_COUNT".to_string(), "12000".to_string())],
        );
        let events = collect_loaded_events(agent, "sess_long", &dir).expect("load");
        let replayed = events
            .iter()
            .filter(|event| matches!(event, eb_api::AgentEvent::Replay { .. }))
            .count();
        assert!(
            replayed <= MAX_REPLAY_EVENTS + 1,
            "replay materialised {replayed} events past the bound {MAX_REPLAY_EVENTS}"
        );
        assert!(has_truncation_marker(&events), "truncation marker missing");
        assert!(
            events.iter().any(|event| matches!(
                event,
                eb_api::AgentEvent::Replay { event }
                    if matches!(event.as_ref(), eb_api::AgentEvent::Delta { text } if text == "LONG_START ")
            )),
            "the retained prefix should still contain the start of history"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn replay_collector_enforces_its_byte_budget() {
        let mut collector = ReplayCollector::new();
        let chunk = "a".repeat(MAX_REPLAY_BYTES / 2);
        for _ in 0..3 {
            collector.push(eb_api::AgentEvent::Replay {
                event: Box::new(eb_api::AgentEvent::Delta { text: chunk.clone() }),
            });
        }
        let events = collector.finish();
        assert!(events.len() <= 3, "byte budget did not stop the collector");
        assert!(has_truncation_marker(&events), "byte-limit marker missing");
    }
}
