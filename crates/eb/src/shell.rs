//! Assembly: the three panes, the state -> widget refresh, and the signal wiring.
//!
//! Two rules shape this module:
//!
//!   1. **Widgets never read state directly.** Every handler mutates [`App`]
//!      through a small closure and then asks for a repaint, and
//!      [`Views::refresh`] is the only place that reads state back out. One
//!      direction of data flow means there is exactly one place to look when a
//!      control shows the wrong thing.
//!   2. **Repaints are deferred to an idle callback.** A refresh rebuilds
//!      regions, so a handler that rebuilt the region containing its own button
//!      would destroy the widget mid-signal. Deferring also coalesces a burst of
//!      changes into a single repaint.

use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use gtk::prelude::*;

use crate::agent::Runner;
use crate::composer::{self, Composer, Picker, Variant};
use crate::conversation::{self, Conversation};
use crate::detail::{self, Detail};
use crate::model::{App, PreviewMode, Route, Scene, Store, Turn};
use crate::sidebar::{self, Sidebar, TaskRow};
use crate::spec;
use crate::welcome::{self, Welcome};
use crate::widgets::*;
use eb_api::contrib::{Contribs, LayoutMode, WebAssetBundle, WorkbenchSpec};

/// Widgets worth measuring in the smoke test, addressed by CSS class.
pub type Probes = Vec<(&'static str, gtk::Widget)>;

fn note(probes: &mut Probes, name: &'static str, widget: &impl WidgetExt) {
    probes.push((name, widget.clone().upcast::<gtk::Widget>()));
}

/// A one-shot indirection to the repaint.
///
/// The widget builders need a "something changed, repaint" callback, but the
/// repaint needs the view tree that those same builders are still producing.
#[derive(Clone)]
pub struct Refresher {
    deferred: Rc<RefCell<Option<Rc<dyn Fn()>>>>,
    immediate: Rc<RefCell<Option<Rc<dyn Fn()>>>>,
    /// Set while a throttled agent refresh is scheduled. Streaming delivers
    /// one event per token, and each refresh tears the conversation down and
    /// rebuilds it; coalescing the burst into one frame-rate rebuild is what
    /// keeps X11 from flickering (Kylin among them).
    pending: Rc<std::cell::Cell<bool>>,
}

impl Refresher {
    pub fn new() -> Refresher {
        Refresher {
            deferred: Rc::new(RefCell::new(None)),
            immediate: Rc::new(RefCell::new(None)),
            pending: Rc::new(std::cell::Cell::new(false)),
        }
    }

    pub fn install(&self, refresh: Rc<dyn Fn()>) {
        *self.deferred.borrow_mut() = Some(refresh);
    }

    /// Install a direct repaint for agent events. UI handlers still use the
    /// deferred path; an agent stream may be the only thing driving a frame
    /// when no input event follows it.
    pub fn install_immediate(&self, refresh: Rc<dyn Fn()>) {
        *self.immediate.borrow_mut() = Some(refresh);
    }

    pub fn request(&self) {
        if let Some(refresh) = self.deferred.borrow().as_ref() {
            refresh();
        }
    }

    pub fn request_now(&self) {
        if std::env::var_os("EB_DEBUG").is_some() {
            eprintln!("refresher: now {:?}", std::thread::current().id());
        }
        if self.pending.replace(true) {
            return; // a rebuild is already scheduled inside this frame window
        }
        let pending = self.pending.clone();
        let immediate = self.immediate.clone();
        let deferred = self.deferred.clone();
        gtk::glib::timeout_add_local_once(std::time::Duration::from_millis(33), move || {
            pending.set(false);
            if let Some(refresh) = immediate.borrow().as_ref() {
                refresh();
            } else if let Some(refresh) = deferred.borrow().as_ref() {
                refresh();
            }
        });
    }
}

pub struct Views {
    pub window: gtk::ApplicationWindow,
    /// sidebar | conversation
    pub inner: gtk::Paned,
    /// (sidebar + conversation) | artifact panel
    pub outer: gtk::Paned,
    pub sidebar: Sidebar,
    pub stack: gtk::Stack,
    pub welcome: Welcome,
    pub conversation: Conversation,
    pub detail: Detail,
    pub unbuilt_root: gtk::Box,
    pub unbuilt_title: gtk::Label,
    unbuilt_note: gtk::Label,
    unbuilt_info: gtk::Box,
    unbuilt_body: gtk::Box,
    /// Plugin workbenches by `WorkbenchSpec::id`. Live: a plugin discovered by a
    /// mid-run rescan gains its pane here, and a disabled or unloaded one loses
    /// it, with no restart (spec §2.7).
    workbenches: RefCell<HashMap<String, Rc<WorkbenchPane>>>,
    /// The specs, kept for `layout_mode` / `allow_chat_drawer` lookups.
    workbench_specs: RefCell<HashMap<String, WorkbenchSpec>>,
    /// Nav dispatch, read when a row is clicked rather than captured at build:
    /// index -> (route name, whether the route is a live workbench). A row only
    /// ever appends, so an index stays valid for the session.
    nav_slots: Rc<RefCell<Vec<NavSlot>>>,
    /// The nav action, so a row mounted at runtime dispatches like a built-in.
    nav_action: Rc<dyn Fn(usize)>,
    /// The ids that currently have a pane, shared with the `eb-action` router so
    /// a page can open a surface that appeared after startup.
    workbench_id_set: Rc<RefCell<std::collections::HashSet<String>>>,
    /// One leaked route name per plugin id, so remounting does not leak again.
    surface_routes: RefCell<HashMap<String, &'static str>>,
    /// The last loader surface set `reconcile_plugins` acted on.
    plugin_surfaces: RefCell<String>,
    /// The "show sidebar" action every pane's reveal button shares.
    reveal_action: Rc<dyn Fn()>,
    /// Whether the chat drawer is slid out over the active workbench.
    chat_drawer: Rc<Cell<bool>>,
    /// Which workbench id's drawer currently parents `conversation.root`.
    drawer_owner: RefCell<Option<String>>,
    /// The workbench surface currently presented, if any.
    presented_workbench: RefCell<Option<String>>,
    pub welcome_composer: Rc<Composer>,
    pub chat_composer: Rc<Composer>,
    /// Every "show sidebar" button: one per visible route's topbar, since only
    /// the visible route's button can be clicked. Live, because a workbench
    /// mounted at runtime adds one and unmounting it takes the button away.
    pub reveals: RefCell<Vec<gtk::Button>>,
    /// Owns the in-flight agent turn and its event drain loop.
    pub agent: Rc<Runner>,
    /// The last V3 export's per-item account, with the task it belongs to.
    /// The delivery page paints it; switching tasks drops it.
    delivery_report: Rc<RefCell<Option<(usize, eb_api::delivery::ExportReport)>>>,
    refresher: Refresher,
    /// Sidebar row click: show that task's conversation. Public so the switch
    /// harness can drive the same path a click does.
    pub open_task: Rc<dyn Fn(usize)>,
    /// The topbar right-panel toggle, reused by the ⇧⌘B accelerator.
    toggle_artifact: Rc<dyn Fn()>,
    /// A sidebar section header was clicked.
    section_toggle: Rc<dyn Fn(usize)>,
    /// A workspace row's folder icon was clicked: fold or unfold that
    /// workspace's task group.
    workspace_fold_toggle: Rc<dyn Fn(String)>,
    workspace_action: Rc<dyn Fn(crate::sidebar::WorkspaceAction, String)>,
    new_workspace: Rc<dyn Fn()>,
    task_action: Rc<dyn Fn(crate::sidebar::TaskAction, usize)>,
    /// The last `(sidebar_visible, artifact_open, artifact_maximised,
    /// window_width, artifact_min_width)` tuple that positioned the panes.
    /// Tracking it keeps a repaint from undoing a sash the user dragged.
    laid_out: Cell<Option<(bool, bool, bool, i32, i32)>>,
    /// The sash position the layout pins while the panel is maximised. GTK
    /// would otherwise let a drag reopen a gap over the hidden conversation.
    sash_pin: Cell<Option<i32>>,
    /// Guards the layout's own `set_position` and the drag listener.
    positioning: Cell<bool>,
    /// Always-mapped window-level anchor for permission popovers when the
    /// conversation (and the composer anchor inside it) is hidden.
    pub permission_anchor: gtk::EventBox,
    /// Window-level overlay that hosts the always-mapped anchor and, while
    /// the panel is maximised, a visible copy of the pending permission card.
    permission_overlay: gtk::Overlay,
    /// The overlay card currently mounted, keyed by title like the in-transcript
    /// card so a repaint does not rebuild it and drop button press state.
    permission_overlay_card: RefCell<Option<(String, gtk::Box)>>,
    /// Delivers an inline permission decision to the waiting worker and
    /// schedules a repaint. Shared by the transcript card and its overlay copy.
    resolve_permission: Rc<dyn Fn(eb_api::PermissionDecision)>,
}

/// A pane for a nav row whose screen has not been built.
struct Unbuilt {
    root: gtk::Box,
    title: gtk::Label,
    note: gtk::Label,
    info: gtk::Box,
    body: gtk::Box,
    reveal: gtk::Button,
}

/// What a sidebar nav row dispatches to. Kept in a live table because a plugin
/// can gain or lose its surface while the host runs; the row's index into that
/// table is the argument the nav action takes.
#[derive(Clone, Copy)]
struct NavSlot {
    /// `NavRow::unbuilt_route`: a built-in screen name, or a plugin id.
    route: &'static str,
    /// Whether this row opens a plugin web surface rather than the placeholder.
    workbench: bool,
}

/// A plugin-declared workbench: a topbar plus the web surface, with an
/// optional right-hand slot that hosts the conversation view as a drawer.
/// The surface widget itself is platform-specific (WKWebView overlay,
/// WebView2 child, or the XEmbed socket); `surface` is the GTK widget the
/// host aligns to.
struct WorkbenchPane {
    root: gtk::Box,
    surface: gtk::Widget,
    drawer: gtk::Box,
    chat_toggle: Option<gtk::Button>,
    reveal: gtk::Button,
}

/// Record a Read click. Native and sticky-native write `tool_preview`.
/// WebView registers the file on the shared preview session and does not
/// read the bytes on this thread. A failed bind or register reads once for
/// the native fallback.
pub(crate) fn store_tool_read(
    app: &mut App,
    task: usize,
    path: &std::path::Path,
    name: String,
    text: &crate::preview_web_server::PreviewText,
) {
    match app.preview_mode {
        PreviewMode::WebView => store_webview_read(app, task, path, name, Some(text)),
        PreviewMode::Native | PreviewMode::StickyNative => {
            remember_native_preview(app, task, name, text);
            app.artifact_dismissed = false;
            app.detail_visible = true;
        }
    }
}

/// WebView Read. `prepared` is only the fallback text. The success path
/// registers and returns; the server thread reads the file.
fn store_webview_read(
    app: &mut App,
    task: usize,
    path: &std::path::Path,
    name: String,
    prepared: Option<&crate::preview_web_server::PreviewText>,
) {
    let registered = crate::preview_web_server::with_shared(|web| web.register(path));
    let registered_ok = matches!(registered, Some(Ok(_)))
        && crate::preview_web_server::session_view_shared().is_some();
    if !registered_ok {
        let fallback = match prepared {
            Some(text) => text.clone(),
            None => match crate::preview_web_server::read_preview(
                path,
                crate::preview_web_server::PREVIEW_CAP,
            ) {
                Ok(text) => text,
                Err(crate::preview_web_server::ReadPreviewError::NotUtf8) => {
                    eprintln!(
                        "[evobuddy] tool row: {} is not UTF-8 text",
                        path.display()
                    );
                    return;
                }
                Err(crate::preview_web_server::ReadPreviewError::Io(error)) => {
                    eprintln!(
                        "[evobuddy] tool row: cannot read {}: {error}",
                        path.display()
                    );
                    return;
                }
            },
        };
        remember_native_preview(app, task, name, &fallback);
        let reason = if matches!(registered, Some(Ok(_))) {
            "preview session was unavailable; showing the native view"
        } else {
            "preview server did not register the file; showing the native view"
        };
        crate::preview_host::fall_back_to_native(app, reason);
    }
    app.artifact_dismissed = false;
    app.detail_visible = true;
}

fn remember_native_preview(
    app: &mut App,
    task: usize,
    name: String,
    text: &crate::preview_web_server::PreviewText,
) {
    app.tool_preview = Some(crate::model::Artifact {
        name,
        code: crate::preview_host::native_preview_code(text.as_str(), text.truncated),
    });
    app.tool_preview_task = Some(task);
}

pub(crate) fn detail_should_open(
    detail_visible: bool,
    has_artifact: bool,
    mode: PreviewMode,
    on_task: bool,
    session_has_docs: bool,
    tool_preview_for_task: bool,
    has_files: bool,
) -> bool {
    detail_visible
        && (has_artifact
            || has_files
            || match mode {
                PreviewMode::WebView => on_task && session_has_docs,
                PreviewMode::Native | PreviewMode::StickyNative => tool_preview_for_task,
            })
}

/// Whether the preview session still holds documents — the web view's own
/// content, which a collapse leaves alone like every other panel content.
pub(crate) fn session_has_docs() -> bool {
    crate::preview_web_server::session_view_shared().is_some_and(|view| !view.docs.is_empty())
}

/// Whether the panel has anything to show for the open task: the paint's open
/// predicate with the visibility flag forced on. A reopen claims the panel
/// only when there is content behind it, so a task with nothing to show stays
/// a no-op.
pub(crate) fn detail_has_content(app: &App) -> bool {
    let current_task = match &app.route {
        Route::Task(index) => Some(*index),
        _ => None,
    };
    let has_artifact = current_task
        .and_then(|index| app.tasks.get(index))
        .is_some_and(|task| task.artifact.is_some());
    let has_files = current_task.is_some_and(|index| {
        !app.artifact_file_rows(index).is_empty()
            || app.tasks
                .get(index)
                .is_some_and(|task| task.reading.is_some())
    });
    let tool_preview_for_task = app.tool_preview.is_some() && app.tool_preview_task == current_task;
    detail_should_open(
        true,
        has_artifact,
        app.preview_mode,
        current_task.is_some(),
        session_has_docs(),
        tool_preview_for_task,
        has_files,
    )
}

/// Collapse the panel. Only visibility changes: the reading snapshot, the Read
/// preview and the session's documents are what the user collapsed on, and V1
/// keeps them for the reopen (issue #54). `detail_visible` is what holds the
/// panel shut — the open predicate requires it — so retained content cannot
/// resurface the panel on its own.
pub(crate) fn collapse_detail(app: &mut App) {
    app.detail_visible = false;
    // Stay closed for this task even when further files arrive.
    app.artifact_dismissed = true;
}

/// Reopen the panel on the page it was collapsed on. Nothing else is reset:
/// the page, the preview and the session's documents are the panel's own
/// state, and a reopen is not a request to look at the written files. Only
/// visibility comes back, and only when there is something behind it.
pub(crate) fn reopen_detail(app: &mut App) {
    app.artifact_dismissed = false;
    app.detail_visible = detail_has_content(app);
}

/// Page auto-selection: the files page appears on its own when it is the only
/// content (a task that only reported files), and drops back when the registry
/// empties. An explicit toggle is not second-guessed while real content exists
/// for the other page. A collapsed panel is never re-routed — the page it was
/// collapsed on is the page the reopen restores (issue #54 V1).
pub(crate) fn auto_page(
    current: detail::PanelPage,
    open: bool,
    has_files: bool,
    has_artifact: bool,
    has_preview: bool,
    show_webview: bool,
) -> Option<detail::PanelPage> {
    if !open {
        return None;
    }
    if matches!(
        current,
        detail::PanelPage::Files | detail::PanelPage::Delivery
    ) && !has_files
    {
        return Some(detail::PanelPage::Artifacts);
    }
    if current == detail::PanelPage::Artifacts
        && has_files
        && !has_artifact
        && !has_preview
        && !show_webview
    {
        return Some(detail::PanelPage::Files);
    }
    None
}

/// `EB_PREVIEW=native` forces the text view on every platform.
///
/// Unset, macOS uses the embedded WKWebView, Windows uses WebView2 when the
/// runtime is present, and Linux uses the system WebKitGTK 2.28 helper.
/// A failure on Linux or Windows sticks to the text view until exit.
/// `EB_PREVIEW=webview` selects that same default explicitly.
pub(crate) fn preview_defaults_to_webview() -> bool {
    webview_default_for(
        cfg!(any(target_os = "macos", target_os = "windows", target_os = "linux")),
        std::env::var("EB_PREVIEW").ok().as_deref(),
    )
}

pub(crate) fn webview_default_for(host_landed: bool, eb_preview: Option<&str>) -> bool {
    crate::preview_optin::webview_default_for(host_landed, eb_preview)
}

thread_local! {
    static PREVIEW_APPLY: RefCell<Option<Rc<dyn Fn()>>> = const { RefCell::new(None) };
    static DRAFT_APPLY: RefCell<Option<Rc<dyn Fn()>>> = const { RefCell::new(None) };
    static NAV_APPLY: RefCell<Option<Rc<dyn Fn()>>> = const { RefCell::new(None) };
}

/// Workbench `draft_chat_prompt` actions (bridge `/action` and backend
/// `host.action`) land in `plugin_web_server`'s draft queue on an HTTP or
/// plugin thread. The notifier below hops to the main context, where the
/// apply drains the queue into the chat composer — draft only, never sent.
fn install_draft_bridge(chat_composer: Rc<Composer>, refresher: Refresher) {
    DRAFT_APPLY.with(|slot| {
        *slot.borrow_mut() = Some(Rc::new(move || {
            let drafts = crate::plugin_web_server::take_pending_drafts();
            if !drafts.is_empty() {
                chat_composer.fill(&drafts.join("\n"));
            }
            // A workbench-initiated draft also reveals the chat drawer (§3.4:
            // switch drawer + prefill, still user-confirmed before send).
            // Runs on the main thread inside the idle hop.
            refresher.request();
        }));
    });
    static WAKE: AtomicBool = AtomicBool::new(false);
    crate::plugin_web_server::set_draft_notifier(Arc::new(|| {
        if WAKE.swap(true, Ordering::AcqRel) {
            return;
        }
        gtk::glib::idle_add_once(|| {
            WAKE.store(false, Ordering::Release);
            DRAFT_APPLY.with(|slot| {
                if let Some(apply) = slot.borrow().as_ref().cloned() {
                    apply();
                }
            });
        });
    }));
}

/// Percent-decode one query component (`%XX` and `+` → space).
fn pct_decode(input: &str) -> String {
    fn hex_val(byte: u8) -> Option<u8> {
        match byte {
            b'0'..=b'9' => Some(byte - b'0'),
            b'a'..=b'f' => Some(byte - b'a' + 10),
            b'A'..=b'F' => Some(byte - b'A' + 10),
            _ => None,
        }
    }
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'%' if i + 2 < bytes.len() => {
                if let (Some(high), Some(low)) = (hex_val(bytes[i + 1]), hex_val(bytes[i + 2])) {
                    out.push(high * 16 + low);
                    i += 3;
                    continue;
                }
                out.push(bytes[i]);
                i += 1;
            }
            b'+' => {
                out.push(b' ');
                i += 1;
            }
            byte => {
                out.push(byte);
                i += 1;
            }
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// Parse `eb-action://workbench/<id>?<query>` into `(id, params)`. Query
/// pairs become a JSON object of decoded strings; anything outside the
/// workbench grammar returns `None`.
fn parse_eb_action_uri(uri: &str) -> Option<(String, serde_json::Value)> {
    let rest = uri.strip_prefix("eb-action://workbench/")?;
    let (id, query) = match rest.split_once('?') {
        Some((id, query)) => (id, Some(query)),
        None => (rest, None),
    };
    if id.is_empty() || id.contains('/') || id.contains('?') {
        return None;
    }
    let mut params = serde_json::Map::new();
    if let Some(query) = query {
        for pair in query.split('&') {
            if pair.is_empty() {
                continue;
            }
            let (key, value) = pair.split_once('=').unwrap_or((pair, ""));
            params.insert(pct_decode(key), serde_json::Value::String(pct_decode(value)));
        }
    }
    Some((id.to_string(), serde_json::Value::Object(params)))
}

/// Route one parsed `eb-action:` URI: switch to the target workbench and
/// deliver the query params to its page as a `host.context_open` SSE event.
/// Returns whether the URI named a registered workbench.
fn route_eb_action_uri(
    app: &mut eb_api::model::App,
    workbench_ids: &RefCell<std::collections::HashSet<String>>,
    uri: &str,
) -> bool {
    let Some((id, params)) = parse_eb_action_uri(uri) else {
        return false;
    };
    if !workbench_ids.borrow().contains(&id) {
        return false;
    }
    app.route = Route::Workbench(id.clone());
    crate::plugin_web_server::emit(&id, "host.context_open", params);
    true
}

/// `eb-action:` URIs queued by plugin pages (`/action open_eb_action`) hop to
/// the main loop here, where the route switch and the `host.context_open`
/// emit happen on the GTK thread.
fn install_nav_bridge(
    store: Store,
    refresher: Refresher,
    workbench_ids: Rc<RefCell<std::collections::HashSet<String>>>,
) {
    NAV_APPLY.with(|slot| {
        *slot.borrow_mut() = Some(Rc::new(move || {
            let uris = crate::plugin_web_server::take_pending_nav_uris();
            if uris.is_empty() {
                return;
            }
            let mut app = store.borrow_mut();
            for uri in &uris {
                route_eb_action_uri(&mut app, &workbench_ids, uri);
            }
            drop(app);
            refresher.request();
        }));
    });
    static WAKE: AtomicBool = AtomicBool::new(false);
    crate::plugin_web_server::set_nav_notifier(Arc::new(|| {
        if WAKE.swap(true, Ordering::AcqRel) {
            return;
        }
        gtk::glib::idle_add_once(|| {
            WAKE.store(false, Ordering::Release);
            NAV_APPLY.with(|slot| {
                if let Some(apply) = slot.borrow().as_ref().cloned() {
                    apply();
                }
            });
        });
    }));
}

fn install_preview_bridge(store: Store, refresher: Refresher) {
    PREVIEW_APPLY.with(|slot| {
        *slot.borrow_mut() = Some(Rc::new(move || apply_preview_events(&store, &refresher)));
    });
    // `idle_add_local_once` panics off the main thread. The server thread
    // schedules `idle_add_once` instead. The flag is cleared before the apply
    // so a notify that arrives during the apply schedules another wake.
    static WAKE: AtomicBool = AtomicBool::new(false);
    crate::preview_web_server::set_shared_notifier(Arc::new(|| {
        if WAKE.swap(true, Ordering::AcqRel) {
            return;
        }
        gtk::glib::idle_add_once(|| {
            WAKE.store(false, Ordering::Release);
            PREVIEW_APPLY.with(|slot| {
                if let Some(apply) = slot.borrow().as_ref().cloned() {
                    apply();
                }
            });
        });
    }));
}

fn apply_preview_events(store: &Store, refresher: &Refresher) {
    let Some(events) = crate::preview_web_server::with_shared(|web| web.drain_events()) else {
        return;
    };
    let view = crate::preview_web_server::session_view_shared();
    {
        let mut app = store.borrow_mut();
        for event in &events {
            match event {
                crate::preview_web_server::PreviewEvent::Close => {
                    app.tool_preview = None;
                    app.tool_preview_task = None;
                    app.artifact_dismissed = true;
                    app.detail_visible = false;
                }
                crate::preview_web_server::PreviewEvent::CloseTab { .. }
                    if view.as_ref().is_none_or(|view| view.docs.is_empty()) =>
                {
                    app.detail_visible = false;
                }
                crate::preview_web_server::PreviewEvent::Error { message } => {
                    crate::preview_host::fall_back_to_native(
                        &mut app,
                        &format!("preview page error: {message}"),
                    );
                }
                crate::preview_web_server::PreviewEvent::Ready
                | crate::preview_web_server::PreviewEvent::SelectTab { .. }
                | crate::preview_web_server::PreviewEvent::CloseTab { .. } => {}
            }
        }
    }
    if let Some(settings) = gtk::Settings::default() {
        crate::preview_web_server::set_theme_dark_shared(
            settings.is_gtk_application_prefer_dark_theme(),
        );
    }
    refresher.request();
}

/// One shot for the process. The clock starts when the panel is shown, not
/// on the first `/preview`. Fifteen seconds leaves room for a cold WebView2
/// process before the page posts `ready`. A miss stays on the text view.
fn arm_ready_timeout(store: Store, refresher: Refresher) {
    static ARMED: AtomicBool = AtomicBool::new(false);
    if ARMED.swap(true, Ordering::AcqRel) {
        return;
    }
    if crate::preview_web_server::session_view_shared().is_some_and(|view| view.ready) {
        return;
    }
    gtk::glib::timeout_add_local_once(std::time::Duration::from_secs(15), move || {
        if crate::preview_web_server::session_view_shared().is_some_and(|view| view.ready) {
            return;
        }
        let mut app = store.borrow_mut();
        if app.preview_mode != PreviewMode::WebView
            || !crate::preview_web_server::session_view_shared()
                .is_some_and(|view| !view.docs.is_empty())
        {
            return;
        }
        crate::preview_host::fall_back_to_native(
            &mut app,
            "preview page was not ready after 15s; showing the native view",
        );
        drop(app);
        refresher.request();
    });
}

pub fn build(
    application: &gtk::Application,
    store: &Store,
    contribs: &Contribs,
    bridge: crate::kernel_bridge::KernelBridge,
) -> (Views, Probes) {
    if preview_defaults_to_webview() {
        store.borrow_mut().preview_mode = PreviewMode::WebView;
    }
    let refresher = Refresher::new();
    if store.borrow().preview_mode == PreviewMode::WebView {
        install_preview_bridge(store.clone(), refresher.clone());
        let store_for_fallback = store.clone();
        let refresher_for_fallback = refresher.clone();
        crate::preview_host::set_late_fallback(Rc::new(move || {
            let Some(reason) = crate::preview_host::take_fallback() else {
                return;
            };
            {
                let mut app = store_for_fallback.borrow_mut();
                if app.preview_mode != PreviewMode::WebView {
                    return;
                }
                crate::preview_host::fall_back_to_native(&mut app, &reason);
            }
            refresher_for_fallback.request();
        }));
    }
    let app = store.borrow();
    let mut probes = Probes::new();

    let window = gtk::ApplicationWindow::new(application);
    window.set_title(spec::APP_NAME);
    fit_to_workarea(&window);
    window.set_size_request(640, 480);
    class(&window, "eb-window");

    // ---- actions --------------------------------------------------------
    // The nav rows come from the nav plugin, and a plugin mounted later appends
    // to the same table. The handler reads it on click rather than capturing a
    // snapshot, which is what lets a row discovered mid-run route anywhere.
    let live_ids: std::collections::HashSet<String> =
        contribs.workbenches.iter().map(|spec| spec.id.clone()).collect();
    let workbench_id_set: Rc<RefCell<std::collections::HashSet<String>>> =
        Rc::new(RefCell::new(live_ids));
    let nav_slots: Rc<RefCell<Vec<NavSlot>>> = Rc::new(RefCell::new(
        contribs
            .nav
            .iter()
            .map(|row| NavSlot {
                route: row.unbuilt_route,
                workbench: workbench_id_set.borrow().contains(row.unbuilt_route),
            })
            .collect(),
    ));
    let nav = {
        let slots = nav_slots.clone();
        act1(store, &refresher, move |app, index: usize| {
            let slot = slots.borrow().get(index).copied();
            let Some(NavSlot { route, workbench }) = slot else {
                return;
            };
            app.select_nav(index, route);
            // A nav row backed by a mounted workbench spec routes to the web
            // surface, not the "not built" pane. `warm` is a no-op for
            // built-in plugins.
            if workbench {
                app.route = Route::Workbench(route.to_string());
                eb_plugin_ext_loader::warm(route);
            }
            if index == 0 {
                crate::preview_web_server::clear_stack();
            }
        })
    };
    let open_task = {
        let store = store.clone();
        let refresher = refresher.clone();
        Rc::new(move |index: usize| {
            let mut app = store.borrow_mut();
            app.open_task(index);
            crate::preview_web_server::clear_stack();
            app.model = crate::router::menu_index(
                app.tasks
                    .get(index)
                    .and_then(|task| task.agent_route.as_deref()),
            );
            drop(app);
            refresher.request();
        }) as Rc<dyn Fn(usize)>
    };
    let scene = act1(store, &refresher, |app, scene: Scene| app.set_scene(scene));
    let agent = Runner::new(store.clone(), refresher.clone(), bridge, window.clone());
    let submit = {
        let agent = agent.clone();
        Rc::new(move |text: String| {
            if std::env::var_os("EB_DEBUG").is_some() {
                eprintln!("submit: {} chars", text.chars().count());
            }
            agent.submit(text)
        })
    };
    let pick = {
        let store = store.clone();
        let refresher = refresher.clone();
        let window = window.clone();
        Rc::new(move |picker: Picker, index: usize| {
            let mut app = store.borrow_mut();
            let mut permission_save_error: Option<String> = None;
            // "+ New Workspace" / "Open Local Folder" run their own dialogs
            // and select the result themselves.
            let workspace_count = app.workspaces.len();
            if picker == Picker::Workspace && index >= workspace_count + 2 {
                drop(app);
                if index == workspace_count + 2 {
                    crate::workspace_ui::prompt_new(&window, &store, &refresher);
                } else {
                    crate::workspace_ui::open_local(&window, &store, &refresher);
                }
                return;
            }
            match picker {
                Picker::Model => {
                    app.model = index;
                    let route = crate::router::route_for_menu(index).map(str::to_string);
                    if let Route::Task(task_index) = app.route {
                        if let Some(task) = app.tasks.get_mut(task_index) {
                            task.agent_route = route;
                        }
                    }
                }
                Picker::Workspace => {
                    app.workspace = index;
                    let task_index = match app.route {
                        Route::Task(index) if app.tasks.get(index).is_some() => Some(index),
                        _ => None,
                    };
                    let target = if index == 0 {
                        // "Auto workspace" only affects the next new task; it
                        // must not silently detach an existing task.
                        None
                    } else if index == 1 {
                        Some(None)
                    } else if index <= app.workspaces.len() + 1 {
                        Some(Some(app.workspaces[index - 2].id.clone()))
                    } else {
                        let title = task_index
                            .and_then(|index| app.tasks.get(index))
                            .map(|task| task.title.clone())
                            .unwrap_or_else(|| "Workspace".into());
                        crate::workspace::create(&title).map(|workspace| {
                            let id = workspace.id.clone();
                            app.workspaces.push(workspace);
                            app.workspace = app.workspaces.len() + 1;
                            Some(id)
                        })
                    };
                    if let (Some(index), Some(workspace_id)) = (task_index, target) {
                        if let Some(task) = app.tasks.get_mut(index) {
                            task.workspace_id = workspace_id;
                            task.updated_at = std::time::SystemTime::now()
                                .duration_since(std::time::UNIX_EPOCH)
                                .map(|time| time.as_secs())
                                .ok();
                        }
                    }
                }
                Picker::Permission => {
                    app.permission = index;
                    if let Err(error) = crate::router::persist_permission_mode(index) {
                        permission_save_error = Some(error);
                    }
                }
                // The add-context menu performs an action; there is nothing to
                // remember between openings.
                Picker::Add => {}
            }
            drop(app);
            if let Some(error) = permission_save_error {
                let dialog = gtk::MessageDialog::new(
                    Some(&window),
                    gtk::DialogFlags::MODAL | gtk::DialogFlags::DESTROY_WITH_PARENT,
                    gtk::MessageType::Error,
                    gtk::ButtonsType::Close,
                    "Could not save the permission mode",
                );
                dialog.set_title("Save failed");
                dialog.format_secondary_text(Some(&error));
                dialog.show_all();
                dialog.present();
            }
            // Unassigning can leave an empty Temporary workspace behind.
            let removed = {
                let mut app = store.borrow_mut();
                let crate::model::App {
                    workspaces, tasks, ..
                } = &mut *app;
                let removed = crate::workspace::cleanup_temporary(workspaces, tasks);
                if removed > 0 && app.workspace > 1 {
                    app.workspace = 0;
                }
                removed
            };
            let _ = removed;
            crate::state::save(&store);
            refresher.request();
        }) as Rc<dyn Fn(Picker, usize)>
    };
    let collapse = act0(store, &refresher, |app| app.sidebar_visible = false);
    let reveal = act0(store, &refresher, |app| app.sidebar_visible = true);
    let maximise = act0(store, &refresher, |app| {
        app.detail_maximised = !app.detail_maximised
    });
    let feedback_root: Rc<RefCell<Option<gtk::Box>>> = Rc::new(RefCell::new(None));
    let feedback_outer: Rc<RefCell<Option<gtk::Paned>>> = Rc::new(RefCell::new(None));
    let hide_detail_base = act0(store, &refresher, collapse_detail);
    let hide_detail: Rc<dyn Fn()> = {
        let base = hide_detail_base.clone();
        let feedback_root = feedback_root.clone();
        let feedback_outer = feedback_outer.clone();
        Rc::new(move || {
            #[cfg(target_os = "macos")]
            {
                crate::theme_view::close_panel();
                crate::theme_view::close_embedded();
            }
            if let Some(root) = feedback_root.borrow().clone() {
                root.set_size_request(-1, -1);
            }
            if let Some(outer) = feedback_outer.borrow().clone() {
                outer.set_position(spec::WINDOW_WIDTH);
            }
            base();
        })
    };
    // A tab's `×` drops that one file from the task's strip. Closing the last
    // tab hides the panel (without the header close's permanent-dismiss flag,
    // so the next written file still opens it); the reopen affordance covers
    // the rest.
    let close_tab: Rc<dyn Fn(usize)> = act1(store, &refresher, |app, index| {
        let Route::Task(task) = app.route.clone() else {
            return;
        };
        let Some(entry) = app.tasks.get_mut(task) else {
            return;
        };
        if index >= entry.artifacts.len() {
            return;
        }
        entry.artifacts.remove(index);
        entry.artifact = entry.artifacts.last().cloned();
        let empty = entry.artifacts.is_empty();
        if empty {
            app.detail_visible = false;
        }
    });
    let filter_state: Rc<dyn Fn() -> (usize, usize)> = {
        let store = store.clone();
        Rc::new(move || {
            let app = store.borrow();
            (app.filter_status, app.filter_time)
        })
    };
    let filter_select: Rc<dyn Fn(usize, usize)> = {
        let store = store.clone();
        let refresher = refresher.clone();
        Rc::new(move |kind, index| {
            {
                let mut app = store.borrow_mut();
                match kind {
                    0 => app.filter_status = index,
                    _ => app.filter_time = index,
                }
            }
            refresher.request();
        })
    };
    let filter_reset: Rc<dyn Fn()> = {
        let store = store.clone();
        let refresher = refresher.clone();
        Rc::new(move || {
            {
                let mut app = store.borrow_mut();
                app.filter_status = 0;
                app.filter_time = 0;
            }
            refresher.request();
        })
    };
    /// The WorkBuddy-style global search popover: an entry, All / Tasks /
    /// Spaces / Artifacts / Library tabs, live results, and the keyboard
    /// hints footer.
    let global_search: Rc<dyn Fn(&gtk::Button)> = {
        let store = store.clone();
        let open_task = open_task.clone();
        let refresher = std::rc::Rc::new(refresher.clone());
        Rc::new(move |anchor: &gtk::Button| {
            let popover = gtk::Popover::new(Some(anchor));
            popover.set_position(gtk::PositionType::Bottom);
            crate::widgets::class(&popover, "eb-menu");
            let column = gtk::Box::new(gtk::Orientation::Vertical, 0);
            crate::widgets::class(&column, "eb-menu-body");
            column.set_size_request(520, -1);

            // GtkSearchEntry paints `edit-find-symbolic`, then
            // `edit-clear-symbolic` once the field has text. The bare Debian 10
            // bundle ships neither icon. GTK falls back to its built-in
            // missing-image PNG, fails to decode that too, and aborts in
            // `gtk_icon_helper`. A plain entry never asks the icon theme; our
            // own pixbufs are optional and simply omitted when they do not decode.
            let entry = gtk::Entry::new();
            entry.set_placeholder_text(Some("Search"));
            entry.set_margin_top(10);
            entry.set_margin_start(12);
            entry.set_margin_end(12);
            let entry_icon =
                |name: &str| crate::icons::image(name, 16).and_then(|widget| widget.pixbuf());
            let clear_icon = entry_icon("close");
            if let Some(icon) = entry_icon("search") {
                entry.set_icon_from_pixbuf(gtk::EntryIconPosition::Primary, Some(&icon));
            }
            entry.connect_icon_press(|entry, position, _| {
                if position == gtk::EntryIconPosition::Secondary {
                    entry.set_text("");
                }
            });
            column.pack_start(&entry, false, false, 0);

            let tab_state: Rc<Cell<usize>> = Rc::new(Cell::new(0));
            let tabs = gtk::Box::new(gtk::Orientation::Horizontal, 4);
            crate::widgets::class(&tabs, "eb-search-tabs");
            for (index, label) in ["All", "Tasks", "Spaces", "Artifacts", "Library"]
                .iter()
                .enumerate()
            {
                let tab = flat_button("eb-menu-item");
                tab.add(&text(label, "eb-menu-item-label"));
                let tab_state = tab_state.clone();
                let label = (*label).to_string();
                tab.connect_clicked(move |_| {
                    // Tab order mirrors the labels above.
                    let index = match label.as_str() {
                        "All" => 0,
                        "Tasks" => 1,
                        "Spaces" => 2,
                        "Artifacts" => 3,
                        _ => 4,
                    };
                    tab_state.set(index);
                });
                tabs.pack_start(&tab, false, false, 0);
            }
            tabs.set_margin_top(8);
            tabs.set_margin_start(12);
            tabs.set_margin_end(12);
            column.pack_start(&tabs, false, false, 0);

            let results = gtk::Box::new(gtk::Orientation::Vertical, 0);
            crate::widgets::class(&results, "eb-search-results");
            column.pack_start(&results, false, false, 0);

            let hints = text("↑↓ Navigate   ↵ Open   ESC Close", "eb-search-hints");
            hints.set_halign(gtk::Align::Center);
            hints.set_margin_top(8);
            hints.set_margin_bottom(8);
            column.pack_start(&hints, false, false, 0);

            let rebuild: Rc<dyn Fn()> = {
                let store = store.clone();
                let entry = entry.clone();
                let tab_state = tab_state.clone();
                let results = results.clone();
                let open_task = open_task.clone();
                let refresher = refresher.clone();
                Rc::new(move || {
                    for child in results.children() {
                        results.remove(&child);
                    }
                    let query = entry.text().to_lowercase();
                    let tab = tab_state.get();
                    let app = store.borrow();
                    let matches =
                        |text: &str| !query.is_empty() && text.to_lowercase().contains(&query);
                    let turn_text = |turn: &eb_api::model::Turn| match turn {
                        eb_api::model::Turn::User { text, .. } => text.clone(),
                        eb_api::model::Turn::Agent { blocks, .. } => blocks
                            .iter()
                            .filter_map(|block| match block {
                                eb_api::model::Block::Text(text) => Some(text.clone()),
                                _ => None,
                            })
                            .collect::<Vec<_>>()
                            .join("\n"),
                    };
                    let mut rows: Vec<(String, usize)> = Vec::new();
                    if tab == 0 || tab == 1 {
                        for (index, task) in app.tasks.iter().enumerate() {
                            if matches(&task.title)
                                || task.turns.iter().any(|turn| matches(&turn_text(turn)))
                            {
                                rows.push((task.title.clone(), index));
                            }
                        }
                    }
                    if tab == 0 || tab == 2 {
                        for workspace in &app.workspaces {
                            let name = crate::workspace::display_name(workspace);
                            if matches(&name) {
                                rows.push((name, usize::MAX));
                            }
                        }
                    }
                    if tab == 0 || tab == 3 {
                        for (index, task) in app.tasks.iter().enumerate() {
                            if let Some(artifact) = &task.artifact {
                                if matches(&artifact.name) {
                                    rows.push((artifact.name.clone(), index));
                                }
                            }
                        }
                    }
                    // Library entries: written files and workspace materials.
                    // This is its own tab rather than part of "All" so the
                    // same artifact does not appear twice in one list.
                    if tab == 4 {
                        for (index, task) in app.tasks.iter().enumerate() {
                            let name = if let Some(artifact) = &task.artifact {
                                Some(artifact.name.clone())
                            } else {
                                task.workspace_id
                                    .as_deref()
                                    .and_then(|id| {
                                        app.workspaces
                                            .iter()
                                            .find(|workspace| workspace.id == id)
                                    })
                                    .map(crate::workspace::display_name)
                            };
                            if let Some(name) = name {
                                if matches(&name) {
                                    rows.push((name, index));
                                }
                            }
                        }
                    }
                    if rows.is_empty() {
                        let empty = text("Type a keyword to search", "eb-search-empty");
                        empty.set_halign(gtk::Align::Center);
                        empty.set_margin_top(24);
                        empty.set_margin_bottom(24);
                        results.pack_start(&empty, false, false, 0);
                    }
                    for (label, index) in rows {
                        let row = flat_button("eb-menu-item");
                        row.add(&text(&label, "eb-menu-item-label"));
                        let store = store.clone();
                        let open_task = open_task.clone();
                        let refresher = refresher.clone();
                        let workspace_label = label.clone();
                        row.connect_clicked(move |_| {
                            if index != usize::MAX {
                                open_task(index);
                                refresher.request();
                                return;
                            }
                            // A workspace result: bind the composer's picker
                            // to it and open the landing page, so the next
                            // prompt starts in that workspace.
                            let mut app = store.borrow_mut();
                            if let Some(position) = app.workspaces.iter().position(|workspace| {
                                crate::workspace::display_name(workspace) == workspace_label
                            }) {
                                app.workspace = position + 2;
                                app.new_task();
                            }
                            drop(app);
                            refresher.request();
                        });
                        results.pack_start(&row, false, false, 0);
                    }
                    results.show_all();
                })
            };
            {
                let rebuild = rebuild.clone();
                let clear_icon = clear_icon.clone();
                entry.connect_changed(move |entry| {
                    entry.set_icon_from_pixbuf(
                        gtk::EntryIconPosition::Secondary,
                        if entry.text().is_empty() {
                            None
                        } else {
                            clear_icon.as_ref()
                        },
                    );
                    rebuild();
                });
            }
            {
                let rebuild = rebuild.clone();
                for tab in tabs.children() {
                    if let Some(tab) = tab.downcast_ref::<gtk::Button>() {
                        let rebuild = rebuild.clone();
                        tab.connect_clicked(move |_| rebuild());
                    }
                }
            }
            rebuild();
            popover.add(&column);
            column.show_all();
            crate::widgets::hide_from_show_all(&popover);
            popover.popup();
        })
    };
    let section = act1(store, &refresher, |app, index: usize| {
        if let Some(slot) = app.collapsed.get_mut(index) {
            *slot = !*slot;
        }
    });
    let workspace_fold_toggle = act1(store, &refresher, |app, id: String| {
        let folded = app.workspace_folded.entry(id).or_insert(false);
        *folded = !*folded;
    });

    // ---- composers ------------------------------------------------------
    // Built once and never rebuilt: a rebuild would discard typed text. Two
    // instances exist because a GTK widget has exactly one parent and the two
    // routes measure differently.
    let cancel = {
        let agent = agent.clone();
        Rc::new(move || agent.cancel())
    };
    let workspace_items = {
        let store = store.clone();
        Rc::new(move || {
            let app = store.borrow();
            let mut items = vec!["Auto workspace".to_string(), "No workspace".to_string()];
            items.extend(app.workspaces.iter().map(crate::workspace::display_name));
            items.push("New Workspace…".to_string());
            items.push("Open Local Folder…".to_string());
            items
        }) as Rc<dyn Fn() -> Vec<String>>
    };
    // What the next turn will actually inject. The composer's ⓘ popover reads
    // this at click time, so it follows expert/skill changes without a rebuild.
    let context_summary: Rc<dyn Fn() -> Vec<(String, String)>> = {
        let store = store.clone();
        Rc::new(move || {
            let app = store.borrow();
            let task = app.active_task.and_then(|index| app.tasks.get(index));
            let (expert, skills) = match task {
                Some(task) if task.context_seeded => (
                    task.expert.clone(),
                    task.skills.clone().unwrap_or_default(),
                ),
                _ => (
                    crate::catalog::active_expert().map(str::to_string),
                    crate::catalog::enabled_skill_names(),
                ),
            };
            let route = crate::router::effective_route(
                task.and_then(|task| task.agent_route.as_deref()),
            );
            // Expert tiers narrow the built-in model's toolset; an external
            // agent brings its own tools, so say that instead of listing ours.
            let tools = if route == "custom" {
                match crate::catalog::allowed_tools(expert.as_deref()) {
                    Some(names) => names.join(", "),
                    None => "all built-in tools".to_string(),
                }
            } else {
                "provided by the selected agent".to_string()
            };
            let expert = expert.unwrap_or_else(|| "None".to_string());
            let skills = if skills.is_empty() {
                "None".to_string()
            } else {
                skills.join(", ")
            };
            let permission = match crate::router::permission_mode() {
                1 => "Auto-approve",
                2 => "Read-only",
                _ => "Default Permissions",
            };
            vec![
                ("Route".to_string(), route),
                ("Expert".to_string(), expert),
                ("Skills".to_string(), skills),
                ("Tools".to_string(), tools),
                (
                    "Permissions".to_string(),
                    format!(
                        "{permission} — {}",
                        composer::PERMISSION_SCOPE_HINT
                    ),
                ),
            ]
        })
    };
    let composer_wiring = composer::Wiring {
        submit: submit.clone(),
        cancel,
        pick: pick.clone(),
        workspace_items,
        context: context_summary,
    };
    let welcome_composer = Rc::new(Composer::new(
        Variant::Welcome,
        app.model,
        app.workspace,
        app.permission,
        composer_wiring.clone(),
        contribs,
    ));
    let chat_composer = Rc::new(Composer::new(
        Variant::Chat,
        app.model,
        app.workspace,
        app.permission,
        composer_wiring,
        contribs,
    ));
    agent.set_permission_anchor(chat_composer.root.clone().upcast());
    install_draft_bridge(chat_composer.clone(), refresher.clone());
    install_nav_bridge(store.clone(), refresher.clone(), workbench_id_set.clone());

    let chip = {
        let composer = welcome_composer.clone();
        let prompts: Vec<&'static str> = contribs.chips.iter().map(|c| c.prompt).collect();
        Rc::new(move |index: usize| {
            if let Some(prompt) = prompts.get(index) {
                composer.fill(prompt);
            }
        })
    };

    // ---- panes ----------------------------------------------------------
    let task_action: Rc<dyn Fn(crate::sidebar::TaskAction, usize)> = {
        let store = store.clone();
        let refresher = refresher.clone();
        let window = window.clone();
        let agent = agent.clone();
        Rc::new(move |action, index| {
            crate::workspace_ui::run_task(&window, &store, &refresher, &agent, action, index);
        })
    };
    let workspace_action: Rc<dyn Fn(crate::sidebar::WorkspaceAction, String)> = {
        let store = store.clone();
        let refresher = refresher.clone();
        let window = window.clone();
        Rc::new(move |action, id| {
            crate::workspace_ui::run(&window, &store, &refresher, action, &id);
        })
    };
    let new_workspace: Rc<dyn Fn()> = {
        let store = store.clone();
        let refresher = refresher.clone();
        let window = window.clone();
        Rc::new(move || {
            crate::workspace_ui::prompt_new(&window, &store, &refresher);
        })
    };
    let sidebar = sidebar::build(
        &sidebar::Wiring {
            nav: nav.clone(),
            collapse: collapse.clone(),
            filter_state: filter_state.clone(),
            filter_select: filter_select.clone(),
            filter_reset: filter_reset.clone(),
            search: global_search.clone(),
            account: std::rc::Rc::new(|index| {
                if index == 0 {
                    crate::settings::open();
                }
            }),
            workspace_action: workspace_action.clone(),
            new_workspace: new_workspace.clone(),
            task_action: {
                let store = store.clone();
                let refresher = refresher.clone();
                let window = window.clone();
                let agent = agent.clone();
                Rc::new(move |action, index| {
                    crate::workspace_ui::run_task(&window, &store, &refresher, &agent, action, index);
                })
            },
        },
        contribs,
    );
    note(&mut probes, "eb-sidebar", &sidebar.root);
    note(&mut probes, "eb-sidebar-topbar", &sidebar.topbar);
    note(&mut probes, "eb-sidebar-header", &sidebar.header);
    note(&mut probes, "eb-sidebar-content", &sidebar.content);
    note(&mut probes, "eb-sidebar-footer", &sidebar.footer);

    let welcome = welcome::build(
        &welcome_composer,
        &welcome::Wiring {
            scene: scene.clone(),
            chip,
            reveal: reveal.clone(),
        },
        contribs,
    );
    note(&mut probes, "eb-content-topbar", &welcome.topbar);
    note(&mut probes, "eb-hero", &welcome.hero);
    note(&mut probes, "eb-segmented", &welcome.segmented);
    note(&mut probes, "eb-chips", &welcome.chips);
    note(&mut probes, "eb-composer-card", &welcome_composer.card);
    note(
        &mut probes,
        "eb-composer-toolbar",
        &welcome_composer.toolbar,
    );
    note(&mut probes, "eb-composer-footer", &welcome.footer);
    note(&mut probes, "eb-notice", &welcome.notice);

    // An artifact card (or "View all artifacts") in a message: open the panel
    // and take the tab pick with it, consumed by the next paint.
    let open_artifact_at: Rc<dyn Fn(usize)> = {
        let store = store.clone();
        let refresher = refresher.clone();
        Rc::new(move |index| {
            {
                let mut app = store.borrow_mut();
                app.artifact_dismissed = false;
                app.artifact_select = Some(index);
                // A card click shows the written files, not a Read preview.
                app.tool_preview = None;
                app.tool_preview_task = None;
                crate::preview_web_server::clear_stack();
                let has = match &app.route {
                    crate::model::Route::Task(index) => app
                        .tasks
                        .get(*index)
                        .and_then(|task| task.artifact.as_ref())
                        .is_some(),
                    _ => false,
                };
                app.detail_visible = has;
            }
            refresher.request();
        })
    };
    // The topbar panel toggle: close when open, reopen on the collapsed page
    // when closed (and a no-op on a task with nothing to show). Reopening is
    // not a request to look at the written files — that is what an artifact
    // card click does, and it drops the preview with it.
    let toggle_artifact: Rc<dyn Fn()> = {
        let store = store.clone();
        let refresher = refresher.clone();
        let hide = hide_detail.clone();
        Rc::new(move || {
            let open_now = {
                let app = store.borrow();
                app.detail_visible && detail_has_content(&app)
            };
            if open_now {
                hide();
            } else {
                {
                    let mut app = store.borrow_mut();
                    reopen_detail(&mut app);
                }
                refresher.request();
            }
        })
    };
    // The inline tool-permission card hands the user's decision back to the
    // waiting worker and repaints so the card becomes the tool's outcome
    // block. The maximised-panel overlay card reuses the same delivery path.
    let resolve_permission: Rc<dyn Fn(eb_api::PermissionDecision)> = {
        let store = store.clone();
        let refresher = refresher.clone();
        Rc::new(move |decision| {
            let route = store.borrow().route.clone();
            if let Route::Task(index) = route {
                if let Some(pending) = store.borrow_mut().take_pending_permission(index) {
                    let _ = pending.responder.respond(decision.clone());
                }
            }
            refresher.request();
        })
    };
    let conversation = conversation::build(
        &conversation::Wiring {
            reveal: reveal.clone(),
            toggle_artifact: toggle_artifact.clone(),
            open_artifact_at: open_artifact_at.clone(),
            // "Edit and resend" refills the chat composer, exactly as if the
            // user had typed the message again; "Regenerate" resubmits the
            // prompt through the normal submit path.
            edit: {
                let composer = chat_composer.clone();
                Rc::new(move |text: String| composer.fill(&text))
            },
            submit: submit.clone(),
            // Scrolling to the top of a long conversation asks for a repaint,
            // which is where the earlier slice of the transcript is attached.
            load_more: {
                let refresher = refresher.clone();
                Rc::new(move || refresher.request())
            },
            resolve_permission: resolve_permission.clone(),
            // A `Read` tool row was clicked: load the file it acted on and
            // show it as the artifact panel's preview tab.
            open_tool_file: {
                let store = store.clone();
                let refresher = refresher.clone();
                Rc::new(move |raw| {
                    if std::env::var_os("EB_DEBUG").is_some() {
                        eprintln!("open_tool_file: invoked for {raw:?}");
                    }
                    let mut app = store.borrow_mut();
                    let Route::Task(index) = app.route.clone() else {
                        return;
                    };
                    // Same resolution the Read tool ran under: the task's
                    // workspace root, then the process directory.
                    let bases: Vec<std::path::PathBuf> = app
                        .tasks
                        .get(index)
                        .and_then(|task| task.workspace_id.as_deref())
                        .and_then(|id| {
                            app.workspaces
                                .iter()
                                .find(|workspace| workspace.id == id)
                                .map(|workspace| std::path::PathBuf::from(&workspace.root))
                        })
                        .into_iter()
                        .chain(std::iter::once(std::path::PathBuf::from(".")))
                        .collect();
                    let resolved = bases
                        .iter()
                        .filter_map(|base| crate::tools::resolve_in(base, &raw).ok())
                        .find(|path| path.is_file())
                        // A row may carry an absolute path outside the task
                        // workspace — an agent's own store, like grok's
                        // memory-v2 topics. The preview is read-only and
                        // capped, so an existing absolute file is safe to
                        // show even where the write-sandbox would refuse.
                        .or_else(|| {
                            let path = std::path::PathBuf::from(&raw);
                            (path.is_absolute() && path.is_file()).then_some(path)
                        });
                    let Some(path) = resolved else {
                        eprintln!("[evobuddy] tool row: cannot resolve {raw}");
                        return;
                    };
                    // The same open feeds the V1 reading snapshot: versioned
                    // bytes the files page can quote, at the explicit 5 MiB
                    // cap. An unauthorized read must NOT fall through to
                    // the legacy preview paths — they have no grant check.
                    let read_status = app.open_reading(
                        index,
                        &path,
                        eb_api::reading::ReadIntent::Explicit,
                        &eb_api::reading::FsBackend,
                    );
                    if matches!(
                        read_status,
                        Some(eb_api::reading::ReadStatus::Unauthorized)
                    ) {
                        app.artifact_dismissed = false;
                        app.detail_visible = true;
                        drop(app);
                        refresher.request();
                        return;
                    }
                    let name = path
                        .file_name()
                        .map(|name| name.to_string_lossy().to_string())
                        .unwrap_or_else(|| raw.clone());
                    if app.preview_mode == PreviewMode::WebView {
                        // Register only. The server thread reads the bytes.
                        store_webview_read(&mut app, index, &path, name, None);
                    } else {
                        // Capped on the caller. `read_preview` cuts on a character
                        // boundary and rejects bytes that are not UTF-8.
                        let text = match crate::preview_web_server::read_preview(
                            &path,
                            crate::preview_web_server::PREVIEW_CAP,
                        ) {
                            Ok(text) => text,
                            Err(crate::preview_web_server::ReadPreviewError::NotUtf8) => {
                                eprintln!("[evobuddy] tool row: {raw} is not UTF-8 text");
                                return;
                            }
                            Err(crate::preview_web_server::ReadPreviewError::Io(error)) => {
                                eprintln!("[evobuddy] tool row: cannot read {raw}: {error}");
                                return;
                            }
                        };
                        store_tool_read(&mut app, index, &path, name, &text);
                    }
                    drop(app);
                    refresher.request();
                })
            },
            // An `eb-action:` URI in an agent answer: route to the named
            // workbench and hand the query params to its page (§3.4). The
            // id is validated against the registered specs; unknown targets
            // are ignored.
            open_eb_action: {
                let store = store.clone();
                let refresher = refresher.clone();
                let workbench_ids = workbench_id_set.clone();
                Rc::new(move |uri: String| {
                    let mut app = store.borrow_mut();
                    route_eb_action_uri(&mut app, &workbench_ids, &uri);
                    drop(app);
                    refresher.request();
                })
            },
        },
        &chat_composer,
    );
    note(&mut probes, "eb-chat-topbar", &conversation.topbar);
    note(&mut probes, "eb-chat-actions", &conversation.actions);
    note(&mut probes, "eb-messages", &conversation.messages);
    note(&mut probes, "eb-input-area", &chat_composer.root);
    note(&mut probes, "eb-chat-card", &chat_composer.card);

    let feedback_anchor: Rc<RefCell<Option<gtk::Box>>> = Rc::new(RefCell::new(None));
    let open_feedback: Rc<dyn Fn(&'static str)> = {
        let anchor = feedback_anchor.clone();
        let store = store.clone();
        let feedback_root = feedback_root.clone();
        let feedback_outer = feedback_outer.clone();
        Rc::new(move |plugin_id: &'static str| {
            #[cfg(target_os = "macos")]
            {
                let Some(anchor) = anchor.borrow().clone() else {
                    return;
                };
                let Some(url) = crate::plugin_panel::url(plugin_id) else {
                    return;
                };
                if let Some(root) = feedback_root.borrow().clone() {
                    root.set_size_request(520, -1);
                }
                if let Some(outer) = feedback_outer.borrow().clone() {
                    if let Some(window) = anchor.toplevel().and_downcast::<gtk::Window>() {
                        outer.set_position(window.size().0 - 520);
                    }
                }
                while gtk::events_pending() {
                    gtk::main_iteration_do(false);
                }
                let _ = plugin_id;
                crate::bridge::ensure();
                crate::preview_server::ensure();
                let anchor = anchor.clone();
                gtk::glib::timeout_add_local_once(
                    std::time::Duration::from_millis(500),
                    move || {
                        if std::env::var_os("EB_PANEL_OVERLAY").is_some() {
                            crate::theme_view::open_panel(url, anchor.upcast_ref());
                        } else {
                            crate::theme_view::open_embedded(url, anchor.upcast_ref());
                        }
                    },
                );
            }
        })
    };
    // The files page's store callbacks. Every one is an explicit user action,
    // so the model only ever sees intentional opens/reloads/quotes — agent
    // writes can set hints but never reach these paths.
    let files_wiring = detail::FilesWiring {
        open: {
            let store = store.clone();
            let refresher = refresher.clone();
            Rc::new(move |path: String| {
                let mut app = store.borrow_mut();
                let Route::Task(index) = app.route.clone() else {
                    return;
                };
                // Row badges reflect the last probe; refresh before the open
                // so a file deleted since the last report reads as missing.
                app.refresh_artifact_files(index);
                app.open_reading(
                    index,
                    std::path::Path::new(&path),
                    eb_api::reading::ReadIntent::Explicit,
                    &eb_api::reading::FsBackend,
                );
                app.artifact_dismissed = false;
                app.detail_visible = true;
                drop(app);
                refresher.request();
            })
        },
        reload: {
            let store = store.clone();
            let refresher = refresher.clone();
            Rc::new(move || {
                let mut app = store.borrow_mut();
                let Route::Task(index) = app.route.clone() else {
                    return;
                };
                app.view_reading_latest(index, &eb_api::reading::FsBackend);
                drop(app);
                refresher.request();
            })
        },
        pin: {
            let store = store.clone();
            let refresher = refresher.clone();
            Rc::new(move |pinned: bool| {
                let mut app = store.borrow_mut();
                let Route::Task(index) = app.route.clone() else {
                    return;
                };
                app.set_reading_pinned(index, pinned);
                drop(app);
                refresher.request();
            })
        },
        quote: {
            let store = store.clone();
            let composer = chat_composer.clone();
            Rc::new(move |range: eb_api::reading::QuoteRange| {
                let mut app = store.borrow_mut();
                let Route::Task(index) = app.route.clone() else {
                    return;
                };
                if let Some(quote) = app.quote_reading(index, range) {
                    composer.append(&quote.insert);
                }
            })
        },
        grant: {
            let store = store.clone();
            let refresher = refresher.clone();
            Rc::new(move |path: String| {
                let mut app = store.borrow_mut();
                let Route::Task(index) = app.route.clone() else {
                    return;
                };
                if app.grant_artifact_file(index, std::path::Path::new(&path)) {
                    // Authorized: open it right away so the click does not
                    // dead-end on the same Unauthorized status.
                    app.open_reading(
                        index,
                        std::path::Path::new(&path),
                        eb_api::reading::ReadIntent::Explicit,
                        &eb_api::reading::FsBackend,
                    );
                    app.artifact_dismissed = false;
                    app.detail_visible = true;
                }
                drop(app);
                refresher.request();
            })
        },
        resolve_image: {
            let store = store.clone();
            Rc::new(move |src: &str| {
                let app = store.borrow();
                let Route::Task(index) = app.route.clone() else {
                    return Err("no task is open".to_string());
                };
                app.markdown_image(index, src)
            })
        },
        open_external: {
            let store = store.clone();
            let refresher = refresher.clone();
            Rc::new(move || {
                let mut app = store.borrow_mut();
                let Route::Task(index) = app.route.clone() else {
                    return Err("no task is open".to_string());
                };
                // Probe first so a file deleted since the last report is
                // refused here, not by the OS opener.
                app.refresh_artifact_files(index);
                let path = app.external_open_target(index)?;
                drop(app);
                spawn_external(&path)?;
                refresher.request();
                Ok(())
            })
        },
        report_aux: {
            let store = store.clone();
            Rc::new(move |path: String, bytes: usize| {
                let mut app = store.borrow_mut();
                app.set_reading_aux(std::path::Path::new(&path), bytes)
                    .map_err(|reason| {
                        eprintln!("[evobuddy] reading aux refused for {path}: {reason}");
                        reason
                    })
            })
        },
        aux_fits: {
            let store = store.clone();
            Rc::new(move |path: &str, bytes: usize| {
                let app = store.borrow();
                app.aux_fits(std::path::Path::new(path), bytes)
            })
        },
    };
    // The V2 review page's store callbacks. Jump verifies, opens and
    // re-checks the opened version in one model call, then hands the
    // verified range to the panel through a shared cell, so the reading
    // page selects it as soon as it builds.
    let pending_range: Rc<RefCell<Option<crate::review_view::PendingJump>>> =
        Rc::new(RefCell::new(None));
    let review_wiring = crate::review_view::ReviewWiring {
        jump: {
            let store = store.clone();
            let refresher = refresher.clone();
            let pending_range = pending_range.clone();
            Rc::new(move |event_id: u64| -> Result<(), String> {
                let mut app = store.borrow_mut();
                let Route::Task(index) = app.route.clone() else {
                    return Err("没有打开的任务".to_string());
                };
                let target = app.review_open(index, event_id, &eb_api::reading::FsBackend)?;
                app.artifact_dismissed = false;
                app.detail_visible = true;
                *pending_range.borrow_mut() = Some(crate::review_view::PendingJump {
                    path: target.path.clone(),
                    version: target.version,
                    start_line: target.start_line,
                    end_line: target.end_line,
                });
                drop(app);
                refresher.request();
                Ok(())
            })
        },
        quote: {
            let store = store.clone();
            let composer = chat_composer.clone();
            Rc::new(move |event_id: u64, range: eb_api::reading::QuoteRange| {
                let app = store.borrow();
                let Route::Task(index) = app.route.clone() else {
                    return;
                };
                if let Some(quote) = app.quote_review_change(index, event_id, range) {
                    composer.append(&quote.insert);
                }
            })
        },
        mark: {
            let store = store.clone();
            let refresher = refresher.clone();
            Rc::new(move |path: std::path::PathBuf| {
                let mut app = store.borrow_mut();
                let Route::Task(index) = app.route.clone() else {
                    return Err("no task is open".to_string());
                };
                let result = app.mark_reviewed(index, &path).map(|_| ());
                drop(app);
                refresher.request();
                result
            })
        },
        pending_range,
    };
    // The V3 delivery page's store callbacks. Marking, binding and exporting
    // are explicit user actions; the model re-verifies at action time and the
    // result comes back through the next refresh. The export keeps its report
    // in a shared cell so the refresh can hand the same account to the page.
    let delivery_report: Rc<RefCell<Option<(usize, eb_api::delivery::ExportReport)>>> =
        Rc::new(RefCell::new(None));
    let delivery_wiring = crate::delivery_view::DeliveryWiring {
        mark: {
            let store = store.clone();
            let refresher = refresher.clone();
            Rc::new(move |path: std::path::PathBuf, final_artifact: bool| {
                let mut app = store.borrow_mut();
                let Route::Task(index) = app.route.clone() else {
                    return Err("no task is open".to_string());
                };
                let result = app.mark_delivery_final(index, &path, final_artifact);
                drop(app);
                refresher.request();
                result
            })
        },
        bind: {
            let store = store.clone();
            let refresher = refresher.clone();
            Rc::new(move |path: std::path::PathBuf| {
                let mut app = store.borrow_mut();
                let Route::Task(index) = app.route.clone() else {
                    return Err("no task is open".to_string());
                };
                let result = app.bind_delivery_version(index, &path).map(|_| ());
                drop(app);
                refresher.request();
                result
            })
        },
        reconfirm: {
            let store = store.clone();
            let refresher = refresher.clone();
            Rc::new(move |path: std::path::PathBuf| {
                let mut app = store.borrow_mut();
                let Route::Task(index) = app.route.clone() else {
                    return Err("no task is open".to_string());
                };
                let result = app.reconfirm_delivery_version(index, &path).map(|_| ());
                drop(app);
                refresher.request();
                result
            })
        },
        clear: {
            let store = store.clone();
            let refresher = refresher.clone();
            Rc::new(move |path: std::path::PathBuf| {
                let mut app = store.borrow_mut();
                let Route::Task(index) = app.route.clone() else {
                    return;
                };
                app.clear_delivery_version(index, &path);
                drop(app);
                refresher.request();
            })
        },
        export: {
            let store = store.clone();
            let refresher = refresher.clone();
            let report_cell = delivery_report.clone();
            Rc::new(move |destination: std::path::PathBuf| {
                let mut app = store.borrow_mut();
                let Route::Task(index) = app.route.clone() else {
                    return Err("no task is open".to_string());
                };
                let report = app.export_delivery(index, &destination);
                drop(app);
                *report_cell.borrow_mut() = Some((index, report));
                refresher.request();
                Ok(())
            })
        },
    };
    let detail = detail::build(
        &detail::Wiring {
            close: hide_detail.clone(),
            tab_close: close_tab,
            expand: maximise,
            plugin: open_feedback,
            files: files_wiring,
            review: review_wiring,
            delivery: delivery_wiring,
        },
        contribs,
    );
    detail.body.connect_size_allocate(|body, _allocation| {
        // A present that ran before this body had a size left no host.
        crate::preview_host::retry_present(body.upcast_ref());
        crate::preview_host::reposition();
    });
    *feedback_anchor.borrow_mut() = Some(detail.body.clone());
    *feedback_root.borrow_mut() = Some(detail.root.clone());
    note(&mut probes, "eb-detail", &detail.root);
    note(&mut probes, "eb-detail-header", &detail.header);

    let unbuilt = unbuilt_pane(&reveal);

    // ---- plugin workbenches --------------------------------------------
    // One stack child per contributed spec. The web surface is created once
    // and only shown/hidden afterwards — `Views::refresh` never rebuilds it.
    // Plugins discovered after startup take the same path through
    // `Views::mount_plugin`, so the table is mutable from the first build.
    let chat_drawer = Rc::new(Cell::new(false));
    let mut workbenches = HashMap::new();
    let mut workbench_specs = HashMap::new();
    for spec in &contribs.workbenches {
        let pane = Rc::new(workbench_pane(spec, &reveal, &chat_drawer, &refresher));
        workbenches.insert(spec.id.clone(), pane);
        workbench_specs.insert(spec.id.clone(), spec.clone());
    }

    // ---- stack ----------------------------------------------------------
    let stack = gtk::Stack::new();
    stack.set_transition_type(gtk::StackTransitionType::None);
    stack.add_named(&welcome.root, "welcome");
    stack.add_named(&conversation.root, "conversation");
    stack.add_named(&unbuilt.root, "unbuilt");
    for (id, pane) in &workbenches {
        stack.add_named(&pane.root, &format!("workbench:{id}"));
    }

    // ---- paned shell ----------------------------------------------------
    // Nesting matters: the outer sash spans the full height (as the capture
    // shows), which only happens if the sidebar lives inside the outer paned's
    // *first* child rather than beside the detail panel.
    let inner = gtk::Paned::new(gtk::Orientation::Horizontal);
    inner.set_position(spec::SIDEBAR_WIDTH);
    class(&inner, "eb-split");
    inner.pack1(&sidebar.root, false, false);
    inner.pack2(&stack, true, false);

    let outer = gtk::Paned::new(gtk::Orientation::Horizontal);
    outer.set_position(spec::WINDOW_WIDTH);
    *feedback_outer.borrow_mut() = Some(outer.clone());
    class(&outer, "eb-split");
    // Packing: the artifact panel is the *resize* child of the outer paned.
    // GtkPaned's allocation (gtkpaned.c, `gtk_paned_calc_position`) rewrites
    // the position on every frame: a `resize=false` second child silently
    // pulls the sash back to `window - its natural width`, overriding
    // `set_position`. With the panel as the resize child we own the sash:
    // position = window - 580 leaves the panel the remaining 580.
    outer.pack1(&inner, false, false);
    outer.pack2(&detail.root, true, true);

    // A permission popover anchored to the chat composer breaks when the
    // maximised panel hides the conversation stack: the anchor is unmapped and
    // GTK falls back to a tiny (0,0) popup. Keep a mapped, pass-through anchor
    // at the window's bottom centre and put the pending inline permission card
    // in the same overlay while the transcript is covered, so approvals stay
    // visible and answerable in both paths.
    let permission_anchor = gtk::EventBox::new();
    permission_anchor.set_size_request(1, 1);
    permission_anchor.set_halign(gtk::Align::Center);
    permission_anchor.set_valign(gtk::Align::End);
    permission_anchor.set_margin_bottom(24);
    crate::widgets::class(&permission_anchor, "eb-permission-anchor");
    agent.set_permission_fallback_anchor(permission_anchor.clone().upcast());

    let permission_overlay = gtk::Overlay::new();
    permission_overlay.add(&outer);
    permission_overlay.add_overlay(&permission_anchor);
    permission_overlay.set_overlay_pass_through(&permission_anchor, true);
    window.add(&permission_overlay);

    // Collected before the view structs are moved into `Views`.
    let mut reveals = vec![
        welcome.reveal.clone(),
        conversation.reveal.clone(),
        unbuilt.reveal.clone(),
    ];
    reveals.extend(workbenches.values().map(|pane| pane.reveal.clone()));

    let views = Views {
        window,
        inner,
        outer,
        sidebar,
        stack,
        welcome,
        conversation,
        detail,
        unbuilt_root: unbuilt.root,
        unbuilt_title: unbuilt.title,
        unbuilt_note: unbuilt.note,
        unbuilt_info: unbuilt.info,
        unbuilt_body: unbuilt.body,
        workbenches: RefCell::new(workbenches),
        workbench_specs: RefCell::new(workbench_specs),
        nav_slots,
        nav_action: nav.clone(),
        workbench_id_set: workbench_id_set.clone(),
        surface_routes: RefCell::new(HashMap::new()),
        plugin_surfaces: RefCell::new(String::new()),
        reveal_action: reveal.clone(),
        chat_drawer,
        drawer_owner: RefCell::new(None),
        presented_workbench: RefCell::new(None),
        welcome_composer,
        chat_composer,
        reveals: RefCell::new(reveals),
        agent,
        delivery_report: delivery_report.clone(),
        refresher,
        open_task,
        toggle_artifact,
        section_toggle: section,
        workspace_fold_toggle: workspace_fold_toggle,
        workspace_action,
        new_workspace,
        task_action,
        laid_out: Cell::new(None),
        sash_pin: Cell::new(None),
        positioning: Cell::new(false),
        permission_anchor,
        permission_overlay,
        permission_overlay_card: RefCell::new(None),
        resolve_permission,
    };

    (views, probes)
}

/// Keep the 1440x868 design size when the desktop has room, but never open
/// larger than the monitor workarea. Kylin desktops are often 1366x768; a
/// 1440x868 window there hangs off the screen and clips the composer.
fn session_timestamp(session_id: &str) -> Option<u64> {
    let raw = session_id.rsplit('-').next()?.parse::<u64>().ok()?;
    Some(if raw > 1_000_000_000_000 {
        raw / 1_000
    } else {
        raw
    })
}

/// The sidebar clock, mirrored from `formatSidebarConversationTime` in the
/// product bundle: `Just now` / `{n}m` / `{n}h` / `Yesterday` / `{n}d`, then a
/// date once a week has passed - `Oct 28` inside the current year, `25/10/28`
/// across a year end.
///
/// The `d` rung counts *local calendar* days, not 86400s, which is why it goes
/// through GLib: `Yesterday` has to flip at local midnight, not at UTC midnight.
fn sidebar_time(updated_at: u64, now: u64) -> String {
    let elapsed = now.saturating_sub(updated_at);
    if elapsed < 60 {
        return "Just now".to_string();
    }
    if elapsed < 3_600 {
        return format!("{}m", elapsed / 60);
    }
    if elapsed < 86_400 {
        return format!("{}h", elapsed / 3_600);
    }
    let days = local_day_number(now).saturating_sub(local_day_number(updated_at));
    if days < 7 {
        return if days <= 1 {
            "Yesterday".to_string()
        } else {
            format!("{days}d")
        };
    }
    let (year, month, day) = local_ymd(updated_at as i64);
    let (this_year, _, _) = local_ymd(now as i64);
    if year == this_year {
        format!(
            "{} {}",
            MONTH_LABELS[usize::try_from(month - 1).unwrap_or(0)],
            day
        )
    } else {
        format!("{:02}/{:02}/{:02}", year.rem_euclid(100), month, day)
    }
}

const MONTH_LABELS: [&str; 12] = [
    "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
];

fn local_ymd(epoch: i64) -> (i32, i32, i32) {
    gtk::glib::DateTime::from_unix_local(epoch)
        .map(|time| time.ymd())
        .unwrap_or((1970, 1, 1))
}

fn local_day_number(epoch: u64) -> i64 {
    let (year, month, day) = local_ymd(epoch as i64);
    days_from_civil(i64::from(year), i64::from(month), i64::from(day))
}

/// Days from 1970-01-01 to a proleptic Gregorian date (Hinnant's civil-days),
/// so two local dates can be compared without a timezone table.
fn days_from_civil(year: i64, month: i64, day: i64) -> i64 {
    let shifted_year = if month <= 2 { year - 1 } else { year };
    let era = if shifted_year >= 0 {
        shifted_year
    } else {
        shifted_year - 399
    } / 400;
    let year_of_era = shifted_year - era * 400;
    let day_of_year = (153 * (if month > 2 { month - 3 } else { month + 9 }) + 2) / 5 + day - 1;
    let day_of_era = year_of_era * 365 + year_of_era / 4 - year_of_era / 100 + day_of_year;
    era * 146_097 + day_of_era - 719_468
}

fn fit_to_workarea(window: &gtk::ApplicationWindow) {
    // EB_WINDOW_WIDTH/EB_WINDOW_HEIGHT override the fitted size so the
    // resize-sensitive layout can be screenshotted and asserted at a chosen
    // width (the sash positions derive from the window width).
    let override_size = || -> Option<(i32, i32)> {
        let width = std::env::var("EB_WINDOW_WIDTH").ok()?.parse::<i32>().ok()?;
        let height = std::env::var("EB_WINDOW_HEIGHT")
            .ok()?
            .parse::<i32>()
            .ok()?;
        Some((width, height))
    };
    let (width, height) = override_size().unwrap_or_else(|| {
        let area = gtk::gdk::Display::default()
            .and_then(|display| display.primary_monitor().or_else(|| display.monitor(0)))
            .map(|monitor| monitor.workarea());
        match area {
            Some(area)
                if area.width() >= spec::WINDOW_WIDTH && area.height() >= spec::WINDOW_HEIGHT =>
            {
                (spec::WINDOW_WIDTH, spec::WINDOW_HEIGHT)
            }
            Some(area) => (
                (area.width() - 16).clamp(640, spec::WINDOW_WIDTH),
                (area.height() - 56).clamp(480, spec::WINDOW_HEIGHT),
            ),
            None => (spec::WINDOW_WIDTH, spec::WINDOW_HEIGHT),
        }
    });
    window.set_default_size(width, height);
    window.set_position(gtk::WindowPosition::Center);
}

/// Finish wiring a view tree: install the repaint and paint the first frame.
pub fn finish(views: &Rc<Views>, store: &Store) {
    let refresh: Rc<dyn Fn()> = {
        let weak = Rc::downgrade(views);
        let store = store.clone();
        Rc::new(move || {
            let Some(views) = weak.upgrade() else {
                return;
            };
            let store = store.clone();
            // Deferred: see the module comment.
            gtk::glib::idle_add_local_once(move || views.refresh(&store));
        })
    };
    views.refresher.install(refresh);
    crate::ext_plugins_ui::follow_shell(views.refresher.clone());
    // A plugin can rewrite or remove identity.json without a host event.
    // Poll the resolver's generation (not a cached display name) and repaint
    // when it moved; the repaint itself re-resolves under the lock.
    {
        let weak = Rc::downgrade(views);
        let last = Rc::new(Cell::new(crate::identity::resolve_identity().generation));
        gtk::glib::timeout_add_local(std::time::Duration::from_millis(1000), move || {
            let Some(views) = weak.upgrade() else {
                return gtk::glib::ControlFlow::Break;
            };
            let view = crate::identity::resolve_identity();
            if last.replace(view.generation) != view.generation {
                views.refresher.request();
            }
            gtk::glib::ControlFlow::Continue
        });
    }
    let immediate: Rc<dyn Fn()> = {
        let weak = Rc::downgrade(views);
        let store = store.clone();
        Rc::new(move || {
            if let Some(views) = weak.upgrade() {
                views.refresh(&store);
            }
        })
    };
    views.refresher.install_immediate(immediate.clone());
    views.agent.set_immediate_refresh(immediate);

    // The panes are positioned from the window width, so a resize has to
    // repaint. Without this the sash keeps the position from the last layout
    // and, say, an artifact panel opened after maximising swallows the extra
    // width. Two rules the handler has to get right:
    //   * Return `false`. configure-event is RUN_LAST, so a handler that returns
    //     true stops GTK's own `gtk_window_configure_event` — the only place the
    //     toplevel records the new frame size. The window server then stretches
    //     the stale surface over the resized frame: the "sidebar fills the whole
    //     window, no conversation" report, where 280px of sidebar was drawn
    //     across a 1470px window.
    //   * Compare the width the *event* carries, not `window.size()`. This
    //     handler runs before the default one, so the cached size is still the
    //     previous frame's; comparing stale against stale misses a resize
    //     outright and repaints one event late. The repaint itself is
    //     idle-deferred, so `refresh` reads the window after GTK has recorded
    //     the new size.
    // Configure events also fire on moves. Only a width change repaints the
    // sash. The preview panel follows every event, including a move.
    let last_width = std::cell::Cell::new(0i32);
    views.window.connect_configure_event({
        let refresher = views.refresher.clone();
        move |_window, event| {
            let width = event.size().0 as i32;
            if last_width.replace(width) != width {
                refresher.request();
            }
            crate::preview_host::reposition();
            false
        }
    });
    // A user drag moves the outer sash without changing the layout key. Let
    // the message column and composer follow the pane allocation, and while
    // the panel is maximised hold the sash at the sidebar edge: the
    // conversation beneath is hidden, so dragging it right would only open a
    // blank gap.
    views.outer.connect_position_notify({
        let weak = Rc::downgrade(views);
        move |outer| {
            let Some(views) = weak.upgrade() else {
                return;
            };
            if views.positioning.get() {
                return;
            }
            if let Some(pin) = views.sash_pin.get() {
                if outer.position() != pin {
                    views.positioning.set(true);
                    outer.set_position(pin);
                    views.positioning.set(false);
                }
                return;
            }
            views.refresher.request();
        }
    });
    // The preview is a subview of this window. `follow` installs the filter
    // that hands clicks inside it to WebKit.
    views.window.connect_realize(|window| {
        crate::preview_host::follow(window.upcast_ref());
    });
    // Hide the web view while the main window is minimized.
    // Settings windows are not watched.
    views.window.connect_window_state_event(|_window, event| {
        crate::preview_host::set_suspended(
            event
                .new_window_state()
                .contains(gtk::gdk::WindowState::ICONIFIED),
        );
        gtk::glib::Propagation::Proceed
    });

    // The shortcuts the captured tooltips advertise: ⌘F expands the
    // conversation search, ⇧⌘B toggles the right panel. GTK on macOS reports
    // ⌘ as CONTROL_MASK.
    {
        let bar = views.conversation.search_bar.clone();
        let button = views.conversation.search_button.clone();
        let entry = views.conversation.search_entry.clone();
        let toggle = views.toggle_artifact.clone();
        views.window.connect_key_press_event(move |_, event| {
            let mods = event.state();
            if !mods.contains(gtk::gdk::ModifierType::CONTROL_MASK) {
                return gtk::glib::Propagation::Proceed;
            }
            let shift = mods.contains(gtk::gdk::ModifierType::SHIFT_MASK);
            let key = event.keyval();
            if key == gtk::gdk::keys::constants::f && !shift {
                button.set_visible(false);
                bar.set_visible(true);
                entry.grab_focus();
                gtk::glib::Propagation::Stop
            } else if key == gtk::gdk::keys::constants::b && shift {
                toggle();
                gtk::glib::Propagation::Stop
            } else {
                gtk::glib::Propagation::Proceed
            }
        });
    }

    // Poll the schedule. One-shot jobs submit as before. A daily plan is
    // written to the approval queue and is not dispatched until the user
    // approves it. The first poll is soon so a missed morning run is caught
    // on launch rather than five seconds later only.
    let weak = Rc::downgrade(views);
    let poll: Rc<dyn Fn()> = Rc::new(move || {
        let Some(views) = weak.upgrade() else {
            return;
        };
        let notices = views.agent.poll_schedule();
        if notices.is_empty() {
            return;
        }
        let text = notices.join(" ");
        crate::schedule_ui::set_notice(&text);
        crate::schedule_ui::notify_desktop(&text);
        views.refresher.request();
    });
    let poll_timer = poll.clone();
    gtk::glib::timeout_add_seconds_local(5, move || {
        poll_timer();
        gtk::glib::ControlFlow::Continue
    });
    gtk::glib::timeout_add_local_once(std::time::Duration::from_millis(400), move || poll());

    // `show_all` first, then repaint: `refresh` is what sets the pane
    // visibilities, and running it afterwards means no frame is drawn in
    // between.
    // A window restored off-screen (macOS can remember a position on a display
    // above the built-in one) makes the app look dead even though events apply.
    // Move it to the primary monitor's origin; GDK monitor coordinates are not
    // always the same as CGWindow's, especially with a display arranged above.
    if let Some(display) = gtk::gdk::Display::default() {
        if let Some(monitor) = display.primary_monitor() {
            let geometry = monitor.geometry();
            views.window.move_(geometry.x(), geometry.y());
        }
        if std::env::var_os("EB_DEBUG").is_some() {
            for index in 0..display.n_monitors() {
                if let Some(monitor) = display.monitor(index) {
                    eprintln!(
                        "monitor {index}: {:?} primary={}",
                        monitor.geometry(),
                        monitor.is_primary()
                    );
                }
            }
        }
    }
    views.window.show_all();
    views.refresh(store);
}

impl Views {
    /// Dispatch a task menu action through the same closure the sidebar menu
    /// uses. Exposed for the transfer harness's one-click trigger.
    pub fn run_task_action(&self, action: crate::sidebar::TaskAction, index: usize) {
        (self.task_action)(action, index);
    }

    /// The pane mounted for a plugin id. Cloned out so a repaint never holds a
    /// borrow of the table across a GTK call that could re-enter it.
    fn pane(&self, id: &str) -> Option<Rc<WorkbenchPane>> {
        self.workbenches.borrow().get(id).cloned()
    }

    /// The spec a mounted pane was built from.
    fn pane_spec(&self, id: &str) -> Option<WorkbenchSpec> {
        self.workbench_specs.borrow().get(id).cloned()
    }

    /// Whether a plugin's workbench surface exists, which is what makes
    /// `Route::Workbench(id)` openable. Read by the self-test harness to tell a
    /// mounted plugin from one the loader knows but the shell has not surfaced.
    pub fn has_surface(&self, id: &str) -> bool {
        self.workbenches.borrow().contains_key(id)
    }

    /// Whether a mounted pane's own interior is on screen. A pane added to the
    /// stack after the window's `show_all` is in the table and can be the visible
    /// stack child while every widget inside it stays unshown, so `has_surface`
    /// alone cannot tell that apart.
    pub fn surface_shown(&self, id: &str) -> bool {
        self.pane(id).is_some_and(|pane| pane.surface.is_visible())
    }

    /// What a mounted pane actually got: `(pane, surface, drawer)` widths in pixels
    /// plus whether the drawer is shown. The drawer slot only ever asks for a
    /// *floor* and GTK3 has no max-width, so the reparented conversation decides
    /// how wide it gets; a hidden widget also keeps its last allocation, which is
    /// why the open/closed state is reported separately from the width. A workbench
    /// squeezed to a strip looks normal in every other log line.
    pub fn pane_geometry(&self, id: &str) -> Option<(i32, i32, i32, bool)> {
        let pane = self.pane(id)?;
        Some((
            pane.root.allocation().width(),
            pane.surface.allocation().width(),
            pane.drawer.allocation().width(),
            pane.drawer.is_visible(),
        ))
    }

    /// Slide the chat drawer in or out through the same state the pane's Chat
    /// button flips. Synthetic pointer clicks cannot be relied on to toggle a
    /// control, and it is the resulting layout that needs proving.
    pub fn set_chat_drawer(&self, open: bool) {
        self.chat_drawer.set(open);
        self.refresher.request();
    }

    /// Every mounted pane, in a stable order, so a repaint presents and dismisses
    /// surfaces the same way each pass.
    fn mounted_panes(&self) -> Vec<(String, Rc<WorkbenchPane>)> {
        let mut panes: Vec<(String, Rc<WorkbenchPane>)> = self
            .workbenches
            .borrow()
            .iter()
            .map(|(id, pane)| (id.clone(), pane.clone()))
            .collect();
        panes.sort_by(|a, b| a.0.cmp(&b.0));
        panes
    }

    /// Give an out-of-process plugin its sidebar row, stack child, and reveal
    /// button while the host is running. Idempotent, and it re-reads the loader,
    /// so a plugin whose manifest moved is mounted from what it now reports.
    /// Returns false when the plugin has no workbench to mount.
    pub fn mount_plugin(&self, id: &str) -> bool {
        if self.workbenches.borrow().contains_key(id) {
            return true;
        }
        let Some(spec) = eb_plugin_ext_loader::workbench_specs()
            .into_iter()
            .find(|candidate| candidate.id == id)
        else {
            return false;
        };
        // A plugin with no `navLabel` is reached by `eb-action`, not by a row:
        // mount its surface, but do not invent a sidebar entry it never asked for.
        if let Some(row) = eb_plugin_ext_loader::nav_specs()
            .into_iter()
            .find(|row| row.id == id)
        {
            self.append_plugin_slot(id, &row);
        }
        let pane = Rc::new(workbench_pane(
            &spec,
            &self.reveal_action,
            &self.chat_drawer,
            &self.refresher,
        ));
        // A pane built after the window's `show_all` inherits nothing from an
        // ancestor, so its topbar and web surface would stay unshown forever.
        // Show the interior once, then put back the two things that start hidden.
        pane.root.show_all();
        pane.drawer.set_visible(false);
        self.stack.add_named(&pane.root, &format!("workbench:{id}"));
        pane.root.set_visible(false);
        self.workbenches.borrow_mut().insert(id.to_string(), pane.clone());
        self.workbench_specs
            .borrow_mut()
            .insert(id.to_string(), spec);
        self.reveals.borrow_mut().push(pane.reveal.clone());
        self.workbench_id_set.borrow_mut().insert(id.to_string());
        true
    }

    /// Take a plugin's surfaces away: the stack child, the reveal button, and the
    /// route its nav row dispatches to. The row itself stays in the list, hidden,
    /// so the index of every other row keeps meaning what it meant before.
    pub fn unmount_plugin(&self, id: &str) {
        let pane = self.workbenches.borrow_mut().remove(id);
        self.workbench_specs.borrow_mut().remove(id);
        self.workbench_id_set.borrow_mut().remove(id);
        if let Some(index) = self.plugin_nav_index(id) {
            if let Some(slot) = self.nav_slots.borrow_mut().get_mut(index) {
                slot.workbench = false;
            }
        }
        sidebar::unmount_plugin_row(&self.sidebar, id);
        let Some(pane) = pane else { return };
        crate::preview_host::dismiss_for(&crate::preview_host::SurfaceKey::workbench(id));
        if self.presented_workbench.borrow().as_deref() == Some(id) {
            *self.presented_workbench.borrow_mut() = None;
        }
        // The conversation lives in this pane's drawer slot; give it back to the
        // stack before the pane goes away, or the view is destroyed with it.
        if self.drawer_owner.borrow().as_deref() == Some(id) {
            pane.drawer.remove(&self.conversation.root);
            *self.drawer_owner.borrow_mut() = None;
            self.stack.add_named(&self.conversation.root, "conversation");
            self.conversation.root.set_size_request(-1, -1);
            self.conversation.root.set_halign(gtk::Align::Fill);
        }
        self.reveals
            .borrow_mut()
            .retain(|button| *button != pane.reveal);
        self.stack.remove(&pane.root);
    }

    /// The nav row a plugin id owns, if the sidebar has one.
    pub fn plugin_nav_index(&self, id: &str) -> Option<usize> {
        self.sidebar
            .plugin_rows
            .borrow()
            .iter()
            .find(|(_, known)| known == id)
            .map(|(index, _)| *index)
    }

    /// Append the nav row and dispatch slot for a plugin mounted at runtime, or
    /// mark the existing slot live again. A row is never removed, so the index a
    /// click closure captured keeps pointing at the same slot.
    fn append_plugin_slot(&self, id: &str, row: &eb_plugin_ext_loader::NavSpec) {
        let mut routes = self.surface_routes.borrow_mut();
        let route: &'static str = routes.get(id).copied().unwrap_or_else(|| {
            let leaked: &'static str = Box::leak(id.to_string().into_boxed_str());
            routes.insert(id.to_string(), leaked);
            leaked
        });
        drop(routes);
        let index = sidebar::mount_plugin_row(
            &self.sidebar,
            id,
            &row.glyph,
            &row.label,
            &row.badge,
            &self.nav_action,
        );
        let mut slots = self.nav_slots.borrow_mut();
        if index == slots.len() {
            slots.push(NavSlot {
                route,
                workbench: true,
            });
        } else if let Some(slot) = slots.get_mut(index) {
            slot.workbench = true;
        }
    }

    /// Reconcile the surfaces with what the loader currently has: a plugin
    /// installed and rescanned while the host runs gains its row and pane, and a
    /// disabled or unloaded one loses them. Driven from `refresh`, so every
    /// control on the Settings → Plugins page repaints through the same path a
    /// click does.
    fn reconcile_plugins(self: &Rc<Self>) {
        // Identity is resolved and painted in the same critical section: a
        // disable/unload/declaration change that happened since the last
        // repaint lands on the account row in this repaint (spec §4).
        crate::identity::render_current(|view| {
            sidebar::apply_identity(&self.sidebar, view);
        });
        let live: Vec<WorkbenchSpec> = eb_plugin_ext_loader::workbench_specs()
            .into_iter()
            .filter(|spec| eb_plugin_ext_loader::is_enabled(&spec.id))
            .collect();
        let signature = live
            .iter()
            .map(|spec| spec.id.clone())
            .collect::<Vec<_>>()
            .join("|");
        if signature == self.plugin_surfaces.borrow().as_str() {
            return;
        }
        *self.plugin_surfaces.borrow_mut() = signature;
        for spec in &live {
            self.mount_plugin(&spec.id);
        }
        // Built-in surfaces are contributed at mount and never reconciled away;
        // an out-of-process one is recognised by where its assets live.
        let stale: Vec<String> = self
            .workbench_specs
            .borrow()
            .iter()
            .filter(|(_, spec)| matches!(spec.assets, WebAssetBundle::Directory { .. }))
            .filter(|(id, _)| !live.iter().any(|spec| spec.id == **id))
            .map(|(id, _)| id.clone())
            .collect();
        for id in stale {
            self.unmount_plugin(&id);
        }
    }


    /// Keep the maximised-panel permission card in sync with the pending
    /// request of the displayed task. Hidden once the panel is restored, when
    /// the in-transcript card takes over again.
    fn sync_permission_overlay(
        &self,
        covers: bool,
        pending: Option<&crate::model::PendingPermission>,
    ) {
        if !covers {
            if let Some((_, card)) = self.permission_overlay_card.take() {
                self.permission_overlay.remove(&card);
            }
            return;
        }
        let Some(pending) = pending else {
            if let Some((_, card)) = self.permission_overlay_card.take() {
                self.permission_overlay.remove(&card);
            }
            return;
        };
        let existing = self
            .permission_overlay_card
            .borrow()
            .as_ref()
            .map(|(title, _)| title.clone());
        match existing {
            Some(title) if title == pending.title => return,
            Some(_) => {
                if let Some((_, card)) = self.permission_overlay_card.take() {
                    self.permission_overlay.remove(&card);
                }
            }
            None => {}
        }
        let card = conversation::permission_card(
            pending,
            Some(self.resolve_permission.clone()),
        );
        crate::widgets::class(&card, "eb-permission-overlay-card");
        card.set_halign(gtk::Align::Center);
        card.set_valign(gtk::Align::End);
        card.set_margin_bottom(24);
        card.set_margin_start(24);
        card.set_margin_end(24);
        self.permission_overlay.add_overlay(&card);
        self.permission_overlay.set_overlay_pass_through(&card, false);
        card.show_all();
        *self.permission_overlay_card.borrow_mut() =
            Some((pending.title.clone(), card));
    }

    ///
    /// Regions are rebuilt rather than diffed. That is cheap at this scale and
    /// removes a whole class of "the widget and the state disagree" bugs.
    pub fn refresh(self: &Rc<Self>, store: &Store) {
        // The task's own `turns` are the source of truth. The dsh bridge
        // projection is global (one live session), so consuming it here used
        // to overwrite the selected task with another task's transcript.
        let debug = std::env::var_os("EB_DEBUG").is_some();
        let started_at = std::time::Instant::now();
        if debug {
            eprintln!("refresh: enter {:?}", std::thread::current().id());
        }
        // The one-shot tab pick from a clicked artifact card, taken before the
        // state borrow below pins the store.
        // A plugin installed, rescanned, switched, or unloaded since the last
        // repaint changes the surfaces before anything here reads them.
        self.reconcile_plugins();
        let artifact_select = store.borrow_mut().artifact_select.take();
        let mut app = store.borrow();
        if std::env::var_os("EB_DEBUG").is_some() {
            eprintln!("refresh: begin tasks={}", app.tasks.len());
        }

        // The active plugin workbench, if the route is one and its pane was
        // actually registered (a stale id degrades to the landing page).
        let active_workbench = match &app.route {
            Route::Workbench(id) if self.pane(id).is_some() => Some(id.clone()),
            _ => None,
        };
        // `TakeoverMain` collapses the artifact panel so the workbench gets
        // the full width; `SplitRight` leaves the normal detail logic alone.
        let workbench_takeover = active_workbench
            .as_ref()
            .and_then(|id| self.pane_spec(id))
            .is_some_and(|spec| spec.layout_mode == LayoutMode::TakeoverMain);

        // Draft prompts queued by plugin `host.action` / bridge `/action`
        // prefill the chat composer — draft only, never auto-sent. The idle
        // notifier fills eagerly and drains the queue, so `drafts_pending`
        // (not the queue itself) is what tells this refresh a draft arrived:
        // a draft while a workbench is showing also slides the chat drawer
        // out (§3.4 reverse direction) — prefill visible, send needs user.
        let drafts = crate::plugin_web_server::take_pending_drafts();
        let drafts_pending = crate::plugin_web_server::take_drafts_pending();
        if !drafts.is_empty() {
            self.chat_composer.fill(&drafts.join("\n"));
        }
        if drafts_pending {
            if let Some(id) = &active_workbench {
                if self
                    .pane_spec(id)
                    .is_some_and(|spec| spec.allow_chat_drawer)
                {
                    self.chat_drawer.set(true);
                }
            }
        }

        // ---- the send button becomes stop while an answer streams -------
        let streaming = match &app.route {
            Route::Task(index) => app
                .tasks
                .get(*index)
                .and_then(|task| {
                    task.turns.iter().rev().find_map(|turn| match turn {
                        Turn::Agent { streaming, .. } => Some(*streaming),
                        Turn::User { .. } => None,
                    })
                })
                .unwrap_or(false),
            _ => false,
        };
        self.welcome_composer.set_streaming(false);
        self.chat_composer.set_streaming(streaming);

        // ---- selection classes ------------------------------------------
        paint(&self.sidebar.nav.borrow(), app.nav, "eb-nav-active");
        let scene = match app.scene {
            Scene::Work => 0,
            Scene::Code => 1,
        };
        paint(&self.welcome.segments, Some(scene), "eb-segment-active");
        self.welcome_composer.set_scene(app.scene);
        self.chat_composer.set_scene(app.scene);
        self.welcome_composer.set_model_selection(app.model);
        self.chat_composer.set_model_selection(app.model);
        let (workspace_index, workspace_name) = match app.route {
            Route::Task(index) => app
                .tasks
                .get(index)
                .and_then(|task| task.workspace_id.as_deref())
                .and_then(|id| {
                    app.workspaces
                        .iter()
                        .position(|workspace| workspace.id == id)
                        .map(|position| {
                            (
                                position + 2,
                                crate::workspace::display_name(&app.workspaces[position]),
                            )
                        })
                })
                .unwrap_or((1, "No workspace".to_string())),
            _ => match app.workspace {
                0 => (0, "Auto workspace".to_string()),
                1 => (1, "No workspace".to_string()),
                index => app
                    .workspaces
                    .get(index.saturating_sub(2))
                    .map(|workspace| (index, crate::workspace::display_name(workspace)))
                    .unwrap_or((0, "Auto workspace".to_string())),
            },
        };
        self.welcome_composer
            .set_workspace_selection(workspace_index, &workspace_name);
        self.chat_composer
            .set_workspace_selection(workspace_index, &workspace_name);
        // WorkBuddy hides the picker whenever an existing task is open
        // (assigned or not); the landing composer keeps it: there the choice
        // still drives where the next task lands.
        let task_open = matches!(app.route, Route::Task(_));
        self.chat_composer.set_workspace_visible(!task_open);

        let usage = match &app.route {
            Route::Task(index) => app.tasks.get(*index).and_then(|task| task.usage),
            _ => None,
        };
        self.welcome_composer.set_usage(None);
        self.chat_composer.set_usage(usage);

        // ---- sidebar list ------------------------------------------------
        let stage = std::time::Instant::now();
        let now_secs = eb_api::model::unix_now();
        let rows: Vec<TaskRow> = app
            .tasks
            .iter()
            .enumerate()
            .rev()
            .filter(|(_, task)| {
                eb_api::model::task_matches_filters(
                    task,
                    app.filter_status,
                    app.filter_time,
                    now_secs,
                )
            })
            .map(|(index, task)| TaskRow {
                title: task.title.clone(),
                meta: task
                    .updated_at
                    .or_else(|| task.session_id.as_deref().and_then(session_timestamp))
                    .map(|updated| sidebar_time(updated, now_secs))
                    .unwrap_or_else(|| task.meta.clone()),
                active: matches!(app.route, Route::Task(active) if active == index),
                status: eb_api::model::task_status(task),
                failure_unseen: task.failure_unseen,
                unread: task.unread,
                index,
                workspace_id: task.workspace_id.clone(),
                pinned: task.pinned,
                archived: task.archived,
                scheduled: task.origin.as_deref() == Some("dispatched"),
            })
            .collect();
        // Pinned tasks float to the top of their section and archived ones
        // sink to the bottom; the stable sort keeps newest-first within each
        // group.
        let mut rows = rows;
        rows.sort_by(|a, b| b.pinned.cmp(&a.pinned).then(a.archived.cmp(&b.archived)));
        sidebar::fill_content(
            &self.sidebar.content,
            &rows,
            &app.workspaces,
            app.collapsed,
            &self.open_task,
            &self.section_toggle,
            &self.workspace_action,
            &self.new_workspace,
            &self.task_action,
            &app.workspace_folded,
            &self.workspace_fold_toggle,
        );
        // Plugin switches move the sidebar rows before anything else reads them
        // (spec §2.7), so this stays inside the same repaint.
        sidebar::sync_plugin_rows(&self.sidebar);
        let sidebar_ms = if debug {
            Some(stage.elapsed().as_secs_f64() * 1000.0)
        } else {
            None
        };

        // ---- content pane ------------------------------------------------
        let sidebar = if app.sidebar_visible {
            spec::SIDEBAR_WIDTH
        } else {
            0
        };
        // From the *actual* window width, not the captured 1440: the artifact
        // panel keeps its fixed share and the conversation column absorbs the
        // slack, so a resized window cannot hand the panel 1000+ pixels.
        let width = self.window.size().0.max(spec::SIDEBAR_WIDTH + 360);
        let mut artifact = None;
        let mut shown = "welcome".to_string();
        let mut conversation_ms: Option<f64> = None;
        let mut detail_ms: Option<f64> = None;
        // Which task the message list should be showing, so arriving from the
        // welcome page or from another task re-pins the scroll to the bottom.
        let opened = match &app.route {
            Route::Task(index) => Some(*index),
            _ => None,
        };
        // Whether the conversation pane was on screen before this repaint.
        // `painted_task` only tracks which frames are attached, so coming back
        // from the landing page has to be spotted here: the frames are the
        // same ones, and the user still expects the newest message.
        let was_conversation = self.stack.visible_child_name().as_deref() == Some("conversation");
        match &app.route {
            Route::Unbuilt(name) => {
                self.unbuilt_title.set_text(name);
                clear_children(&self.unbuilt_info);
                let specialized = *name == "Experts · Skills · Connectors"
                    || *name == "Scheduled"
                    || *name == "Library";
                self.unbuilt_note.set_visible(!specialized);
                self.unbuilt_title.set_visible(!specialized);
                self.unbuilt_body.set_valign(if specialized {
                    gtk::Align::Start
                } else {
                    gtk::Align::Center
                });
                self.unbuilt_body.set_halign(if specialized {
                    gtk::Align::Fill
                } else {
                    gtk::Align::Center
                });
                self.unbuilt_body
                    .set_margin_start(if specialized { 24 } else { 0 });
                self.unbuilt_body
                    .set_margin_end(if specialized { 24 } else { 0 });
                self.unbuilt_body
                    .set_margin_top(if specialized { 16 } else { 0 });
                if *name == "Experts · Skills · Connectors" {
                    fill_catalog(&self.unbuilt_info, &self.refresher, store);
                } else if *name == "Scheduled" {
                    let refresh: Rc<dyn Fn()> = {
                        let refresher = self.refresher.clone();
                        Rc::new(move || refresher.request())
                    };
                    let pump: Rc<dyn Fn()> = {
                        let agent = self.agent.clone();
                        let refresher = self.refresher.clone();
                        Rc::new(move || {
                            agent.pump_dispatches();
                            refresher.request();
                        })
                    };
                    let on_run: Rc<dyn Fn()> = {
                        let agent = self.agent.clone();
                        Rc::new(move || {
                            let notices = agent.poll_schedule();
                            if !notices.is_empty() {
                                crate::schedule_ui::set_notice(notices.join(" "));
                            }
                        })
                    };
                    crate::schedule_ui::fill(
                        &self.unbuilt_info,
                        store,
                        &refresh,
                        &pump,
                        &on_run,
                        &self.open_task,
                    );
                } else if *name == "Library" {
                    fill_library(&self.unbuilt_info, &self.refresher, store);
                }
                self.unbuilt_info.show_all();
                shown = "unbuilt".to_string();
            }
            Route::Workbench(id) => {
                // An id with no registered pane (stale route, plugin
                // unloaded) falls back to the landing page rather than
                // asking the stack for a child that does not exist.
                if self.pane(id).is_some() {
                    // `on_open` activation: the first visit spawns the plugin
                    // process; later visits are no-ops inside the runtime.
                    eb_plugin_ext_loader::warm(id);
                    shown = format!("workbench:{id}");
                }
            }
            Route::Task(index) => match app.tasks.get(*index) {
                Some(task) => {
                    self.conversation.title.set_text(&task.title);
                    if !was_conversation || self.conversation.painted_task.get() != opened {
                        self.conversation.follow_now();
                    }
                    let paint_started = std::time::Instant::now();
                    conversation::fill_messages(&self.conversation, task, opened);
                    conversation_ms = Some(paint_started.elapsed().as_secs_f64() * 1000.0);
                    artifact = task.artifact.as_ref();
                    shown = "conversation".to_string();
                }
                // A stale index falls back to the landing page rather than
                // panicking on a refresh racing a deletion.
                None => {}
            },
            Route::Welcome => {}
        }

        // Which task's frames are attached is `fill_messages`' business now: a
        // switch moves them into the off-screen cache, and the landing page or
        // an unbuilt pane leaves them where they are.

        // ---- workbench surfaces & chat drawer -----------------------------
        // Snapshot the mounted panes once: a surface can come and go between
        // repaints, and this pass must not act on a table that moved under it.
        let panes = self.mounted_panes();
        // Present the active workbench's web surface and dismiss the rest.
        // `present_for` runs once per activation; later refreshes only
        // re-apply bounds, so the page never reloads.
        for (id, pane) in &panes {
            let key = crate::preview_host::SurfaceKey::workbench(id);
            if active_workbench.as_deref() == Some(id.as_str()) {
                if self.presented_workbench.borrow().as_deref() != Some(id.as_str()) {
                    crate::preview_host::present_for(&key, &pane.surface);
                    *self.presented_workbench.borrow_mut() = Some(id.clone());
                } else {
                    crate::preview_host::reposition_for(&key);
                }
            } else {
                crate::preview_host::dismiss_for(&key);
            }
        }
        if active_workbench.is_none() {
            *self.presented_workbench.borrow_mut() = None;
        }

        // The chat drawer reparents `conversation.root` into the active workbench's
        // bounded slot — the view itself is never rebuilt, only the request on the
        // box that holds it changes.
        let want_drawer = self.chat_drawer.get()
            && active_workbench.as_ref().is_some_and(|id| {
                self.pane_spec(id).is_some_and(|spec| spec.allow_chat_drawer)
            });
        let conv = self.conversation.root.clone();
        let drawer_owner = self.drawer_owner.borrow().clone();
        if want_drawer {
            if drawer_owner.as_deref() != active_workbench.as_deref() {
                if let Some(old) = drawer_owner {
                    if let Some(pane) = self.pane(&old) {
                        pane.drawer.remove(&conv);
                        pane.drawer.set_visible(false);
                    }
                } else {
                    // First opening: the conversation still lives in the stack.
                    self.stack.remove(&conv);
                }
                if let Some(pane) = active_workbench.as_ref().and_then(|id| self.pane(id)) {
                    pane.drawer.pack_start(&conv, true, true, 0);
                    pane.drawer.set_visible(true);
                }
                *self.drawer_owner.borrow_mut() = active_workbench.clone();
            }
            conv.set_visible(true);
        } else if let Some(old) = drawer_owner {
            if let Some(pane) = self.pane(&old) {
                pane.drawer.remove(&conv);
                pane.drawer.set_visible(false);
                pane.drawer.set_size_request(spec::CHAT_DRAWER_REST_WIDTH, -1);
            }
            self.stack.add_named(&conv, "conversation");
            conv.set_size_request(-1, -1);
            conv.set_halign(gtk::Align::Fill);
            *self.drawer_owner.borrow_mut() = None;
        }
        let conv_in_drawer = self.drawer_owner.borrow().is_some();
        // The composer has to shrink with the column it was moved into; its pill
        // labels are the whole reason an earlier cap on the slot did nothing.
        self.chat_composer.set_compact(conv_in_drawer);
        // The toggle reads as engaged from the state that moved the view, not from
        // the click: a pending draft opens the drawer on its own (§3.4). The same
        // pass re-asserts which drawer is visible — only the owner's, and never
        // an empty one, whatever a `show_all` did on the way here.
        for (id, pane) in &panes {
            let owner = self.drawer_owner.borrow().as_deref() == Some(id.as_str());
            if let Some(toggle) = &pane.chat_toggle {
                let ctx = toggle.style_context();
                if owner {
                    ctx.add_class("eb-workbench-chat-on");
                } else {
                    ctx.remove_class("eb-workbench-chat-on");
                }
            }
            if pane.drawer.is_visible() != owner {
                pane.drawer.set_visible(owner);
            }
        }

        // GtkStack measures every *visible* child, so leaving the landing
        // column's 800px minimum on screen would stop the conversation pane
        // shrinking to its measured 580. Only the current route stays visible.
        self.welcome.root.set_visible(shown == "welcome");
        self.conversation.root.set_visible(shown == "conversation" || conv_in_drawer);
        self.unbuilt_root.set_visible(shown == "unbuilt");
        for (id, pane) in &panes {
            pane.root.set_visible(shown == format!("workbench:{id}"));
        }
        self.stack.set_visible_child_name(shown.as_str());
        if std::env::var_os("EB_DEBUG").is_some() {
            eprintln!(
                "refresh: stack={:?}",
                self.stack.visible_child_name().map(|name| name.to_string())
            );
        }

        // ---- artifact panel ----------------------------------------------
        let detail_started = std::time::Instant::now();
        // A `Read` row click previews one file in place of the tab strip; the
        // preview only counts while it still belongs to the open task.
        let current_task = match &app.route {
            Route::Task(index) => Some(*index),
            _ => None,
        };
        let has_artifact = artifact.is_some();
        let mut preview = app
            .tool_preview
            .clone()
            .filter(|_| app.tool_preview_task == current_task);
        let mut has_docs = session_has_docs();
        // The V1 registry rows and the task's current reading feed the files
        // page. Rows are small; the reading borrows the store.
        let file_rows: Vec<eb_api::reading::FileRow> = current_task
            .map(|index| app.artifact_file_rows(index))
            .unwrap_or_default();
        let has_reading = current_task
            .is_some_and(|index| app.tasks.get(index).is_some_and(|task| task.reading.is_some()));
        let has_files = !file_rows.is_empty() || has_reading;
        let mut open = detail_should_open(
            app.detail_visible,
            has_artifact,
            app.preview_mode,
            current_task.is_some(),
            has_docs,
            preview.is_some(),
            has_files,
        ) && !workbench_takeover;
        let was_open = self.detail.root.is_visible();
        if open && !was_open {
            // present() reads the body allocation. A hidden panel reports
            // 0×0 and returns without creating the host. Show it first;
            // size-allocate retries if this show has not allocated yet.
            self.detail.root.set_visible(true);
        }
        // The files page is native UI: while it owns the body the web view
        // stays hidden even in WebView mode.
        let files_page = detail::page(&self.detail) == detail::PanelPage::Files;
        let mut show_webview =
            open && app.preview_mode == PreviewMode::WebView && has_docs && !files_page;
        if show_webview {
            detail::detach_native_body(&self.detail);
            if let Some(reason) = crate::preview_host::take_fallback() {
                drop(app);
                {
                    let mut app = store.borrow_mut();
                    crate::preview_host::fall_back_to_native(&mut app, &reason);
                }
                app = store.borrow();
                show_webview = false;
                preview = app
                    .tool_preview
                    .clone()
                    .filter(|_| app.tool_preview_task == current_task);
                has_docs = session_has_docs();
                open = detail_should_open(
                    app.detail_visible,
                    has_artifact,
                    app.preview_mode,
                    current_task.is_some(),
                    has_docs,
                    preview.is_some(),
                    has_files,
                ) && !workbench_takeover;
            } else {
                if let Some(settings) = gtk::Settings::default() {
                    crate::preview_web_server::set_theme_dark_shared(
                        settings.is_gtk_application_prefer_dark_theme(),
                    );
                }
                arm_ready_timeout(store.clone(), self.refresher.clone());
                crate::preview_host::wake();
            }
        }
        if let Some(page) = auto_page(
            detail::page(&self.detail),
            open,
            has_files,
            has_artifact,
            preview.is_some(),
            show_webview,
        ) {
            detail::set_page(&self.detail, page);
        }
        let files_page = matches!(
            detail::page(&self.detail),
            detail::PanelPage::Files
                | detail::PanelPage::Review
                | detail::PanelPage::Delivery
        );
        if show_webview {
            // The host was presented above. The native editor stays detached.
        } else if open {
            if detail::page(&self.detail) == detail::PanelPage::Review {
                let reviews = current_task
                    .map(|index| app.review_files(index))
                    .unwrap_or_default();
                detail::fill_review(&self.detail, &reviews);
                detail::show_host(&self.detail, false);
            } else if detail::page(&self.detail) == detail::PanelPage::Delivery {
                let rows = current_task
                    .map(|index| app.delivery_rows(index))
                    .unwrap_or_default();
                let report = self.delivery_report.borrow();
                let report = report
                    .as_ref()
                    .filter(|(task, _)| Some(*task) == current_task)
                    .map(|(_, report)| report);
                detail::fill_delivery(&self.detail, &rows, report);
                detail::show_host(&self.detail, false);
            } else if files_page {
                let current_reading =
                    current_task.and_then(|index| app.reading(index));
                detail::fill_files(&self.detail, &file_rows, current_reading);
                detail::show_host(&self.detail, false);
            } else {
            detail::show_native_chrome(&self.detail);
            // The tab strip shows every file the task has written; the
            // newest one arrives selected. A preview replaces the strip with
            // just the one file the user asked for.
            let files: Vec<crate::model::Artifact> = if let Some(preview) = preview {
                vec![preview]
            } else {
                let files = match &app.route {
                    Route::Task(index) => app
                        .tasks
                        .get(*index)
                        .map(|task| task.artifacts.as_slice())
                        .unwrap_or_default(),
                    _ => &[][..],
                };
                if files.is_empty() {
                    match &app.route {
                        Route::Task(index) => app
                            .tasks
                            .get(*index)
                            .and_then(|task| task.artifact.clone())
                            .into_iter()
                            .collect(),
                        _ => Vec::new(),
                    }
                } else {
                    files.to_vec()
                }
            };
            detail::fill(&self.detail, &files);
            // A card click named the tab it wants; `fill` above has already
            // settled the file list, so the pick lands on top of it.
            if let Some(index) = artifact_select {
                detail::select(&self.detail, index);
            }
            // `fill` ends in `show_all`, which would reveal a host hidden
            // earlier. Hide it after the native editor is in place.
            detail::show_host(&self.detail, false);
            }
        } else {
            detail::show_host(&self.detail, false);
        }
        self.detail.root.set_visible(open);
        if open && !was_open {
            // The panel just uncovered a region of the toplevel window. On
            // some vendor X stacks (UOS/Kylin) that exposure is only partly
            // repainted — conversation widgets ghosted through the panel.
            // One full-window redraw settles the whole frame at once; it
            // runs once per toggle, never per scroll step.
            self.window.queue_draw();
        }
        // The toggle is always on the topbar (capture 1); only its tooltip
        // follows the panel state.
        self.conversation
            .artifact_button
            .set_tooltip_text(Some(if open {
                "Close right panel ⇧⌘B"
            } else {
                "Open right panel ⇧⌘B"
            }));

        // ---- panes --------------------------------------------------------
        self.sidebar.root.set_visible(app.sidebar_visible);
        let reveals = self.reveals.borrow().clone();
        for button in &reveals {
            button.set_visible(!app.sidebar_visible);
        }

        // The panel's own content minimum is what GtkPaned clamps the sash to.
        // Reading it here — after `detail::fill` rebuilt the tab strip — lets the
        // sash and the message margins agree: at a 1082px window the sash really
        // lands on 750, and centring the messages for 804 let the bubbles spill
        // past the divider into the panel.
        // A maximised panel owns everything right of the sidebar. Hiding the
        // stack takes the conversation's intrinsic minimum (the chat editor's
        // text view plus the composer's padding) out of the inner paned, so
        // the outer sash can reach the sidebar edge instead of being clamped
        // ~600px in. Without this the panel only gains the panel's own minimum
        // and the conversation stays a narrow, clipped column.
        let covers = open && app.detail_maximised;
        self.stack.set_visible(!covers);
        self.sash_pin.set(covers.then_some(sidebar));
        let pending = current_task
            .and_then(|index| app.tasks.get(index))
            .and_then(|task| task.pending_permission.as_ref());
        self.sync_permission_overlay(covers, pending);

        let panel_floor = if open {
            self.detail.root.preferred_width().0
        } else {
            0
        };
        detail_ms = Some(detail_started.elapsed().as_secs_f64() * 1000.0);
        let target_sash = outer_sash(width, sidebar, open, app.detail_maximised, panel_floor);

        // Reposition when the *settled* layout changed: a sash the user
        // dragged survives the next repaint. A refresh that runs before the
        // window's real allocation (the `EB_ARTIFACT` seed does) reports the
        // default or a zero size; latching the key then would swallow the one
        // reposition that matters, because the configure-event repaint sees an
        // unchanged key. So an unallocated width positions but never latches.
        let settled = self.window.is_realized() && self.window.size().0 > 1;
        let layout = (
            app.sidebar_visible,
            open,
            app.detail_maximised,
            width,
            panel_floor,
        );
        let reposition = !settled || self.laid_out.get() != Some(layout);
        if reposition {
            self.positioning.set(true);
            self.inner.set_position(sidebar);
            self.outer.set_position(target_sash);
            self.positioning.set(false);
            if settled {
                self.laid_out.set(Some(layout));
            }
            if std::env::var_os("EB_DEBUG").is_some() {
                let (min_w, nat_w) = self.detail.root.preferred_width();
                let (cmin, cnat) = self.conversation.root.preferred_width();
                eprintln!(
                    "layout: width={width} open={open} maximised={} covers={covers} target={target_sash} pos={} detail_min={min_w} detail_nat={nat_w} conv_min={cmin} conv_nat={cnat} inner_min={} side={} stack={}",
                    app.detail_maximised,
                    self.outer.position(),
                    self.inner.preferred_width().0,
                    self.sidebar.root.allocation().width(),
                    self.stack.allocation().width(),
                );
            }
        }
        let mut sash = if reposition {
            target_sash
        } else {
            self.outer.position()
        };

        // The message column and the composer card centre themselves in the
        // pane the sash actually leaves: 500 wide with the panel open, 752
        // without it, and the 832/580 input area cap.
        //
        // The column is centred by its scroller — a content width plus `halign` —
        // because margins inside a viewport ratchet: see conversation.rs. The
        // composer is a direct child of the column, so margins are stable there.
        //
        // `max_content_width` only *truncates*, so a short transcript (the
        // artifact demo asks for 500 and draws 276) would leave the column at
        // its content's natural width. The width request on the column pins the
        // natural up to the design width. It costs nothing in shrinkability:
        // the scroller scrolls horizontally, so it advertises its own minimum
        // (`min_content_width`, 1) and never the child's.
        let apply_widths = |pane_width: i32| {
            // Inside a workbench drawer the conversation is a side column, not
            // the page. Left on the page math it still asks for its 752 column
            // and 832 input band plus centring margins, and a `size_request` on
            // the slot is only a floor — GTK3 has no max-width to refuse the
            // child. The plugin is what shrinks, which is the one failure mode a
            // screenshot of the pane cannot show.
            let drawer_width = conv_in_drawer.then(|| chat_drawer_width(pane_width));
            if let (Some(width), Some(owner)) =
                (drawer_width, self.drawer_owner.borrow().as_deref())
            {
                if let Some(pane) = self.pane(owner) {
                    pane.drawer.set_size_request(width, -1);
                }
            }
            let column_width = drawer_width.unwrap_or(pane_width);
            let message_width = adaptive_message_width(column_width, open);
            self.conversation
                .scroll
                .set_max_content_width(message_width);
            self.conversation
                .messages
                .set_size_request(message_width, -1);
            // The composer tracks the message column so a wide layout does not
            // leave the input card stranded at its own fixed width. The 80 is
            // the closed card's own padding band (832 area vs 752 column). In a
            // drawer the card fills the slot instead: centring it would only
            // ask the drawer for more width than it has.
            // The input band is the message column plus the measured 80px the
            // closed capture shows (832 vs 752), and never wider than the pane
            // it sits in — a wider request would push the pane's own minimum up
            // and take the sash away from the user.
            let input_width = match drawer_width {
                Some(width) => width,
                None => (message_width
                    + (spec::CHAT_INPUT_AREA_WIDTH_CLOSED - spec::MESSAGE_WIDTH_CLOSED))
                    .min(column_width),
            };
            let input_margin = ((column_width - input_width) / 2).max(0);
            self.chat_composer.root.set_margin_start(input_margin);
            self.chat_composer.root.set_margin_end(input_margin);
            if drawer_width.is_some() && std::env::var_os("EB_DEBUG").is_some() {
                // The number the drawer's request cannot enforce: GTK allocates
                // a non-expanding box its natural width, so this is what the
                // plugin is left competing with.
                eprintln!(
                    "drawer: slot={:?} conv={:?} margin={input_margin}",
                    drawer_width,
                    self.conversation.root.preferred_width(),
                );
            }
        };
        apply_widths(sash - sidebar);
        if settled && open && !covers {
            // GtkPaned clamps the sash to the left child's minimum width,
            // while a drag right can push the panel past its own minimum and
            // off the window. Lay out (and, on the right, clamp) from the
            // allocation the paned can really honour.
            let max_sash = (width - 1 - panel_floor).max(sidebar);
            let candidate = sash.min(max_sash);
            if candidate != sash {
                apply_widths(candidate - sidebar);
            }
            let inner_min = self.inner.preferred_width().0;
            let effective = effective_outer_sash(candidate, inner_min, sidebar, width, panel_floor);
            if effective != candidate {
                apply_widths(effective - sidebar);
            }
            sash = effective;
            if self.outer.position() != sash {
                self.positioning.set(true);
                self.outer.set_position(sash);
                self.positioning.set(false);
            }
        }
        if debug {
            eprintln!(
                "refresh: done in {:.1}ms (shown={shown} children={} sidebar={:.1} conv={:.1} detail={:.1})",
                started_at.elapsed().as_secs_f64() * 1000.0,
                self.conversation.messages.children().len(),
                sidebar_ms.unwrap_or_default(),
                conversation_ms.unwrap_or_default(),
                detail_ms.unwrap_or_default(),
            );
        }
    }
}

/// The chat drawer's share of a workbench pane: what the compacted conversation
/// asks for (`spec::CHAT_DRAWER_WIDTH_MAX`), but never more than half the pane, so
/// a plugin keeps the majority of its own surface at any window size. The half-pane
/// clamp is the tight end — on a narrow pane this returns *less* than
/// `spec::CHAT_DRAWER_REST_WIDTH`, which is the resting request of an empty drawer
/// and not a minimum for a mounted one. The request is a floor for GTK; the mount
/// leg asserts the allocation it actually produced.
fn chat_drawer_width(pane_width: i32) -> i32 {
    spec::CHAT_DRAWER_WIDTH_MAX.min(pane_width / 2 - spec::SASH)
}

/// The message column width for one pane width.
///
/// WorkBuddy's measured column is 752 wide with the artifact panel closed,
/// and that stays the geometry for every window the replica was captured
/// at (the selftest asserts it). But past twice the design width the fixed
/// column wastes most of the screen, so the column grows to two thirds of
/// the pane, capped at 1600 for readability.
///
/// With the panel open the column instead *fills* the pane it was given, minus
/// the measured gutters, and never drops under the captured 500 unless the pane
/// itself is narrower. That is what makes [`OPEN_DIALOG_COLUMN`] visible: a
/// 640px pane shows 560px of messages rather than 500px stranded in the middle
/// of it.
pub fn adaptive_message_width(pane_width: i32, panel_open: bool) -> i32 {
    let width = if panel_open {
        (pane_width - 2 * spec::MESSAGE_GUTTER)
            .max(spec::MESSAGE_WIDTH.min(pane_width))
            .min(spec::MESSAGE_WIDTH_CLOSED)
    } else if pane_width > 2 * spec::MESSAGE_WIDTH_CLOSED {
        ((pane_width * 2) / 3).clamp(spec::MESSAGE_WIDTH_CLOSED, 1600)
    } else {
        spec::MESSAGE_WIDTH_CLOSED.min(pane_width)
    };
    // A maximised panel hides the conversation pane (it is 0 wide for the
    // layout). The scroller's min_content_width is 1, and GtkScrolledWindow
    // rejects a max below it with a Gtk-CRITICAL; 1 is the narrowest honest
    // column here.
    width.max(1)
}

/// The dialog column's guaranteed width while the artifact panel is open.
///
/// The pane is not what a reader sees: at the captured 1440 window the
/// conversation pane was 579 wide but its message column only 500, so the panel
/// beside it read wider than the conversation. The floor is on the *column* —
/// 560px of messages plus the two measured gutters.
pub const OPEN_DIALOG_COLUMN: i32 = 560;

/// The panel's default share of the window while it is open, in percent. The
/// captured 580px is 40% of 1440; past that width the panel stops growing and
/// the conversation takes the slack, because the panel is a fixed reading pane.
pub const OPEN_PANEL_SHARE_PERCENT: i32 = 40;

/// The panel's default width while it is open: its captured share, capped at
/// [`OPEN_PANEL_SHARE_PERCENT`] of the window, and never so wide that the
/// conversation drops under [`OPEN_DIALOG_COLUMN`]. When the window cannot hold
/// both, the panel keeps its own content minimum — its header buttons must stay
/// reachable (§10-31) — and the dialog floor degrades instead.
///
/// This is a default, not a clamp: the message column's width request only
/// pins the natural width inside its scroller (which advertises a 1px minimum
/// of its own), so a user who drags the sash narrower keeps that width.
pub fn open_panel_width(width: i32, sidebar: i32, panel_floor: i32) -> i32 {
    let share_cap = width * OPEN_PANEL_SHARE_PERCENT / 100;
    let dialog_pane = OPEN_DIALOG_COLUMN + 2 * spec::MESSAGE_GUTTER;
    let room = (width - sidebar - dialog_pane).max(panel_floor);
    spec::ARTIFACT_PANEL_WIDTH.min(share_cap).min(room)
}

/// The outer sash for one layout state. The pane margins below are derived from
/// its return value, so the sash and the centring can never disagree.
///
/// The panel keeps its captured 580px share, capped at its share of the window
/// and by the conversation's dialog floor ([`open_panel_width`]); the
/// conversation column takes what the window has left, but never so little that
/// the message bubbles collapse (a 1100px window used to leave the message list
/// 1px wide).
fn outer_sash(width: i32, sidebar: i32, open: bool, maximised: bool, panel_floor: i32) -> i32 {
    if !open {
        width
    } else if maximised {
        // Maximised, the artifact panel keeps what the sidebar does not use
        // and the conversation column is squeezed to nothing.
        sidebar
    } else {
        (width - open_panel_width(width, sidebar, panel_floor))
            .max(sidebar + spec::CONVERSATION_MIN_WIDTH)
    }
}

/// The sash GtkPaned can actually allocate for a requested position.
///
/// GtkPaned clamps to the left child's minimum width and to the space the
/// right child's minimum leaves; the outer paned's left child is the sidebar
/// plus the visible main stack. A target the paned cannot honour must not
/// drive the message column either: otherwise the conversation is laid out as
/// if it had zero width while GTK still allocates its intrinsic minimum.
fn effective_outer_sash(
    requested: i32,
    inner_min: i32,
    sidebar: i32,
    width: i32,
    panel_floor: i32,
) -> i32 {
    let min_sash = inner_min.max(sidebar);
    let max_sash = (width - 1 - panel_floor).max(min_sash);
    requested.clamp(min_sash, max_sash)
}

/// Paint "this one is selected" onto a row of buttons. `None` clears every row,
/// which is what the capture shows while a task is open.
fn paint(buttons: &[gtk::Button], active: Option<usize>, class_name: &str) {
    for (index, button) in buttons.iter().enumerate() {
        let context = button.style_context();
        if Some(index) == active {
            context.add_class(class_name);
        } else {
            context.remove_class(class_name);
        }
    }
}

// ------------------------------------------------------------- action glue

/// Wrap a state mutation that takes no argument.
fn act0(store: &Store, refresher: &Refresher, change: impl Fn(&mut App) + 'static) -> Rc<dyn Fn()> {
    let store = store.clone();
    let refresher = refresher.clone();
    Rc::new(move || {
        change(&mut store.borrow_mut());
        refresher.request();
    })
}

/// Wrap a state mutation that takes one argument, so every handler repaints.
fn act1<A: 'static>(
    store: &Store,
    refresher: &Refresher,
    change: impl Fn(&mut App, A) + 'static,
) -> Rc<dyn Fn(A)> {
    let store = store.clone();
    let refresher = refresher.clone();
    Rc::new(move |argument: A| {
        change(&mut store.borrow_mut(), argument);
        refresher.request();
    })
}

fn act2<A: 'static, B: 'static>(
    store: &Store,
    refresher: &Refresher,
    change: impl Fn(&mut App, A, B) + 'static,
) -> Rc<dyn Fn(A, B)> {
    let store = store.clone();
    let refresher = refresher.clone();
    Rc::new(move |first: A, second: B| {
        change(&mut store.borrow_mut(), first, second);
        refresher.request();
    })
}

// ----------------------------------------------------------------- unbuilt

/// A placeholder for the nav rows whose screens are not built yet.
///
/// Showing a wrong-but-plausible screen would be worse than saying so.
fn unbuilt_pane(reveal: &Rc<dyn Fn()>) -> Unbuilt {
    let root = vbox(0);
    class(&root, "eb-content");

    let button = icon_button("▶", "eb-icon", "Show sidebar");
    hide_from_show_all(&button);
    button.connect_clicked({
        let reveal = reveal.clone();
        move |_| reveal()
    });

    let topbar = hbox(0);
    class(&topbar, "eb-content-topbar");
    topbar.pack_start(&button, false, false, 0);
    root.pack_start(&topbar, false, false, 0);

    let body = vbox(8);
    body.set_valign(gtk::Align::Center);
    body.set_halign(gtk::Align::Center);
    body.set_vexpand(true);

    let title = gtk::Label::new(Some(""));
    class(&title, "eb-unbuilt-title");
    body.pack_start(&title, false, false, 0);

    let note = gtk::Label::new(Some(
        "This screen is not built yet. EvoBuddy currently covers the landing page and \
         a task's conversation.",
    ));
    note.set_line_wrap(true);
    note.set_justify(gtk::Justification::Center);
    class(&note, "eb-unbuilt-note");
    body.pack_start(&note, false, false, 0);

    let info = vbox(4);
    info.set_halign(gtk::Align::Fill);
    info.set_hexpand(true);
    body.pack_start(&info, false, false, 0);

    root.pack_start(&body, true, true, 0);

    Unbuilt {
        root,
        title,
        note,
        info,
        body,
        reveal: button,
    }
}

/// One stack child per `WorkbenchSpec`: a slim topbar (sidebar reveal,
/// plugin title, optional chat-drawer toggle) over the web surface, plus a
/// bounded drawer slot the conversation view can move into.
///
/// The surface host is created once here. macOS overlays a `WKWebView` on
/// `surface`; Windows parents a WebView2 to a `DrawingArea`; Linux packs an
/// XEmbed `Socket` unless the web preview is off (`EB_PREVIEW=native`) or the
/// session has no X11 — anything else gets an honest notice instead of a
/// silently dead pane.
fn workbench_pane(
    spec: &WorkbenchSpec,
    reveal: &Rc<dyn Fn()>,
    chat_drawer: &Rc<Cell<bool>>,
    refresher: &Refresher,
) -> WorkbenchPane {
    let root = vbox(0);
    class(&root, "eb-content");

    let button = icon_button("▶", "eb-icon", "Show sidebar");
    hide_from_show_all(&button);
    button.connect_clicked({
        let reveal = reveal.clone();
        move |_| reveal()
    });

    let topbar = hbox(0);
    class(&topbar, "eb-content-topbar");
    topbar.pack_start(&button, false, false, 0);
    let title = gtk::Label::new(Some(&spec.nav_label));
    class(&title, "eb-workbench-title");
    topbar.pack_start(&title, false, false, 8);
    let spacer = gtk::Box::new(gtk::Orientation::Horizontal, 0);
    spacer.set_hexpand(true);
    topbar.pack_start(&spacer, true, true, 0);

    let chat_toggle = if spec.allow_chat_drawer {
        // ◫ is the conversation topbar's right-panel glyph, so "toggle the pane's
        // right-hand drawer" reads the same in both panes; BMP only, it must
        // render in the Kylin fonts too.
        let toggle = icon_button("◫", "eb-icon", "Toggle the chat drawer");
        toggle.style_context().add_class("eb-workbench-chat");
        toggle.connect_clicked({
            let chat_drawer = chat_drawer.clone();
            let refresher = refresher.clone();
            move |_| {
                chat_drawer.set(!chat_drawer.get());
                refresher.request();
            }
        });
        topbar.pack_end(&toggle, false, false, 0);
        Some(toggle)
    } else {
        None
    };
    root.pack_start(&topbar, false, false, 0);

    let body = hbox(0);
    body.set_vexpand(true);

    let surface = vbox(0);
    surface.set_hexpand(true);
    surface.set_vexpand(true);
    let key = crate::preview_host::SurfaceKey::workbench(&spec.id);
    #[cfg(windows)]
    {
        let anchor = gtk::DrawingArea::new();
        anchor.set_hexpand(true);
        anchor.set_vexpand(true);
        surface.pack_start(&anchor, true, true, 0);
        crate::preview_host::attach_for(key.clone(), anchor);
    }
    #[cfg(target_os = "linux")]
    // XEmbed needs the host itself on X11/XWayland (design §1.2). A pure-Wayland
    // session gets the honest notice (the L2 managed-window fallback is a
    // later milestone), never a socket that cannot adopt a plug.
    if preview_defaults_to_webview() && crate::preview_linux::x11_display() {
        let anchor = gtk::Socket::new();
        anchor.set_hexpand(true);
        anchor.set_vexpand(true);
        anchor.set_can_focus(true);
        surface.pack_start(&anchor, true, true, 0);
        crate::preview_host::attach_socket_for(key.clone(), anchor);
    } else {
        let note = gtk::Label::new(Some(
            "This workbench needs the XEmbed preview host.\n\
             Run EvoBuddy on an X11 session (GDK_BACKEND=x11); EB_PREVIEW=native turns it off.",
        ));
        note.set_line_wrap(true);
        note.set_justify(gtk::Justification::Center);
        surface.pack_start(&note, true, true, 0);
    }
    body.pack_start(&surface, true, true, 0);

    let surface_widget = surface.upcast::<gtk::Widget>();
    // Keep the web surface glued to the pane: retry a present that ran before
    // the pane had a size, and re-apply bounds on every allocation.
    {
        let key = key.clone();
        let anchor = surface_widget.clone();
        surface_widget.connect_size_allocate(move |_, _| {
            crate::preview_host::retry_present_for(&key, &anchor);
            crate::preview_host::reposition_for(&key);
        });
    }

    let drawer = vbox(0);
    drawer.set_size_request(spec::CHAT_DRAWER_REST_WIDTH, -1);
    drawer.set_hexpand(false);
    // `window.show_all()` runs *after* the startup panes are built, and a plain
    // `set_visible(false)` does not survive it: the empty drawer came back
    // visible, and the first click on a startup-discovered plugin presented the
    // surface beside a dead 420px strip. `no_show_all` is what survives.
    hide_from_show_all(&drawer);
    body.pack_start(&drawer.clone(), false, false, 0);

    root.pack_start(&body, true, true, 0);

    WorkbenchPane {
        root,
        surface: surface_widget,
        drawer,
        chat_toggle,
        reveal: button,
    }
}

/// Replace the active task's text turns with the retained dsh session's
/// projection once the session has a completed assistant message.
fn clear_children(container: &gtk::Box) {
    while let Some(child) = container.children().first() {
        container.remove(child);
    }
}

/// Hand a path the model already authorized and identity-checked to the OS
/// default app. argv array, never a shell string — a filename cannot
/// inject arguments.
fn spawn_external(path: &std::path::Path) -> Result<(), String> {
    #[cfg(target_os = "macos")]
    let program = "open";
    #[cfg(target_os = "windows")]
    let program = "explorer";
    #[cfg(all(unix, not(target_os = "macos")))]
    let program = "xdg-open";
    std::process::Command::new(program)
        .arg(path)
        .spawn()
        .map(|_| ())
        .map_err(|error| format!("could not open the file externally: {error}"))
}

fn fill_catalog(container: &gtk::Box, refresher: &Refresher, store: &Store) {
    container.set_hexpand(true);
    let (tab, query, filter) = {
        let app = store.borrow();
        (
            app.catalog_tab,
            app.catalog_query.clone(),
            app.catalog_filter,
        )
    };

    let header = hbox(10);
    for (index, label) in ["Experts", "Skills", "Connectors"].iter().enumerate() {
        let button = gtk::Button::with_label(label);
        class(
            &button,
            if index == tab {
                "eb-catalog-tab-active"
            } else {
                "eb-catalog-tab"
            },
        );
        let store = store.clone();
        let refresher = refresher.clone();
        button.connect_clicked(move |_| {
            store.borrow_mut().catalog_tab = index;
            refresher.request();
        });
        header.pack_start(&button, false, false, 0);
    }
    let spacer = gtk::Label::new(None);
    spacer.set_hexpand(true);
    header.pack_start(&spacer, true, true, 0);
    let search = gtk::Entry::new();
    search.set_width_chars(20);
    search.set_placeholder_text(Some(match tab {
        0 => "Search experts",
        2 => "Search connectors",
        _ => "Search skills",
    }));
    search.set_text(&query);
    let store_for_search = store.clone();
    let refresher_for_search = refresher.clone();
    search.connect_activate(move |entry| {
        store_for_search.borrow_mut().catalog_query = entry.text().to_string();
        refresher_for_search.request();
    });
    if tab == 2 {
        let custom = gtk::Button::with_label("Custom connectors");
        class(&custom, "eb-add-skill");
        let store = store.clone();
        let refresher = refresher.clone();
        custom.connect_clicked(move |_| open_add_connector(&store, &refresher, ""));
        header.pack_end(&custom, false, false, 0);
    } else if tab == 0 {
        let mine = gtk::Button::with_label("My Experts");
        class(&mine, "eb-add-skill");
        let store = store.clone();
        let refresher = refresher.clone();
        mine.connect_clicked(move |_| {
            let active = current_expert(&store).unwrap_or_default();
            store.borrow_mut().catalog_query = active;
            refresher.request();
        });
        header.pack_end(&mine, false, false, 0);
    } else {
        let add = gtk::Button::with_label("+ Add Skill");
        class(&add, "eb-add-skill");
        let store_for_add = store.clone();
        let refresher_for_add = refresher.clone();
        add.connect_clicked(move |_| open_add_skill(&store_for_add, &refresher_for_add));
        header.pack_end(&add, false, false, 0);
        let installed = gtk::Label::new(Some(&format!(
            "Installed ({})",
            crate::catalog::skills().len()
        )));
        class(&installed, "eb-catalog-count");
        header.pack_end(&installed, false, false, 0);
    }
    header.pack_end(&search, false, false, 0);
    container.pack_start(&header, false, false, 0);

    // Experts and skills are per-task now; say which task the buttons below
    // will change, so "Use" is not mistaken for a global switch.
    if tab != 2 {
        let scope = gtk::Label::new(Some(&catalog_scope(store)));
        scope.set_xalign(0.0);
        scope.set_ellipsize(gtk::pango::EllipsizeMode::End);
        class(&scope, "eb-skill-meta");
        container.pack_start(&scope, false, false, 0);
    }
    if tab == 0 {
        let tier_scope = gtk::Label::new(Some(
            "Expert tiers restrict Custom Model built-in tools only; ACP/dsh agents bring their own tools.",
        ));
        tier_scope.set_xalign(0.0);
        tier_scope.set_line_wrap(true);
        class(&tier_scope, "eb-skill-meta");
        container.pack_start(&tier_scope, false, false, 0);
    }

    let divider = gtk::Separator::new(gtk::Orientation::Horizontal);
    divider.set_margin_top(10);
    divider.set_margin_bottom(12);
    container.pack_start(&divider, false, false, 0);

    match tab {
        0 => fill_experts(container, store, refresher, &query),
        2 => fill_connectors(container, store, refresher, &query),
        _ => fill_skills(container, store, refresher, &query, filter),
    }
}

/// The route the next turn will use: the open task's override, else the
/// process default. Pages that only work on some routes read this.
fn next_route(store: &Store) -> String {
    let app = store.borrow();
    let override_route = app
        .active_task
        .and_then(|index| app.tasks.get(index))
        .and_then(|task| task.agent_route.as_deref());
    crate::router::effective_route(override_route)
}

/// A one-line description of which conversation the catalog's expert/skill
/// buttons apply to.
fn catalog_scope(store: &Store) -> String {
    let app = store.borrow();
    match app.active_task.and_then(|index| app.tasks.get(index)) {
        Some(task) => format!("Applies to this conversation: {}", task.title),
        None => "Applies to new conversations (no conversation open)".to_string(),
    }
}

/// The expert in force for the next turn. Once a task's context is seeded its
/// own choice wins (including "none"); otherwise the process default shows.
fn current_expert(store: &Store) -> Option<String> {
    let app = store.borrow();
    match app.active_task.and_then(|index| app.tasks.get(index)) {
        Some(task) if task.context_seeded => task.expert.clone(),
        _ => crate::catalog::active_expert().map(str::to_string),
    }
}

/// The skill names enabled for the next turn.
fn current_skills(store: &Store) -> Vec<String> {
    let app = store.borrow();
    match app.active_task.and_then(|index| app.tasks.get(index)) {
        Some(task) if task.context_seeded => task.skills.clone().unwrap_or_default(),
        _ => crate::catalog::enabled_skill_names(),
    }
}

/// Seed a task from the process defaults before the user changes it, so the
/// first edit is a delta on what the task would otherwise have used.
fn seed_task_context(task: &mut crate::model::Task) {
    if !task.context_seeded {
        task.expert = crate::catalog::active_expert().map(str::to_string);
        task.skills = Some(crate::catalog::enabled_skill_names());
        task.context_seeded = true;
    }
}

/// Apply an expert to the open task; with no task open it changes the default
/// that the next task inherits.
fn set_expert_for_current(store: &Store, name: Option<&str>) {
    let mut app = store.borrow_mut();
    let index = app.active_task;
    match index.and_then(|index| app.tasks.get_mut(index)) {
        Some(task) => {
            seed_task_context(task);
            task.expert = name.map(str::to_string);
        }
        None => crate::catalog::set_expert(name),
    }
    drop(app);
    crate::state::save(store);
}

/// Toggle a skill on the open task; with no task open it changes the default.
fn toggle_skill_for_current(store: &Store, name: &str) {
    let mut app = store.borrow_mut();
    let index = app.active_task;
    match index.and_then(|index| app.tasks.get_mut(index)) {
        Some(task) => {
            seed_task_context(task);
            let list = task.skills.get_or_insert_with(Vec::new);
            match list.iter().position(|entry| entry == name) {
                Some(position) => {
                    list.remove(position);
                }
                None => list.push(name.to_string()),
            }
        }
        None => {
            drop(app);
            crate::catalog::toggle(name);
            return;
        }
    }
    drop(app);
    crate::state::save(store);
}

fn fill_experts(container: &gtk::Box, store: &Store, refresher: &Refresher, query: &str) {
    let (category, teams, sort) = {
        let app = store.borrow();
        (app.expert_category, app.expert_teams, app.catalog_filter)
    };
    let categories = [
        "All",
        "Engineering",
        "Data & AI",
        "Product Design",
        "Content & Creative",
        "Sales & Business",
        "Operations",
        "Marketing & Growth",
    ];
    let section = hbox(10);
    let experts_tab = gtk::Button::with_label("Experts");
    class(
        &experts_tab,
        if teams {
            "eb-catalog-tab"
        } else {
            "eb-catalog-tab-active"
        },
    );
    let teams_tab = gtk::Button::with_label("Expert Teams");
    class(
        &teams_tab,
        if teams {
            "eb-catalog-tab-active"
        } else {
            "eb-catalog-tab"
        },
    );
    for (active, set) in [(false, false), (true, true)] {
        let button = if active {
            teams_tab.clone()
        } else {
            experts_tab.clone()
        };
        let store = store.clone();
        let refresher = refresher.clone();
        button.connect_clicked(move |_| {
            store.borrow_mut().expert_teams = set;
            refresher.request();
        });
    }
    section.pack_start(&experts_tab, false, false, 0);
    section.pack_start(&teams_tab, false, false, 0);
    let spacer = gtk::Label::new(None);
    spacer.set_hexpand(true);
    section.pack_start(&spacer, true, true, 0);
    let sort_box = hbox(6);
    for (index, label) in ["Recommended", "Hottest", "Newest"].iter().enumerate() {
        let button = gtk::Button::with_label(label);
        class(
            &button,
            if index == sort {
                "eb-chip-active"
            } else {
                "eb-chip"
            },
        );
        let store = store.clone();
        let refresher = refresher.clone();
        button.connect_clicked(move |_| {
            store.borrow_mut().catalog_filter = index;
            refresher.request();
        });
        sort_box.pack_start(&button, false, false, 0);
    }
    section.pack_end(&sort_box, false, false, 0);
    container.pack_start(&section, false, false, 0);
    if teams {
        let empty = gtk::Label::new(Some("No expert teams yet. Teams will appear here."));
        empty.set_xalign(0.0);
        class(&empty, "eb-skill-meta");
        container.pack_start(&empty, false, false, 0);
        return;
    }

    let hero_row = gtk::Grid::new();
    hero_row.set_column_spacing(10);
    hero_row.set_row_spacing(10);
    hero_row.set_column_homogeneous(true);
    let heroes = [
        ("Content Creation", "content", "Content Creator"),
        ("Investment Analysis", "data", "Data Analytics Reporter"),
        ("Small Business", "business", "Project Manager"),
        ("E-commerce Operations", "ecommerce", "Frontend Developer"),
    ];
    for (index, (title, class_name, expert)) in heroes.iter().enumerate() {
        let card = vbox(4);
        class(&card, "eb-expert-hero");
        class(&card, class_name);
        let title = gtk::Label::new(Some(title));
        title.set_xalign(0.0);
        class(&title, "eb-expert-hero-title");
        card.pack_start(&title, false, false, 0);
        let name = gtk::Label::new(Some(*expert));
        name.set_xalign(0.0);
        class(&name, "eb-skill-meta");
        card.pack_start(&name, false, false, 0);
        let button = gtk::Button::with_label("Explore");
        button.set_halign(gtk::Align::Start);
        let target = match *class_name {
            "content" => 4,
            "data" => 2,
            "business" => 6,
            _ => 5,
        };
        let store = store.clone();
        let refresher = refresher.clone();
        button.connect_clicked(move |_| {
            store.borrow_mut().expert_category = target;
            store.borrow_mut().expert_teams = false;
            refresher.request();
        });
        card.pack_start(&button, false, false, 0);
        hero_row.attach(&card, index as i32, 0, 1, 1);
    }
    container.pack_start(&hero_row, false, false, 0);

    let chips = hbox(6);
    for (index, label) in categories.iter().enumerate() {
        let button = gtk::Button::with_label(label);
        class(
            &button,
            if index == category {
                "eb-chip-active"
            } else {
                "eb-chip"
            },
        );
        let store = store.clone();
        let refresher = refresher.clone();
        button.connect_clicked(move |_| {
            store.borrow_mut().expert_category = index;
            refresher.request();
        });
        chips.pack_start(&button, false, false, 0);
    }
    container.pack_start(&chips, false, false, 0);

    let query = query.to_ascii_lowercase();
    let mut experts: Vec<_> = crate::catalog::expert_cards()
        .iter()
        .filter(|expert| {
            let matches_category = category == 0 || expert.category == categories[category];
            let haystack = format!(
                "{} {} {}",
                expert.name,
                expert.description,
                expert.tags.join(" ")
            )
            .to_ascii_lowercase();
            matches_category && (query.is_empty() || haystack.contains(&query))
        })
        .collect();
    if sort == 2 {
        experts.sort_by(|a, b| b.name.cmp(a.name));
    }
    let grid = gtk::Grid::new();
    grid.set_column_spacing(12);
    grid.set_row_spacing(12);
    grid.set_column_homogeneous(true);
    let active = current_expert(store);
    for (index, expert) in experts.into_iter().enumerate() {
        let card = vbox(4);
        class(&card, "eb-skill-card");
        let head = hbox(8);
        let avatar = gtk::Label::new(Some(expert.avatar));
        class(&avatar, "eb-skill-icon");
        head.pack_start(&avatar, false, false, 0);
        let name = gtk::Label::new(Some(expert.name));
        name.set_xalign(0.0);
        class(&name, "eb-skill-title");
        head.pack_start(&name, true, true, 0);
        let selected = active.as_deref() == Some(expert.name);
        let use_button = gtk::Button::with_label(if selected { "Clear" } else { "Use" });
        let store_for_use = store.clone();
        let refresher_for_use = refresher.clone();
        use_button.connect_clicked(move |_| {
            if selected {
                set_expert_for_current(&store_for_use, None);
            } else {
                set_expert_for_current(&store_for_use, Some(expert.name));
            }
            refresher_for_use.request();
        });
        head.pack_end(&use_button, false, false, 0);
        let details = gtk::Button::with_label("Details");
        let store_for_details = store.clone();
        let refresher_for_details = refresher.clone();
        let name_for_details = expert.name;
        details.connect_clicked(move |_| {
            open_expert_detail(name_for_details, &store_for_details, &refresher_for_details)
        });
        head.pack_end(&details, false, false, 0);
        card.pack_start(&head, false, false, 0);
        let description = gtk::Label::new(Some(expert.description));
        description.set_xalign(0.0);
        description.set_line_wrap(true);
        class(&description, "eb-skill-meta");
        card.pack_start(&description, false, false, 0);
        let tags = hbox(4);
        for tag in expert.tags {
            let label = gtk::Label::new(Some(tag));
            class(&label, "eb-expert-tag");
            tags.pack_start(&label, false, false, 0);
        }
        card.pack_start(&tags, false, false, 0);
        grid.attach(&card, (index % 3) as i32, (index / 3) as i32, 1, 1);
    }
    container.pack_start(&grid, false, false, 0);
}

fn open_expert_detail(name: &str, store: &Store, refresher: &Refresher) {
    let Some(expert) = crate::catalog::expert_cards()
        .iter()
        .find(|expert| expert.name == name)
    else {
        return;
    };
    let window = gtk::Window::new(gtk::WindowType::Toplevel);
    window.set_title(expert.name);
    window.set_default_size(720, 640);
    window.set_modal(true);
    window.set_decorated(false);
    window.set_position(gtk::WindowPosition::Center);
    window.set_keep_above(true);
    let root = vbox(10);
    root.set_margin_top(20);
    root.set_margin_bottom(20);
    root.set_margin_start(24);
    root.set_margin_end(24);

    let header = hbox(14);
    let icon = gtk::Label::new(Some(expert.avatar));
    class(&icon, "eb-skill-detail-icon");
    header.pack_start(&icon, false, false, 0);
    let title_box = vbox(6);
    let title = gtk::Label::new(Some(&format!("{}  |  {}", expert.name, expert.role)));
    title.set_xalign(0.0);
    class(&title, "eb-skill-detail-title");
    title_box.pack_start(&title, false, false, 0);
    let selected = current_expert(store).as_deref() == Some(expert.name);
    let summon = gtk::Button::with_label(if selected { "Summoned" } else { "Summon" });
    summon.set_halign(gtk::Align::Start);
    class(&summon, "eb-add-skill");
    let summon_for_click = summon.clone();
    let store_for_summon = store.clone();
    let refresher_for_summon = refresher.clone();
    summon.connect_clicked(move |_| {
        if selected {
            set_expert_for_current(&store_for_summon, None);
            summon_for_click.set_label("Summon");
        } else {
            set_expert_for_current(&store_for_summon, Some(expert.name));
            summon_for_click.set_label("Summoned");
        }
        store_for_summon.borrow_mut().catalog_tab = 0;
        refresher_for_summon.request();
    });
    title_box.pack_start(&summon, false, false, 0);
    header.pack_start(&title_box, true, true, 0);
    let close = gtk::Button::with_label("×");
    class(&close, "eb-skill-detail-close");
    let window_for_close = window.clone();
    close.connect_clicked(move |_| window_for_close.close());
    header.pack_end(&close, false, false, 0);
    root.pack_start(&header, false, false, 0);

    let description = gtk::Label::new(Some(expert.description));
    description.set_xalign(0.0);
    description.set_line_wrap(true);
    class(&description, "eb-skill-detail-description");
    root.pack_start(&description, false, false, 0);
    let tags = hbox(6);
    for tag in expert.tags {
        let label = gtk::Label::new(Some(tag));
        class(&label, "eb-expert-tag");
        tags.pack_start(&label, false, false, 0);
    }
    root.pack_start(&tags, false, false, 0);
    root.pack_start(
        &gtk::Separator::new(gtk::Orientation::Horizontal),
        false,
        false,
        0,
    );

    let stats = hbox(12);
    for (value, label) in [
        (expert.version.to_string(), "Version"),
        ("No data".to_string(), "Usage"),
    ] {
        let column = vbox(2);
        column.set_hexpand(true);
        let value = gtk::Label::new(Some(&value));
        class(&value, "eb-skill-detail-stat");
        column.pack_start(&value, false, false, 0);
        let label = gtk::Label::new(Some(label));
        class(&label, "eb-skill-stats");
        column.pack_start(&label, false, false, 0);
        stats.pack_start(&column, true, true, 0);
    }
    root.pack_start(&stats, false, false, 0);
    root.pack_start(
        &gtk::Separator::new(gtk::Orientation::Horizontal),
        false,
        false,
        0,
    );

    let help = gtk::Label::new(Some("Expert can help with"));
    help.set_xalign(0.0);
    class(&help, "eb-catalog-section");
    root.pack_start(&help, false, false, 0);
    let status = gtk::Label::new(None);
    status.set_xalign(0.0);
    class(&status, "eb-skill-stats");
    for example in expert.examples {
        let row = hbox(8);
        let label = gtk::Label::new(Some(example));
        label.set_xalign(0.0);
        label.set_line_wrap(true);
        label.set_hexpand(true);
        row.pack_start(&label, true, true, 0);
        let copy = gtk::Button::with_label("Copy");
        let text = (*example).to_string();
        let status_for_copy = status.clone();
        copy.connect_clicked(move |_| {
            let clipboard = gtk::Clipboard::get(&gtk::gdk::SELECTION_CLIPBOARD);
            clipboard.set_text(&text);
            clipboard.store();
            status_for_copy.set_text("Copied to clipboard");
        });
        row.pack_end(&copy, false, false, 0);
        root.pack_start(&row, false, false, 0);
    }
    root.pack_start(&status, false, false, 0);

    let more = gtk::Label::new(Some("More"));
    more.set_xalign(0.0);
    class(&more, "eb-catalog-section");
    root.pack_start(&more, false, false, 0);
    let id = gtk::Label::new(Some(&format!(
        "ID: {}",
        crate::catalog::expert_identity(expert)
    )));
    id.set_xalign(0.0);
    class(&id, "eb-skill-meta");
    root.pack_start(&id, false, false, 0);

    window.add(&root);
    window.show_all();
}

fn fill_skills(
    container: &gtk::Box,
    store: &Store,
    refresher: &Refresher,
    query: &str,
    filter: usize,
) {
    let query = query.to_ascii_lowercase();
    let skills: Vec<_> = crate::catalog::skills_with_enabled(&current_skills(store))
        .into_iter()
        .filter(|skill| {
            let text = format!(
                "{} {} {}",
                skill.name,
                skill.description,
                skill.triggers.join(" ")
            )
            .to_ascii_lowercase();
            let matches_query = query.is_empty() || text.contains(&query);
            let matches_filter = match filter {
                1 => skill.source == "builtin",
                2 => skill.source == "user",
                3 => skill.enabled,
                _ => true,
            };
            matches_query && matches_filter
        })
        .collect();
    let chips = hbox(6);
    for (index, label) in ["All", "Built-in", "User", "Enabled"].iter().enumerate() {
        let button = gtk::Button::with_label(label);
        class(
            &button,
            if index == filter {
                "eb-chip-active"
            } else {
                "eb-chip"
            },
        );
        let store = store.clone();
        let refresher = refresher.clone();
        button.connect_clicked(move |_| {
            store.borrow_mut().catalog_filter = index;
            refresher.request();
        });
        chips.pack_start(&button, false, false, 0);
    }
    container.pack_start(&chips, false, false, 0);

    let featured: Vec<_> = skills
        .iter()
        .filter(|skill| skill.source == "builtin")
        .cloned()
        .collect();
    let recommended: Vec<_> = skills
        .iter()
        .filter(|skill| skill.source != "builtin")
        .cloned()
        .collect();
    if !featured.is_empty() {
        let label = gtk::Label::new(Some("Featured"));
        label.set_xalign(0.0);
        class(&label, "eb-catalog-section");
        container.pack_start(&label, false, false, 0);
        container.pack_start(&skill_grid(&featured, store, refresher), false, false, 0);
    }
    let label = gtk::Label::new(Some("Recommended"));
    label.set_xalign(0.0);
    class(&label, "eb-catalog-section");
    container.pack_start(&label, false, false, 0);
    if recommended.is_empty() {
        let empty = gtk::Label::new(Some(
            "No user skills yet. Use + Add Skill or create ~/.evobuddy/skills/<name>/SKILL.md.",
        ));
        empty.set_xalign(0.0);
        class(&empty, "eb-skill-meta");
        container.pack_start(&empty, false, false, 0);
    } else {
        container.pack_start(&skill_grid(&recommended, store, refresher), false, false, 0);
    }
}

fn skill_grid(skills: &[crate::catalog::Skill], store: &Store, refresher: &Refresher) -> gtk::Grid {
    let grid = gtk::Grid::new();
    grid.set_column_spacing(12);
    grid.set_row_spacing(12);
    grid.set_column_homogeneous(true);
    for (index, skill) in skills.iter().enumerate() {
        grid.attach(
            &skill_card(skill, store, refresher),
            (index % 3) as i32,
            (index / 3) as i32,
            1,
            1,
        );
    }
    grid
}

fn skill_card(skill: &crate::catalog::Skill, store: &Store, refresher: &Refresher) -> gtk::Box {
    let card = vbox(4);
    class(&card, "eb-skill-card");
    let badge = gtk::Label::new(Some(if skill.source == "builtin" {
        "BUILT-IN"
    } else {
        "USER"
    }));
    badge.set_xalign(0.0);
    class(&badge, "eb-skill-badge");
    card.pack_start(&badge, false, false, 0);
    let head = hbox(8);
    let icon = gtk::Label::new(Some(if skill.source == "builtin" {
        "◆"
    } else {
        "✦"
    }));
    class(&icon, "eb-skill-icon");
    head.pack_start(&icon, false, false, 0);
    let title = gtk::Label::new(Some(&skill.name));
    title.set_xalign(0.0);
    class(&title, "eb-skill-title");
    head.pack_start(&title, true, true, 0);
    let add = gtk::Button::with_label(if skill.enabled { "✓" } else { "+" });
    class(&add, "eb-skill-add");
    let name = skill.name.clone();
    let store_for_toggle = store.clone();
    let refresher_for_toggle = refresher.clone();
    add.connect_clicked(move |_| {
        toggle_skill_for_current(&store_for_toggle, &name);
        store_for_toggle.borrow_mut().catalog_tab = 1;
        refresher_for_toggle.request();
    });
    head.pack_end(&add, false, false, 0);
    card.pack_start(&head, false, false, 0);
    let description = gtk::Label::new(Some(&skill.description));
    description.set_xalign(0.0);
    description.set_line_wrap(true);
    description.set_max_width_chars(44);
    class(&description, "eb-skill-meta");
    card.pack_start(&description, false, false, 0);
    let meta = format!(
        "{} · {} · {} trigger{}",
        skill.source,
        if skill.enabled {
            "installed"
        } else {
            "available"
        },
        skill.triggers.len(),
        if skill.triggers.len() == 1 { "" } else { "s" }
    );
    let meta = gtk::Label::new(Some(&meta));
    meta.set_xalign(0.0);
    class(&meta, "eb-skill-stats");
    card.pack_start(&meta, false, false, 0);
    if let Some(error) = &skill.error {
        let error = gtk::Label::new(Some(error));
        error.set_xalign(0.0);
        class(&error, "eb-skill-error");
        card.pack_start(&error, false, false, 0);
    }
    let view = gtk::Button::with_label("Details");
    view.set_halign(gtk::Align::Start);
    let skill_for_view = skill.clone();
    let store_for_view = store.clone();
    let refresher_for_view = refresher.clone();
    view.connect_clicked(move |_| {
        open_skill_detail(skill_for_view.clone(), &store_for_view, &refresher_for_view)
    });
    card.pack_start(&view, false, false, 0);
    card
}

fn fill_connectors(container: &gtk::Box, store: &Store, refresher: &Refresher, query: &str) {
    let entries = crate::catalog::configured_connectors();
    let last_test = store.borrow().connector_test.clone();
    let query = query.to_ascii_lowercase();
    let mut cards: Vec<(String, String, String)> = crate::catalog::connector_cards()
        .iter()
        .filter(|card| {
            query.is_empty()
                || card.name.to_ascii_lowercase().contains(&query)
                || card.description.to_ascii_lowercase().contains(&query)
        })
        .map(|card| (card.name.into(), card.description.into(), card.icon.into()))
        .collect();
    for entry in &entries {
        if !cards.iter().any(|(existing, _, _)| existing == &entry.name)
            && (query.is_empty() || entry.name.to_ascii_lowercase().contains(&query))
        {
            cards.push((
                entry.name.clone(),
                entry
                    .error
                    .clone()
                    .unwrap_or_else(|| format!("{} connector", entry.transport)),
                "⚙".into(),
            ));
        }
    }
    let intro = gtk::Label::new(Some(
        "Connect tools and data sources. Connectors are validated and passed to ACP agents as mcpServers when a session starts.",
    ));
    intro.set_xalign(0.0);
    intro.set_line_wrap(true);
    class(&intro, "eb-catalog-intro");
    container.pack_start(&intro, false, false, 0);
    // The connector files only reach the ACP plugin. Say which route is in
    // force so a configured connector is not mistaken for a live tool.
    let route = next_route(store);
    let acp = route.starts_with("acp:");
    let route_note = gtk::Label::new(Some(&if acp {
        format!("Active route: {route} — connectors are injected per session.")
    } else {
        format!(
            "Connectors are ACP-only. The current route ({route}) does not receive them; switch to an ACP agent to use them."
        )
    }));
    route_note.set_xalign(0.0);
    route_note.set_line_wrap(true);
    class(
        &route_note,
        if acp {
            "eb-skill-source"
        } else {
            "eb-skill-error"
        },
    );
    container.pack_start(&route_note, false, false, 0);
    let grid = gtk::Grid::new();
    grid.set_column_spacing(12);
    grid.set_row_spacing(12);
    grid.set_column_homogeneous(true);
    for (index, (card_name, card_description, card_icon)) in cards.iter().enumerate() {
        let item = vbox(4);
        class(&item, "eb-skill-card");
        let head = hbox(8);
        let icon = gtk::Label::new(Some(card_icon));
        class(&icon, "eb-skill-icon");
        head.pack_start(&icon, false, false, 0);
        let name = gtk::Label::new(Some(card_name));
        name.set_xalign(0.0);
        class(&name, "eb-skill-title");
        head.pack_start(&name, true, true, 0);
        if let Some(entry) = entries.iter().find(|entry| &entry.name == card_name) {
            let status = if entry.error.is_some() {
                "Invalid"
            } else {
                "Configured"
            };
            let done = gtk::Label::new(Some(status));
            class(
                &done,
                if entry.error.is_some() {
                    "eb-skill-error"
                } else {
                    "eb-skill-source"
                },
            );
            head.pack_end(&done, false, false, 0);
            let test = gtk::Button::with_label("Test");
            let store = store.clone();
            let refresher = refresher.clone();
            let name = card_name.clone();
            test.connect_clicked(move |_| {
                // A connector handshake can take up to ten seconds (stdio) or
                // four (http). Running it here would stop the window painting
                // for that whole time, so the probe runs on a worker thread and
                // reports back through this panel's short poll.
                store.borrow_mut().connector_test = Some((name.clone(), "testing…".to_string()));
                refresher.request();
                let outcome: Arc<std::sync::Mutex<Option<(String, String)>>> =
                    Arc::new(std::sync::Mutex::new(None));
                {
                    let outcome = outcome.clone();
                    let probed = name.clone();
                    std::thread::Builder::new()
                        .name("evobuddy-connector-test".into())
                        .spawn(move || {
                            let result = crate::catalog::configured_connectors()
                                .into_iter()
                                .find(|entry| entry.name == probed)
                                .map(|entry| match entry.test() {
                                    Ok(message) => (probed.clone(), message),
                                    Err(message) => (probed.clone(), format!("failed: {message}")),
                                })
                                .unwrap_or_else(|| {
                                    (probed.clone(), "failed: connector is not configured".into())
                                });
                            *outcome.lock().unwrap() = Some(result);
                        })
                        .expect("spawn connector test");
                }
                let started = std::time::Instant::now();
                let poll_outcome = outcome.clone();
                let poll_store = store.clone();
                let poll_refresher = refresher.clone();
                let poll_name = name.clone();
                gtk::glib::timeout_add_local(std::time::Duration::from_millis(100), move || {
                    let mut app = poll_store.borrow_mut();
                    if let Some(result) = poll_outcome.lock().unwrap().take() {
                        app.connector_test = Some(result);
                        drop(app);
                        poll_refresher.request();
                        return gtk::glib::ControlFlow::Break;
                    }
                    if started.elapsed() > std::time::Duration::from_secs(30) {
                        app.connector_test = Some((
                            poll_name.clone(),
                            "failed: test is still running".to_string(),
                        ));
                        drop(app);
                        poll_refresher.request();
                        return gtk::glib::ControlFlow::Break;
                    }
                    gtk::glib::ControlFlow::Continue
                });
            });
            head.pack_end(&test, false, false, 0);
        } else {
            let add = gtk::Button::with_label("+");
            class(&add, "eb-skill-add");
            let store = store.clone();
            let refresher = refresher.clone();
            let name = card_name.clone();
            add.connect_clicked(move |_| open_add_connector(&store, &refresher, &name));
            head.pack_end(&add, false, false, 0);
        }
        item.pack_start(&head, false, false, 0);
        let description = gtk::Label::new(Some(card_description));
        description.set_xalign(0.0);
        description.set_line_wrap(true);
        class(&description, "eb-skill-meta");
        item.pack_start(&description, false, false, 0);
        if let Some((name, message)) = &last_test {
            if name == card_name {
                let result = gtk::Label::new(Some(message));
                result.set_xalign(0.0);
                result.set_line_wrap(true);
                class(
                    &result,
                    if message.starts_with("failed") {
                        "eb-skill-error"
                    } else {
                        "eb-skill-stats"
                    },
                );
                item.pack_start(&result, false, false, 0);
            }
        }
        grid.attach(&item, (index % 3) as i32, (index / 3) as i32, 1, 1);
    }
    container.pack_start(&grid, false, false, 0);
}

fn open_skill_view(title: &str, body: &str) {
    let window = gtk::Window::new(gtk::WindowType::Toplevel);
    window.set_title(title);
    window.set_default_size(620, 480);
    let view = gtk::TextView::new();
    view.set_editable(false);
    view.set_wrap_mode(gtk::WrapMode::Word);
    if let Some(buffer) = view.buffer() {
        buffer.set_text(body);
    }
    let scroll = gtk::ScrolledWindow::new(None::<&gtk::Adjustment>, None::<&gtk::Adjustment>);
    scroll.add(&view);
    window.add(&scroll);
    window.show_all();
}

fn open_skill_detail(skill: crate::catalog::Skill, store: &Store, refresher: &Refresher) {
    let window = gtk::Window::new(gtk::WindowType::Toplevel);
    window.set_title(&skill.name);
    window.set_default_size(720, 640);
    window.set_modal(true);
    window.set_decorated(false);
    window.set_position(gtk::WindowPosition::Center);
    window.set_keep_above(true);
    let root = vbox(10);
    root.set_margin_top(20);
    root.set_margin_bottom(20);
    root.set_margin_start(24);
    root.set_margin_end(24);

    let header = hbox(14);
    let icon = gtk::Label::new(Some("◆"));
    class(&icon, "eb-skill-detail-icon");
    header.pack_start(&icon, false, false, 0);
    let title_box = vbox(6);
    let title = gtk::Label::new(Some(&skill.name));
    title.set_xalign(0.0);
    class(&title, "eb-skill-detail-title");
    title_box.pack_start(&title, false, false, 0);
    let install = gtk::Button::with_label(if skill.enabled {
        "Installed"
    } else {
        "Install"
    });
    install.set_halign(gtk::Align::Start);
    class(&install, "eb-add-skill");
    let store_for_install = store.clone();
    let refresher_for_install = refresher.clone();
    let name = skill.name.clone();
    let install_for_click = install.clone();
    let was_enabled = skill.enabled;
    install.connect_clicked(move |_| {
        toggle_skill_for_current(&store_for_install, &name);
        install_for_click.set_label(if was_enabled { "Install" } else { "Installed" });
        store_for_install.borrow_mut().catalog_tab = 1;
        refresher_for_install.request();
    });
    title_box.pack_start(&install, false, false, 0);
    header.pack_start(&title_box, true, true, 0);
    let close = gtk::Button::with_label("×");
    class(&close, "eb-skill-detail-close");
    let window_for_close = window.clone();
    close.connect_clicked(move |_| window_for_close.close());
    header.pack_end(&close, false, false, 0);
    root.pack_start(&header, false, false, 0);

    let description = gtk::Label::new(Some(&skill.description));
    description.set_xalign(0.0);
    description.set_line_wrap(true);
    class(&description, "eb-skill-detail-description");
    root.pack_start(&description, false, false, 0);
    root.pack_start(
        &gtk::Separator::new(gtk::Orientation::Horizontal),
        false,
        false,
        0,
    );

    let stats = hbox(12);
    for (value, label) in [
        (skill.version.clone(), "Version"),
        ("No data".to_string(), "Usage"),
        ("No data".to_string(), "Installs"),
    ] {
        let column = vbox(2);
        column.set_hexpand(true);
        let value = gtk::Label::new(Some(&value));
        class(&value, "eb-skill-detail-stat");
        column.pack_start(&value, false, false, 0);
        let label = gtk::Label::new(Some(label));
        class(&label, "eb-skill-stats");
        column.pack_start(&label, false, false, 0);
        stats.pack_start(&column, true, true, 0);
    }
    root.pack_start(&stats, false, false, 0);
    root.pack_start(
        &gtk::Separator::new(gtk::Orientation::Horizontal),
        false,
        false,
        0,
    );

    let try_header = gtk::Label::new(Some("Try it like this"));
    try_header.set_xalign(0.0);
    class(&try_header, "eb-catalog-section");
    root.pack_start(&try_header, false, false, 0);
    let examples = if skill.examples.is_empty() {
        vec![
            format!("Use {} on the current task", skill.name),
            format!("Review this change with {}", skill.name),
        ]
    } else {
        skill.examples.clone()
    };
    let status = gtk::Label::new(None);
    status.set_xalign(0.0);
    class(&status, "eb-skill-stats");
    for example in examples {
        let row = hbox(8);
        let label = gtk::Label::new(Some(&example));
        label.set_xalign(0.0);
        label.set_hexpand(true);
        label.set_line_wrap(true);
        row.pack_start(&label, true, true, 0);
        let copy = gtk::Button::with_label("Copy");
        let example_for_copy = example.clone();
        let status_for_copy = status.clone();
        copy.connect_clicked(move |_| {
            let clipboard = gtk::Clipboard::get(&gtk::gdk::SELECTION_CLIPBOARD);
            clipboard.set_text(&example_for_copy);
            clipboard.store();
            status_for_copy.set_text("Copied to clipboard");
        });
        row.pack_end(&copy, false, false, 0);
        root.pack_start(&row, false, false, 0);
    }
    root.pack_start(&status, false, false, 0);

    let more = gtk::Label::new(Some("More"));
    more.set_xalign(0.0);
    class(&more, "eb-catalog-section");
    root.pack_start(&more, false, false, 0);
    let id = gtk::Label::new(Some(&format!("ID: {}", skill.id)));
    id.set_xalign(0.0);
    class(&id, "eb-skill-meta");
    root.pack_start(&id, false, false, 0);
    let instructions = gtk::Button::with_label("View instructions");
    let body = skill.body.clone();
    let title_text = skill.name.clone();
    instructions.connect_clicked(move |_| open_skill_view(&title_text, &body));
    root.pack_start(&instructions, false, false, 0);

    window.add(&root);
    window.show_all();
}

fn open_add_connector(store: &Store, refresher: &Refresher, preset: &str) {
    let window = gtk::Window::new(gtk::WindowType::Toplevel);
    window.set_title("Add Connector");
    window.set_default_size(480, 280);
    window.set_modal(true);
    let root = vbox(8);
    root.set_margin_top(16);
    root.set_margin_bottom(16);
    root.set_margin_start(16);
    root.set_margin_end(16);
    let name = gtk::Entry::new();
    name.set_placeholder_text(Some("Connector name"));
    name.set_text(preset);
    root.pack_start(&name, false, false, 0);
    let command = gtk::Entry::new();
    command.set_placeholder_text(Some("Command, e.g. npx"));
    root.pack_start(&command, false, false, 0);
    let args = gtk::Entry::new();
    args.set_placeholder_text(Some("Arguments, space separated"));
    root.pack_start(&args, false, false, 0);
    let error = gtk::Label::new(None);
    error.set_xalign(0.0);
    class(&error, "eb-skill-error");
    root.pack_start(&error, false, false, 0);
    let actions = hbox(8);
    let cancel = gtk::Button::with_label("Cancel");
    let create = gtk::Button::with_label("Add");
    actions.pack_end(&create, false, false, 0);
    actions.pack_end(&cancel, false, false, 0);
    root.pack_start(&actions, false, false, 0);
    window.add(&root);
    let window_for_cancel = window.clone();
    cancel.connect_clicked(move |_| window_for_cancel.close());
    let window_for_create = window.clone();
    let store = store.clone();
    let refresher = refresher.clone();
    create.connect_clicked(move |_| {
        match crate::catalog::create_connector(
            &name.text().to_string(),
            &command.text().to_string(),
            &args.text().to_string(),
        ) {
            Ok(_) => {
                store.borrow_mut().catalog_tab = 2;
                refresher.request();
                window_for_create.close();
            }
            Err(message) => error.set_text(&message),
        }
    });
    window.show_all();
}

fn open_add_skill(store: &Store, refresher: &Refresher) {
    let window = gtk::Window::new(gtk::WindowType::Toplevel);
    window.set_title("Add Skill");
    window.set_default_size(460, 220);
    window.set_modal(true);
    let root = vbox(8);
    root.set_margin_top(16);
    root.set_margin_bottom(16);
    root.set_margin_start(16);
    root.set_margin_end(16);
    let name = gtk::Entry::new();
    name.set_placeholder_text(Some("Skill name"));
    root.pack_start(&name, false, false, 0);
    let description = gtk::Entry::new();
    description.set_placeholder_text(Some("Description"));
    root.pack_start(&description, false, false, 0);
    let actions = hbox(8);
    let cancel = gtk::Button::with_label("Cancel");
    let create = gtk::Button::with_label("Create");
    actions.pack_end(&create, false, false, 0);
    actions.pack_end(&cancel, false, false, 0);
    root.pack_start(&actions, false, false, 0);
    window.add(&root);
    let window_for_cancel = window.clone();
    cancel.connect_clicked(move |_| window_for_cancel.close());
    let window_for_create = window.clone();
    let store = store.clone();
    let refresher = refresher.clone();
    create.connect_clicked(move |_| {
        let name = name.text().to_string();
        let description = description.text().to_string();
        if crate::catalog::create_skill(&name, &description).is_ok() {
            store.borrow_mut().catalog_tab = 1;
            refresher.request();
            window_for_create.close();
        }
    });
    window.show_all();
}

/// Open a task from a page that only holds the store (Library, search):
/// mirrors the sidebar's open path so the route, the model chip and the
/// preview stack all move together.
fn open_task_from_store(store: &Store, index: usize) {
    let mut app = store.borrow_mut();
    app.open_task(index);
    crate::preview_web_server::clear_stack();
    app.model = crate::router::menu_index(
        app.tasks
            .get(index)
            .and_then(|task| task.agent_route.as_deref()),
    );
}

fn fill_library(container: &gtk::Box, refresher: &Refresher, store: &Store) {
    let (section, query) = {
        let app = store.borrow();
        (app.library_section, app.library_query.clone())
    };
    let row = hbox(16);
    let sidebar = vbox(3);
    sidebar.set_size_request(210, -1);
    let search = gtk::Entry::new();
    search.set_placeholder_text(Some("Search library"));
    search.set_text(&query);
    let store_for_search = store.clone();
    let refresher_for_search = refresher.clone();
    search.connect_activate(move |entry| {
        store_for_search.borrow_mut().library_query = entry.text().to_string();
        refresher_for_search.request();
    });
    sidebar.pack_start(&search, false, false, 0);
    for (index, label) in ["Recent", "Local artifacts", "My Materials"]
        .iter()
        .enumerate()
    {
        let button = gtk::Button::with_label(label);
        class(
            &button,
            if index == section {
                "eb-library-nav-active"
            } else {
                "eb-library-nav"
            },
        );
        let store = store.clone();
        let refresher = refresher.clone();
        button.connect_clicked(move |_| {
            store.borrow_mut().library_section = index;
            refresher.request();
        });
        sidebar.pack_start(&button, false, false, 0);
    }
    row.pack_start(&sidebar, false, false, 0);

    let main = vbox(6);
    let title = gtk::Label::new(Some(match section {
        1 => "Local artifacts",
        2 => "My Materials",
        _ => "Recent",
    }));
    title.set_xalign(0.0);
    class(&title, "eb-page-title");
    main.pack_start(&title, false, false, 0);
    let tabs = hbox(8);
    for label in ["Recent visit", "Shared by me", "Shared with me"] {
        let label = gtk::Label::new(Some(label));
        class(&label, "eb-skill-source");
        tabs.pack_start(&label, false, false, 0);
    }
    main.pack_start(&tabs, false, false, 0);
    let header = hbox(0);
    for (label, width) in [
        ("Name", 360),
        ("Owner", 180),
        ("Location", 180),
        ("Recent visit", 140),
    ] {
        let label = gtk::Label::new(Some(label));
        label.set_xalign(0.0);
        label.set_size_request(width, -1);
        class(&label, "eb-skill-stats");
        header.pack_start(&label, false, false, 0);
    }
    main.pack_start(&header, false, false, 0);
    main.pack_start(
        &gtk::Separator::new(gtk::Orientation::Horizontal),
        false,
        false,
        0,
    );

    let tasks = store.borrow();
    let now = eb_api::model::unix_now();
    let mut added = 0;
    for (index, task) in tasks.tasks.iter().enumerate() {
        let workspace = task
            .workspace_id
            .as_deref()
            .and_then(|id| tasks.workspaces.iter().find(|workspace| workspace.id == id));
        // `category` decides which sidebar section the entry belongs to;
        // `location` is what the row shows, which is the real path when there
        // is one instead of a repeated category name.
        let (name, category, location) = if let Some(artifact) = &task.artifact {
            (
                artifact.name.clone(),
                "Local artifacts",
                "Local artifacts".to_string(),
            )
        } else if let Some(workspace) = workspace {
            (
                crate::workspace::display_name(workspace),
                "My Materials",
                workspace.root.clone(),
            )
        } else {
            continue;
        };
        if section == 1 && category != "Local artifacts" {
            continue;
        }
        if section == 2 && category != "My Materials" {
            continue;
        }
        let needle = query.to_ascii_lowercase();
        if !needle.is_empty()
            && !name.to_ascii_lowercase().contains(&needle)
            && !location.to_ascii_lowercase().contains(&needle)
        {
            continue;
        }
        let visited = task
            .updated_at
            .or_else(|| task.session_id.as_deref().and_then(session_timestamp))
            .map(|updated| sidebar_time(updated, now))
            .unwrap_or_else(|| "—".to_string());
        // A button, not a bare row: the entry opens its source task.
        let line = gtk::Button::new();
        line.set_relief(gtk::ReliefStyle::None);
        class(&line, "eb-library-row");
        let cells = hbox(0);
        for (value, width) in [
            (name, 360),
            ("Local".to_string(), 180),
            (location, 180),
            (visited, 140),
        ] {
            let label = gtk::Label::new(Some(&value));
            label.set_xalign(0.0);
            label.set_ellipsize(gtk::pango::EllipsizeMode::End);
            label.set_size_request(width, -1);
            label.set_tooltip_text(Some(&value));
            class(&label, "eb-skill-meta");
            cells.pack_start(&label, false, false, 0);
        }
        line.add(&cells);
        let store_for_open = store.clone();
        let refresher_for_open = refresher.clone();
        line.connect_clicked(move |_| {
            open_task_from_store(&store_for_open, index);
            refresher_for_open.request();
        });
        main.pack_start(&line, false, false, 0);
        main.pack_start(
            &gtk::Separator::new(gtk::Orientation::Horizontal),
            false,
            false,
            0,
        );
        added += 1;
    }
    if added == 0 {
        let empty = gtk::Label::new(Some("Nothing here yet."));
        empty.set_xalign(0.0);
        class(&empty, "eb-skill-meta");
        main.pack_start(&empty, false, false, 0);
    }
    row.pack_start(&main, true, true, 0);
    container.pack_start(&row, false, false, 0);
}

#[cfg(test)]
mod tests {
    use super::{adaptive_message_width, chat_drawer_width};

    /// The replica geometry must be untouched at captured window sizes, and
    /// wide panes must actually gain width instead of centering a 752px
    /// column in half a screen.
    #[test]
    fn message_column_widens_only_on_wide_panes() {
        // Captured sizes: 1440 window (pane 1160) stays at the design 752.
        assert_eq!(adaptive_message_width(1160, false), 752);
        assert_eq!(adaptive_message_width(1504, false), 752);
        // At and below the threshold the replica wins; a narrow pane clamps.
        assert_eq!(adaptive_message_width(1505, false), 1003);
        assert_eq!(adaptive_message_width(1640, false), 1093);
        // The 1600 readability cap holds on ultrawides.
        assert_eq!(adaptive_message_width(3160, false), 1600);
        // A pane too small for the design column shrinks with it.
        assert_eq!(adaptive_message_width(600, false), 600);
        // The artifact-open branch fills the pane it was given, minus the two
        // measured gutters, so the dialog is never stranded narrower than the
        // panel beside it; the captured 500 is now a floor, and the closed
        // design width is the cap.
        assert_eq!(adaptive_message_width(640, true), 560);
        assert_eq!(adaptive_message_width(1640, true), 752);
        // The captured 579px pane still shows its measured 500.
        assert_eq!(adaptive_message_width(579, true), 500);
        // A pane narrower than that shrinks with it.
        assert_eq!(adaptive_message_width(300, true), 300);
        // A maximised artifact panel leaves the conversation pane 0 wide;
        // the column must still satisfy the scroller's min_content_width of 1.
        assert_eq!(adaptive_message_width(0, true), 1);
        assert_eq!(adaptive_message_width(0, false), 1);
    }

    /// The drawer is a guest in a plugin's pane: it takes the width the compacted
    /// conversation needs and never more than half the pane. Without a cap the
    /// conversation's own natural width decides, which is what squeezed the plugin.
    #[test]
    fn chat_drawer_never_takes_more_than_half_the_pane() {
        use crate::spec;
        // The captured 1440 window gives a mounted plugin a 1159px pane.
        assert_eq!(chat_drawer_width(1159), spec::CHAT_DRAWER_WIDTH_MAX);
        // A wider window grows the surface, not the drawer.
        assert_eq!(chat_drawer_width(2400), spec::CHAT_DRAWER_WIDTH_MAX);
        // A narrow window cuts the drawer before it cuts the plugin in half.
        assert_eq!(chat_drawer_width(700), 346);
        // And that cut goes below the empty drawer's resting request, which is why
        // the rest width is not named a minimum: a mounted drawer may be narrower.
        assert!(chat_drawer_width(700) < spec::CHAT_DRAWER_REST_WIDTH);
        for pane in 700..=3200 {
            assert!(
                chat_drawer_width(pane) <= pane / 2,
                "a {pane}px pane gave the drawer {}px",
                chat_drawer_width(pane)
            );
        }
    }

    use super::*;
    use crate::model::PreviewMode;
    use crate::preview_web_server::PreviewText;

    #[test]
    fn webview_is_the_default_only_where_a_host_landed() {
        assert!(webview_default_for(true, None));
        assert!(webview_default_for(true, Some("webview")));
        assert!(!webview_default_for(true, Some("native")));
        assert!(!webview_default_for(false, None));
        assert!(webview_default_for(false, Some("webview")));
    }

    fn sample(bytes: &str, truncated: bool) -> PreviewText {
        PreviewText {
            bytes: bytes.as_bytes().to_vec(),
            truncated,
        }
    }

    #[test]
    fn native_read_writes_tool_preview_with_the_five_mib_notice() {
        let mut app = App::new();
        let task = app.begin_task("read notes").unwrap();
        store_tool_read(
            &mut app,
            task,
            std::path::Path::new("notes.md"),
            "notes.md".into(),
            &sample("hello", true),
        );
        let preview = app.tool_preview.expect("native read writes tool_preview");
        assert_eq!(preview.name, "notes.md");
        assert_eq!(preview.code, "hello\n… (truncated at 5 MiB)");
        assert_eq!(app.tool_preview_task, Some(task));
        assert!(app.detail_visible);
        assert!(!app.artifact_dismissed);
        assert_eq!(app.preview_mode, PreviewMode::Native);
    }

    #[test]
    fn webview_read_reuses_the_preview_id_and_skips_tool_preview() {
        let dir = std::env::temp_dir().join(format!("eb-tool-read-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("lib.rs");
        std::fs::write(&path, "fn old() {}").unwrap();

        let mut app = App::new();
        app.preview_mode = PreviewMode::WebView;
        let task = app.begin_task("read code").unwrap();
        crate::preview_web_server::clear_stack();
        store_tool_read(
            &mut app,
            task,
            &path,
            "lib.rs".into(),
            &sample("fn old() {}", false),
        );
        let view = crate::preview_web_server::session_view_shared().expect("session");
        let id = view.docs[0].id;
        assert!(app.tool_preview.is_none());
        assert!(app.tool_preview_task.is_none());

        std::fs::write(&path, "fn new() {}").unwrap();
        store_tool_read(
            &mut app,
            task,
            &path,
            "lib.rs".into(),
            &sample("fn new() {}", false),
        );
        let view = crate::preview_web_server::session_view_shared().expect("session");
        assert_eq!(view.docs.len(), 1);
        assert_eq!(view.docs[0].id, id);
        assert_eq!(view.active, Some(id));
        assert!(app.tool_preview.is_none());
        assert_eq!(app.preview_mode, PreviewMode::WebView);
        assert_eq!(
            view.docs[0].file_id,
            crate::preview_web_server::file_identity(&std::fs::File::open(&path).unwrap()).unwrap()
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn sticky_native_still_writes_tool_preview() {
        let mut app = App::new();
        app.preview_mode = PreviewMode::StickyNative;
        let task = app.begin_task("read").unwrap();
        store_tool_read(
            &mut app,
            task,
            std::path::Path::new("a.txt"),
            "a.txt".into(),
            &sample("body", false),
        );
        assert_eq!(app.tool_preview.unwrap().code, "body");
    }

    #[test]
    fn the_open_predicate_follows_the_mode() {
        assert!(detail_should_open(
            true,
            false,
            PreviewMode::WebView,
            true,
            true,
            false,
            false
        ));
        assert!(!detail_should_open(
            true,
            false,
            PreviewMode::WebView,
            true,
            false,
            true,
            false
        ));
        assert!(!detail_should_open(
            true,
            false,
            PreviewMode::WebView,
            false,
            true,
            false,
            false
        ));
        assert!(detail_should_open(
            true,
            true,
            PreviewMode::WebView,
            true,
            false,
            false,
            false
        ));
        assert!(detail_should_open(
            true,
            false,
            PreviewMode::Native,
            true,
            false,
            true,
            false
        ));
        assert!(!detail_should_open(
            true,
            false,
            PreviewMode::Native,
            true,
            true,
            false,
            false
        ));
        assert!(detail_should_open(
            true,
            false,
            PreviewMode::StickyNative,
            true,
            true,
            true,
            false
        ));
        assert!(!detail_should_open(
            false,
            true,
            PreviewMode::WebView,
            true,
            true,
            true,
            true
        ));
        // Registry files alone keep the panel open in every mode: the files
        // page is native UI and does not need an artifact or docs.
        assert!(detail_should_open(
            true,
            false,
            PreviewMode::WebView,
            true,
            false,
            false,
            true
        ));
        assert!(detail_should_open(
            true,
            false,
            PreviewMode::Native,
            true,
            false,
            false,
            true
        ));
    }

    #[test]
    fn sticky_fallback_uses_the_cache_and_refuses_a_different_file() {
        use crate::preview_host::sticky_fallback_text;
        use crate::preview_web_server::{FileId, ReadPreviewError};

        let id = FileId { dev: 1, ino: 1 };
        assert_eq!(
            sticky_fallback_text(Some(("hello".into(), true)), None, id, None),
            "hello\n… (truncated at 5 MiB)"
        );
        assert_eq!(
            sticky_fallback_text(None, Some(Ok(sample("body", false))), id, Some(id)),
            "body"
        );
        let changed = sticky_fallback_text(
            None,
            Some(Ok(sample("other", false))),
            id,
            Some(FileId { dev: 2, ino: 2 }),
        );
        assert_eq!(changed, "The file changed on disk and was not shown.");
        assert!(!changed.contains("other"));
        assert_eq!(
            sticky_fallback_text(None, Some(Err(ReadPreviewError::NotUtf8)), id, None,),
            "This file is not UTF-8 text."
        );
        assert_eq!(
            sticky_fallback_text(
                None,
                Some(Err(ReadPreviewError::Io(std::io::Error::new(
                    std::io::ErrorKind::NotFound,
                    "gone",
                )))),
                id,
                None,
            ),
            "This file is no longer available."
        );
    }

    /// The wide baseline is the captured share (ui-spec §4.4); below it the
    /// invented rule recorded in §10-31 applies, with one change: the open
    /// panel no longer takes its captured 580 at the 1440 window, because the
    /// dialog column beside it was then narrower than the panel (issue: 右栏
    /// 打开时对话区过瘦). `panel_floor` is the panel's live content minimum,
    /// 332 with the two-file tab strip the `EB_ARTIFACT` seed produces.
    #[test]
    fn the_outer_sash_holds_the_captured_share_then_the_two_floors() {
        let sidebar = spec::SIDEBAR_WIDTH;
        let panel = 332;
        let sash = |width: i32| outer_sash(width, sidebar, true, false, panel);
        assert_eq!(sash(1920), 1340, "the panel keeps 580 while there is room");
        assert_eq!(
            sash(1440),
            920,
            "the dialog column's 560+2x40 floor decides: panel 520"
        );
        assert_eq!(sash(1136), 804, "then the panel keeps its content minimum");
        assert_eq!(sash(1100), 768, "and keeps it as the window narrows");
        assert_eq!(
            sash(1082),
            750,
            "the number GtkPaned was clamping to anyway"
        );
        assert_eq!(sash(900), 568);
        assert_eq!(
            sash(800),
            sidebar + spec::CONVERSATION_MIN_WIDTH,
            "the conversation floor is the one that wins last"
        );
        assert_eq!(outer_sash(1440, sidebar, false, false, panel), 1440);
        assert_eq!(outer_sash(1440, sidebar, true, true, panel), sidebar);
        for width in (640..=1920).step_by(20) {
            let sash = sash(width);
            assert!(
                (sidebar..=width).contains(&sash),
                "width {width} put the sash at {sash}"
            );
        }
    }

    /// GtkPaned owns the final sash: a drag past the conversation's minimum
    /// or the panel's minimum is clamped, and the layout has to follow that
    /// allocation rather than the requested target.
    #[test]
    fn the_effective_sash_respects_the_children_gtk_measures() {
        let sidebar = spec::SIDEBAR_WIDTH;
        let width = spec::WINDOW_WIDTH;
        let panel_floor = 422;
        // Conversation minimum = sidebar 280 + chat minimum 616 + 1px handle.
        let inner_min = 897;
        assert_eq!(
            effective_outer_sash(920, inner_min, sidebar, width, panel_floor),
            920
        );
        assert_eq!(
            effective_outer_sash(700, inner_min, sidebar, width, panel_floor),
            897,
            "dragging left stops at the conversation's real minimum"
        );
        assert_eq!(
            effective_outer_sash(1100, inner_min, sidebar, width, panel_floor),
            1017,
            "dragging right stops at the panel's minimum"
        );
        assert_eq!(
            effective_outer_sash(sidebar, sidebar, sidebar, width, panel_floor),
            sidebar,
            "a hidden stack leaves only the sidebar as the left minimum"
        );
        assert_eq!(
            effective_outer_sash(100, 900, sidebar, 1082, 422),
            900,
            "when both floors do not fit, the left child wins as GTK does"
        );
    }

    /// The panel's default while open is the smallest of three caps: its
    /// captured share, 40% of the window, and whatever leaves the dialog column
    /// its floor. When the window cannot hold both floors the panel keeps its
    /// own — its header controls must stay reachable (§10-31).
    #[test]
    fn the_open_panel_default_holds_the_share_cap_and_the_dialog_floor() {
        let sidebar = spec::SIDEBAR_WIDTH;
        let floor = 332;
        assert_eq!(
            open_panel_width(1920, sidebar, floor),
            spec::ARTIFACT_PANEL_WIDTH,
            "room for everything: the captured share, unchanged"
        );
        assert_eq!(
            open_panel_width(1440, sidebar, floor),
            520,
            "the dialog column's floor decides at the captured window"
        );
        assert_eq!(
            open_panel_width(1136, sidebar, floor),
            floor,
            "too narrow for both: the panel keeps its content minimum"
        );
        for width in (640..=2400).step_by(20) {
            let panel = open_panel_width(width, sidebar, floor);
            let share_cap = width * OPEN_PANEL_SHARE_PERCENT / 100;
            assert!(
                panel <= share_cap,
                "width {width} gave the panel {panel}px, past its {share_cap}px share"
            );
            assert!(
                panel >= floor.min(share_cap),
                "width {width} squeezed the panel to {panel}px"
            );
        }
    }

    /// Local noon, `days` away from 2026-10-28, as a Unix second. Built through
    /// GLib so the ladder is tested against the machine's own calendar, which is
    /// the thing `Yesterday` depends on.
    fn local_noon(days: i32) -> u64 {
        let base = gtk::glib::DateTime::from_local(2026, 10, 28, 12, 0, 0.0)
            .expect("local noon on 2026-10-28");
        let moved = base.add_days(days).expect("shifting by whole days");
        moved.to_unix().max(0) as u64
    }

    #[test]
    fn the_sidebar_clock_walks_the_product_ladder() {
        let now = local_noon(0);
        let at = |secs: u64| sidebar_time(now - secs, now);
        assert_eq!(at(0), "Just now");
        assert_eq!(at(59), "Just now");
        assert_eq!(at(60), "1m");
        assert_eq!(at(3_599), "59m");
        assert_eq!(at(3_600), "1h");
        assert_eq!(at(86_399), "23h");
        // One calendar day back, whatever the clock says.
        assert_eq!(sidebar_time(local_noon(-1), now), "Yesterday");
        assert_eq!(sidebar_time(local_noon(-2), now), "2d");
        assert_eq!(sidebar_time(local_noon(-6), now), "6d");
        // Past a week the row shows a date instead of a count.
        assert_eq!(sidebar_time(local_noon(-8), now), "Oct 20");
        assert_eq!(sidebar_time(local_noon(-365), now), "25/10/28");
    }

    /// Issue #54 V1: a collapse is a visibility change, not a content change.
    /// The reopen has to land on the file the user collapsed on, and the
    /// panel has to stay shut until the user asks for it back.
    #[test]
    fn a_collapse_keeps_the_read_preview_and_the_reopen_restores_it() {
        let mut app = App::new();
        let task = app.begin_task("read notes").unwrap();
        store_tool_read(
            &mut app,
            task,
            std::path::Path::new("notes.md"),
            "notes.md".into(),
            &sample("hello", false),
        );

        collapse_detail(&mut app);
        assert!(!app.detail_visible, "the panel is closed");
        assert!(app.artifact_dismissed, "and stays closed for this task");
        assert_eq!(
            app.tool_preview.as_ref().map(|preview| preview.name.as_str()),
            Some("notes.md"),
            "the collapse must not drop the content the user was reading"
        );
        assert_eq!(app.tool_preview_task, Some(task));
        assert!(
            !detail_should_open(
                app.detail_visible,
                false,
                app.preview_mode,
                true,
                false,
                true,
                false
            ),
            "retained content must not resurface the panel on its own"
        );

        reopen_detail(&mut app);
        assert!(app.detail_visible, "the reopen claims the panel back");
        assert!(!app.artifact_dismissed);
        assert_eq!(
            app.tool_preview.as_ref().map(|preview| preview.name.as_str()),
            Some("notes.md"),
            "and shows the file the user collapsed on"
        );
    }

    /// A task whose only content is a reading has no written artifact, so the
    /// old reopen — which asked for `task.artifact` — never brought the panel
    /// back at all.
    #[test]
    fn a_task_with_only_a_reading_reopens_the_panel() {
        let dir = std::env::temp_dir().join(format!("eb-reopen-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let dir = dir.canonicalize().unwrap();
        std::fs::write(dir.join("notes.md"), "hello").unwrap();

        let mut app = App::new();
        app.workspaces.push(crate::model::Workspace {
            id: "w".into(),
            name: "w".into(),
            root: dir.display().to_string(),
            created_at: 0,
            updated_at: 0,
            state: crate::model::WorkspaceState::Kept,
        });
        let task = app.begin_task("read notes").unwrap();
        app.tasks[task].workspace_id = Some("w".into());
        app.open_reading(
            task,
            &dir.join("notes.md"),
            eb_api::reading::ReadIntent::Explicit,
            &eb_api::reading::FsBackend,
        );
        assert!(app.tasks[task].artifact.is_none(), "nothing was written");
        assert!(app.reading(task).is_some(), "but there is a reading");

        collapse_detail(&mut app);
        reopen_detail(&mut app);
        assert!(
            app.detail_visible,
            "a reading is content: the reopen must claim the panel"
        );
        assert_eq!(
            app.reading(task).unwrap().path,
            dir.join("notes.md"),
            "and the snapshot is still the one the user collapsed on"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The stay-closed half of V1: files arriving while the panel is collapsed
    /// must not pop it, and the reopen is what brings it back.
    #[test]
    fn a_collapsed_panel_is_not_popped_by_a_new_file() {
        let mut app = App::new();
        let task = app.begin_task("write").unwrap();
        collapse_detail(&mut app);
        app.apply_agent_event(
            task,
            eb_api::AgentEvent::Artifact {
                artifact: crate::model::Artifact {
                    name: "out.py".into(),
                    code: "x".into(),
                },
            },
        );
        assert!(!app.detail_visible, "stay closed until the user reopens");
        assert!(app.tasks[task].artifact.is_some(), "the file is recorded");

        reopen_detail(&mut app);
        assert!(app.detail_visible);
    }

    /// Page routing: a collapsed panel is never re-routed, so the reopen
    /// restores the page it was collapsed on; an open panel keeps the
    /// documented auto-selection.
    #[test]
    fn a_collapsed_panel_keeps_its_page_for_the_reopen() {
        use crate::detail::PanelPage;
        assert_eq!(
            auto_page(PanelPage::Files, false, false, false, false, false),
            None,
            "a closed panel keeps the page it was collapsed on"
        );
        assert_eq!(
            auto_page(PanelPage::Artifacts, false, true, false, false, false),
            None
        );
        assert_eq!(
            auto_page(PanelPage::Files, true, false, true, false, false),
            Some(PanelPage::Artifacts),
            "open: an empty registry drops the files page back"
        );
        assert_eq!(
            auto_page(PanelPage::Delivery, true, false, true, false, false),
            Some(PanelPage::Artifacts)
        );
        assert_eq!(
            auto_page(PanelPage::Artifacts, true, true, false, false, false),
            Some(PanelPage::Files),
            "open: files alone select the files page"
        );
        assert_eq!(
            auto_page(PanelPage::Artifacts, true, true, true, false, false),
            None,
            "an explicit toggle is not second-guessed"
        );
        assert_eq!(
            auto_page(PanelPage::Artifacts, true, true, false, true, false),
            None
        );
        assert_eq!(
            auto_page(PanelPage::Artifacts, true, true, false, false, true),
            None
        );
        assert_eq!(
            auto_page(PanelPage::Files, true, true, true, false, false),
            None
        );
        assert_eq!(
            auto_page(PanelPage::Review, true, false, true, false, false),
            None
        );
    }

    #[test]
    fn the_day_numbers_span_midnights_leaps_and_year_ends() {
        let day = |y, m, d| days_from_civil(y, m, d);
        assert_eq!(day(1970, 1, 1), 0, "the epoch is day zero");
        assert_eq!(day(2026, 10, 28) - day(2026, 10, 21), 7);
        assert_eq!(day(2024, 3, 1) - day(2024, 2, 28), 2, "2024 is a leap year");
        assert_eq!(day(2023, 3, 1) - day(2023, 2, 28), 1);
        assert_eq!(
            day(2026, 1, 1) - day(2025, 12, 31),
            1,
            "no gap at a year end"
        );
    }
}
