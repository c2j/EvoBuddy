//! Application state and the transitions between screens.
//!
//! This build has no agent behind it (`see ui-spec §9`), so a submitted prompt
//! is answered by whichever plugin provides [`super::AnswerSource`] — the
//! built-in demo agent — and the host hands the turn to [`App::submit_turns`].
//! That keeps the UI honest — nothing pretends a model replied on its own —
//! while still rendering the whole message vocabulary.

use std::cell::RefCell;
use std::path::{Path, PathBuf};
use std::rc::Rc;

use serde::{Deserialize, Serialize};

/// Shared, mutated state. GTK signal handlers are `'static`, so anything a
/// handler needs to read or write lives behind this handle rather than in a
/// builder's stack frame.
pub type Store = Rc<RefCell<App>>;

pub fn store(app: App) -> Store {
    Rc::new(RefCell::new(app))
}

/// The Work | Code segmented control.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Scene {
    Work,
    Code,
}

/// Which screen the content pane is showing.
#[derive(Clone, PartialEq, Eq, Debug)]
pub enum Route {
    /// The centred landing column (the product's `wb-home-route`).
    Welcome,
    /// A task's conversation, by index into [`App::tasks`].
    Task(usize),
    /// A nav row whose screen has not been built yet. Kept explicit so the UI
    /// can say so rather than silently showing the wrong thing.
    Unbuilt(&'static str),
    /// A plugin-declared workbench (`Contribs::workbenches`), keyed by
    /// `WorkbenchSpec::id`. The host mounts it as a web surface.
    Workbench(String),
}

/// A file the agent produced, shown in the artifact panel.
#[derive(Clone, Debug)]
pub struct Artifact {
    pub name: String,
    pub code: String,
}

/// How a Read preview is shown.
///
/// `Native` is the text view. `WebView` is the system web view on a platform
/// where that host exists. `StickyNative` stays on the text view after that
/// host fails. The documents themselves live in the preview session, not here.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PreviewMode {
    Native,
    WebView,
    StickyNative,
}

/// A named, persistent working environment that owns zero or more tasks and
/// provides the root in which their agents run. Paths are an implementation
/// detail of the workspace, never its identity.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Workspace {
    pub id: String,
    pub name: String,
    pub root: String,
    pub created_at: u64,
    pub updated_at: u64,
    pub state: WorkspaceState,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum WorkspaceState {
    Temporary,
    Kept,
}

/// A tool decision the transcript is waiting on. Transient: never saved,
/// cleared the moment the user answers (or the turn dies).
#[derive(Clone, Debug)]
pub struct PendingPermission {
    pub title: String,
    pub options: Vec<crate::PermissionOption>,
    pub responder: crate::PermissionResponder,
}

/// One conversation in the sidebar list.
#[derive(Debug)]
pub struct Task {
    pub title: String,
    /// Right-hand row meta: a duration once settled, empty while running.
    pub meta: String,
    pub turns: Vec<Turn>,
    pub artifact: Option<Artifact>,
    /// Every file the agent has written for this task, oldest first, one
    /// entry per name (a rewrite moves the file to the end with fresh
    /// content). The panel shows these as tabs; `artifact` stays the newest
    /// one so the open/reopen logic does not change.
    pub artifacts: Vec<Artifact>,
    /// The V1 file registry: every file reliably reported for this task,
    /// merged by canonical target path, with source facts, object state
    /// and per-object authorization. Runtime-only like `artifacts`.
    pub files: crate::files::FileRegistry,
    /// The V1 reading snapshot: the file the right panel is showing, the
    /// bytes actually read, its content version and the update hints.
    /// Runtime-only — a restart keeps nothing (issue #54).
    pub reading: Option<crate::reading::Reading>,
    /// The dsh Session backing this task, once the bridge has bound it.
    pub session_id: Option<String>,
    /// The external ACP session this task continues, once one is active or
    /// loaded from history. Kept separate from the dsh `session_id` so startup
    /// resume never mistakes an ACP id for a dsh session.
    pub acp_session_id: Option<String>,
    /// The Workspace this task belongs to. None means unassigned and shown
    /// under Tasks; the workspace owns the execution root.
    pub workspace_id: Option<String>,
    /// The Workspace the last turn actually ran in. Compared with the current
    /// `workspace_id` to sense a workspace/cwd rebuild. Persisted separately
    /// from `workspace_id` so a workspace switch done while idle is still
    /// visible on the next turn.
    pub last_workspace_id: Option<String>,
    /// Runtime-only: a restored task's external session process is gone, so
    /// the next turn must offer its transcript when a fresh session is built.
    /// Never persisted; cleared after the next turn is submitted.
    pub session_rebuilt: bool,
    /// Per-conversation route override (`acp:opencode`, `acp:grok`, `dsh`,
    /// `custom`). None means the global default.
    pub agent_route: Option<String>,
    /// The concrete route used by the last turn, used to detect a migration.
    pub last_route: Option<String>,
    /// Expert selected for this task. `None` means no expert; the task keeps
    /// its own value so switching the catalog does not rewrite old sessions.
    pub expert: Option<String>,
    /// Skill names enabled for this task. `None` means none selected yet.
    pub skills: Option<Vec<String>>,
    /// True once `expert`/`skills` were seeded from the process defaults (or
    /// changed by the user). Legacy tasks load false and are seeded on their
    /// next turn, so an upgrade does not silently drop the global defaults.
    pub context_seeded: bool,
    /// The last context-usage reading reported by the agent, if any.
    pub usage: Option<(u32, u32)>,
    /// When the current streaming turn began, for elapsed-time feedback.
    pub started_at: Option<std::time::Instant>,
    /// Last time the task changed, as Unix seconds for the sidebar's relative
    /// date (3d, 2d) across restarts.
    pub updated_at: Option<u64>,
    /// Pinned tasks float to the top of their sidebar section.
    pub pinned: bool,
    /// Archived tasks sink to the bottom of their section, greyed out, until
    /// unarchived from the task menu.
    pub archived: bool,
    /// A turn ended in failure and the user has not opened the task since, so
    /// the sidebar row keeps its red badge. The product gates the same badge
    /// on "seen" (its telemetry calls it `sidebar-red-icon-rendered`).
    pub failure_unseen: bool,
    /// A turn settled while the task was in the background, so the row shows
    /// the unread dot until the task is opened. The product keeps this as an
    /// `unread` column on the conversation and renders it as
    /// `showUnreadDot: conv.unread && !working`.
    pub unread: bool,
    /// `Some("dispatched")` when an approved plan item started this conversation.
    /// Absent for a conversation the user started.
    pub origin: Option<String>,
    /// Plan item id, when `origin` is dispatched.
    pub plan_item_id: Option<String>,
    /// The agent has not been started; the row is waiting for a free slot.
    pub dispatch_queued: bool,
    /// A kernel review verdict confirmed this task's dispatch is still
    /// running and the host adopted it. Schedule carryover must not dispatch
    /// the same work again while that attempt exists.
    pub adopted: bool,
    /// A cross-workspace run binds to no workspace and searches every
    /// agent's and custom model's conversations.
    pub cross_workspace: bool,
    /// Set while a tool call waits for the user's decision; the transcript
    /// renders an inline card for it. Cleared on answer.
    pub pending_permission: Option<PendingPermission>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub enum Turn {
    User {
        text: String,
        time: String,
    },
    Agent {
        name: String,
        /// `cr-agent__processing-status`, e.g. "Thinking" or "Finished".
        status: Option<String>,
        blocks: Vec<Block>,
        /// Renders `conversation-streaming-footer` and the stop-shaped send
        /// button instead of the send arrow.
        streaming: bool,
        /// Unix seconds when the turn was started; the transcript reveals it
        /// under the message on hover. `None` on older saved sessions, which
        /// then simply show no timestamp.
        #[serde(default)]
        time: Option<u64>,
        /// The process exited while this turn was streaming. Recovery keeps
        /// the turn unfinished and carryover open until a kernel review
        /// verdict resolves it. Missing on older saved sessions.
        #[serde(default)]
        interrupted: bool,
    },
}

/// One entry in an agent plan.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PlanEntry {
    pub content: String,
    pub status: String,
}

/// One line of a file-diff block.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum DiffLine {
    Add(String),
    Remove(String),
    Context(String),
}

/// The block types the message body renders.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub enum Block {
    Text(String),
    /// Agent reasoning streamed apart from the answer (ACP
    /// `agent_thought_chunk`, or a Custom Model `reasoning_content` stream).
    /// `collapsed` is false only while this block is the live tail of a
    /// streaming turn. Once thinking ends the host folds the text; the
    /// header stays clickable. Missing on old transcripts, which load open
    /// and are folded when the task is restored.
    Thought {
        text: String,
        #[serde(default)]
        collapsed: bool,
    },
    /// A tool call. `detail` is the muted secondary text (duration, target).
    /// `path` is the one file the call acted on, when it has one: a `Read`
    /// row that carries it opens the artifact panel on that file. Missing on
    /// old transcripts and on tools without a single obvious file.
    Tool {
        status: String,
        primary: String,
        detail: Option<String>,
        #[serde(default)]
        path: Option<String>,
    },
    /// A write/edit result: a file path, the counts shown in the tool row, and
    /// the lines the product renders in its light-green diff card.
    Diff {
        path: String,
        added: u32,
        removed: u32,
        lines: Vec<DiffLine>,
    },
    /// A command result: title, command and the (possibly long) output.
    Exec {
        command: String,
        output: String,
        exit_code: Option<i32>,
    },
    /// A collapsible tool group (`cr-collapse`). `collapsed` is the initial
    /// state; the widget toggles locally.
    Group {
        title: String,
        blocks: Vec<Block>,
        collapsed: bool,
    },
    /// An ACP/agent plan. Product capture does not cover a plan card, so this
    /// is intentionally a light, host-rendered list.
    Plan {
        entries: Vec<PlanEntry>,
    },
    Table {
        headers: Vec<String>,
        rows: Vec<Vec<String>>,
    },
}

pub struct App {
    /// The selected sidebar nav row, or `None` when a task is open — the
    /// capture shows no row highlighted while a conversation is on screen, and
    /// the task list highlights itself instead.
    pub nav: Option<usize>,
    pub scene: Scene,
    pub route: Route,
    /// The last task the user opened. The catalog page applies expert/skill
    /// changes to this task; `None` means they go to the process defaults.
    pub active_task: Option<usize>,
    pub tasks: Vec<Task>,
    pub workspaces: Vec<Workspace>,
    pub sidebar_visible: bool,
    pub detail_visible: bool,
    /// The user closed the artifact panel; stay closed until the task
    /// changes, even when new files arrive.
    pub artifact_dismissed: bool,
    /// One-shot tab pick for the artifact panel: set when an artifact card in
    /// the conversation is clicked, consumed by the next paint.
    pub artifact_select: Option<usize>,
    /// A file a tool opened (`Read` row click): shown as the panel's only tab
    /// until the panel closes, an artifact card picks the written files, or
    /// the task changes. Runtime-only — never persisted with the task.
    pub tool_preview: Option<Artifact>,
    /// The task the preview belongs to, so a task switch drops it.
    pub tool_preview_task: Option<usize>,
    /// Read-preview mode. The host sets `WebView` where a web view landed.
    pub preview_mode: PreviewMode,
    /// Sidebar task filter: 0 All Status, 1 Working, 2 Completed, 3 Failed,
    /// 4 Pending, 5 Planning.
    pub filter_status: usize,
    /// Sidebar task filter: 0 All Time, 1 Today, 2 Last 7 days, 3 Last 30
    /// days.
    pub filter_time: usize,
    /// The artifact panel's "expand" button: the panel takes the whole window
    /// instead of sharing it with the conversation.
    pub detail_maximised: bool,
    /// Menu selections, so the dropdowns hold their state.
    pub model: usize,
    /// Workspace picker choice: 0 = auto/create, 1 = unassigned, 2.. =
    /// workspaces[index - 2].
    pub workspace: usize,
    pub permission: usize,
    /// Whether each sidebar section is folded: 0 = Pinned, 1 = Tasks,
    /// 2 = Workspaces. The Pinned slot exists even while that section is not
    /// drawn, so the other two keep their index.
    pub collapsed: [bool; 3],
    /// Workspaces whose task group the reader folded via the folder icon.
    /// Absent means expanded; session-only, like the section folds.
    pub workspace_folded: std::collections::BTreeMap<String, bool>,
    /// Catalog tab: 0 = Experts, 1 = Skills, 2 = Connectors.
    pub catalog_tab: usize,
    /// Catalog text filter applied on Enter.
    pub catalog_query: String,
    /// Catalog category: 0 = all, 1 = built-in, 2 = user, 3 = enabled.
    pub catalog_filter: usize,
    /// Experts category index and Experts/Expert Teams section.
    pub expert_category: usize,
    pub expert_teams: bool,
    /// Library section: 0 recent, 1 local artifacts, 2 my materials.
    pub library_section: usize,
    pub library_query: String,
    /// Last connector test result: (connector name, message).
    pub connector_test: Option<(String, String)>,
    /// Global cap on reading snapshots across all tasks (count + bytes).
    pub read_budget: crate::reading::SnapshotBudget,
    /// Logical clock stamping `Reading::last_viewed` for LRU eviction.
    pub read_clock: u64,
    /// Test hook: treat every probed object as weak identity (`btime == 0`)
    /// so the granted-file byte-compare path can be exercised on
    /// btime-capable filesystems. Always `false` in production.
    pub force_weak_identity: bool,
}

impl App {
    pub fn new() -> App {
        App {
            nav: Some(0),
            scene: Scene::Work,
            route: Route::Welcome,
            active_task: None,
            tasks: Vec::new(),
            workspaces: Vec::new(),
            sidebar_visible: true,
            detail_visible: false,
            artifact_dismissed: false,
            artifact_select: None,
            tool_preview: None,
            tool_preview_task: None,
            preview_mode: PreviewMode::Native,
            filter_status: 0,
            filter_time: 0,
            detail_maximised: false,
            model: 0,
            workspace: 0,
            permission: 0,
            collapsed: [false, false, false],
            workspace_folded: std::collections::BTreeMap::new(),
            catalog_tab: 1,
            catalog_query: String::new(),
            catalog_filter: 0,
            expert_category: 0,
            expert_teams: false,
            library_section: 0,
            library_query: String::new(),
            connector_test: None,
            read_budget: crate::reading::SnapshotBudget::default(),
            read_clock: 0,
            force_weak_identity: false,
        }
    }

    /// The sidebar's "New Task" row and the active task are mutually exclusive,
    /// so selecting one clears the other. The route name comes from the nav
    /// plugin's row (it is the plugin's declaration, not the state's).
    pub fn select_nav(&mut self, index: usize, unbuilt_route: &'static str) {
        if index == 0 {
            self.new_task();
        } else {
            self.nav = Some(index);
            self.route = Route::Unbuilt(unbuilt_route);
        }
    }

    /// Return to a blank landing page. Also the effect of the composer's send
    /// button once a task exists.
    pub fn new_task(&mut self) {
        self.nav = Some(0);
        self.route = Route::Welcome;
        self.active_task = None;
        self.detail_visible = false;
        self.detail_maximised = false;
        self.artifact_dismissed = false;
        self.artifact_select = None;
        self.tool_preview = None;
        self.tool_preview_task = None;
    }

    pub fn open_task(&mut self, index: usize) {
        if index >= self.tasks.len() {
            return;
        }
        self.nav = None;
        self.route = Route::Task(index);
        self.active_task = Some(index);
        self.detail_maximised = false;
        self.artifact_dismissed = false;
        self.artifact_select = None;
        // The preview belonged to another task; a fresh task opens on its
        // written files, if any.
        self.tool_preview = None;
        self.tool_preview_task = None;
        self.detail_visible = self.tasks[index].artifact.is_some();
        // Opening the task is what "seen" means: the row's red badge clears.
        if let Some(task) = self.tasks.get_mut(index) {
            task.failure_unseen = false;
            task.unread = false;
            // Switching to the task counts as viewing its reading, so LRU
            // eviction spares what the user is looking at.
            self.read_clock += 1;
            if let Some(reading) = task.reading.as_mut() {
                reading.last_viewed = self.read_clock;
            }
        }
    }

    pub fn set_scene(&mut self, scene: Scene) {
        self.scene = scene;
    }

    /// Start a task with the user's prompt and an empty agent turn. The host
    /// applies [`crate::AgentEvent`]s as the answer streams in.
    pub fn begin_task(&mut self, text: &str) -> Option<usize> {
        let text = text.trim();
        if text.is_empty() {
            return None;
        }

        let index = self.tasks.len();
        self.tasks.push(Task {
            title: summarize(text),
            meta: "Just now".to_string(),
            turns: vec![
                Turn::User {
                    text: text.to_string(),
                    time: "now".to_string(),
                },
                Turn::Agent {
                    name: "EvoBuddy".to_string(),
                    status: None,
                    blocks: Vec::new(),
                    streaming: true,
                    time: Some(unix_now()),
                    interrupted: false,
                },
            ],
            artifact: None,
            artifacts: Vec::new(),
            files: crate::files::FileRegistry::default(),
            reading: None,
            session_id: None,
            acp_session_id: None,
            workspace_id: None,
            last_workspace_id: None,
            session_rebuilt: false,
            agent_route: None,
            last_route: None,
            expert: None,
            skills: None,
            context_seeded: false,
            pending_permission: None,
            usage: None,
            started_at: Some(std::time::Instant::now()),
            updated_at: Some(unix_now()),
            pinned: false,
            archived: false,
            failure_unseen: false,
            unread: false,
            origin: None,
            plan_item_id: None,
            dispatch_queued: false,
            adopted: false,
            cross_workspace: false,
        });

        self.nav = None;
        self.route = Route::Task(index);
        self.active_task = Some(index);
        self.detail_visible = false;
        self.detail_maximised = false;
        Some(index)
    }

    /// Start a task without switching the open route. Used when an approved
    /// plan item is dispatched while the user is looking at something else.
    pub fn begin_background_task(&mut self, title: &str, text: &str) -> Option<usize> {
        let text = text.trim();
        let title = title.trim();
        if text.is_empty() || title.is_empty() {
            return None;
        }
        let index = self.tasks.len();
        self.tasks.push(Task {
            title: title.to_string(),
            meta: "Queued".to_string(),
            turns: vec![
                Turn::User {
                    text: text.to_string(),
                    time: "now".to_string(),
                },
                Turn::Agent {
                    name: "EvoBuddy".to_string(),
                    status: Some("Queued".to_string()),
                    blocks: Vec::new(),
                    streaming: false,
                    time: Some(unix_now()),
                    interrupted: false,
                },
            ],
            artifact: None,
            artifacts: Vec::new(),
            files: crate::files::FileRegistry::default(),
            reading: None,
            session_id: None,
            acp_session_id: None,
            workspace_id: None,
            last_workspace_id: None,
            session_rebuilt: false,
            agent_route: None,
            last_route: None,
            expert: None,
            skills: None,
            context_seeded: false,
            pending_permission: None,
            usage: None,
            started_at: None,
            updated_at: Some(unix_now()),
            pinned: false,
            archived: false,
            failure_unseen: false,
            unread: true,
            origin: Some("dispatched".into()),
            plan_item_id: None,
            dispatch_queued: true,
            adopted: false,
            cross_workspace: false,
        });
        Some(index)
    }

    /// Create a task whose transcript is filled from an agent's historical
    /// session replay. The route and ACP session id are bound up front so the
    /// next prompt continues the loaded session. No side effects, file
    /// registries or review state exist until the user's next live turn.
    pub fn begin_loaded_task(
        &mut self,
        title: &str,
        agent_name: &str,
        route: &str,
        session_id: &str,
        workspace_id: Option<String>,
    ) -> usize {
        let index = self.tasks.len();
        let title = {
            let trimmed = title.trim();
            if trimmed.is_empty() { session_id } else { trimmed }
        };
        self.tasks.push(Task {
            title: title.to_string(),
            meta: "Loaded".to_string(),
            turns: vec![Turn::Agent {
                name: agent_name.to_string(),
                status: None,
                blocks: Vec::new(),
                streaming: false,
                time: None,
                interrupted: false,
            }],
            artifact: None,
            artifacts: Vec::new(),
            files: crate::files::FileRegistry::default(),
            reading: None,
            session_id: None,
            acp_session_id: Some(session_id.to_string()),
            workspace_id,
            last_workspace_id: None,
            session_rebuilt: false,
            agent_route: Some(route.to_string()),
            last_route: Some(route.to_string()),
            expert: None,
            skills: None,
            context_seeded: false,
            pending_permission: None,
            usage: None,
            started_at: None,
            updated_at: Some(unix_now()),
            pinned: false,
            archived: false,
            failure_unseen: false,
            unread: false,
            origin: None,
            plan_item_id: None,
            dispatch_queued: false,
            adopted: false,
            cross_workspace: false,
        });
        self.nav = None;
        self.route = Route::Task(index);
        self.active_task = Some(index);
        self.detail_visible = false;
        index
    }

    /// Append another turn pair to an existing conversation. Sending from the
    /// chat composer continues the task the user is looking at; only the
    /// landing page's first send (or "New Task") starts a new sidebar task.
    pub fn begin_turn(&mut self, index: usize, text: &str) -> Option<usize> {
        let text = text.trim();
        if text.is_empty() {
            return None;
        }
        let task = self.tasks.get_mut(index)?;
        task.meta = "now".to_string();
        task.adopted = false;
        task.turns.push(Turn::User {
            text: text.to_string(),
            // Unix seconds as text; the renderer formats it date-aware
            // (HH:MM today, with the date prepended on older turns).
            time: unix_now().to_string(),
        });
        task.turns.push(Turn::Agent {
            name: "EvoBuddy".to_string(),
            status: None,
            blocks: Vec::new(),
            streaming: true,
            time: Some(unix_now()),
            interrupted: false,
        });
        task.started_at = Some(std::time::Instant::now());
        task.updated_at = Some(unix_now());
        self.nav = None;
        self.route = Route::Task(index);
        self.active_task = Some(index);
        Some(index)
    }

    /// Apply one event to the agent turn of task `index`. Returns false if the
    /// task or turn is gone (for example after the user opened another task).
    pub fn apply_agent_event(&mut self, index: usize, event: crate::AgentEvent) -> bool {
        use crate::AgentEvent;

        if let AgentEvent::Replay { event } = event {
            return self.apply_replay_event(index, *event);
        }

        if let AgentEvent::Session { id } = event {
            let Some(task) = self.tasks.get_mut(index) else {
                return false;
            };
            task.acp_session_id = Some(id);
            return true;
        }

        if let AgentEvent::Usage { used, total } = event {
            let Some(task) = self.tasks.get_mut(index) else {
                return false;
            };
            task.usage = Some((used, total));
            return true;
        }

        // The pending decision lives on the task, not the turn: it survives
        // transcript repaints and renders as an inline card.
        if let AgentEvent::PermissionRequested { request, responder, .. } = &event {
            let Some(task) = self.tasks.get_mut(index) else {
                return false;
            };
            task.pending_permission = Some(PendingPermission {
                title: request.title.clone(),
                options: request.options.clone(),
                responder: responder.clone(),
            });
            return true;
        }

        // Structured file reports feed the task's file registry. Like the
        // artifact they live on the task, not the turn.
        if let AgentEvent::FileReport { touches } = event {
            let root = self
                .tasks
                .get(index)
                .map(|task| task_file_root(&self.workspaces, task))
                .unwrap_or_else(fallback_file_root);
            if let Some(task) = self.tasks.get_mut(index) {
                task.files.report_all(&root, &touches);
            }
            self.note_file_touches(index, &touches);
            return true;
        }

        // The artifact lives on the task, not the turn; handle it before the
        // mutable borrow of the turn below.
        if let AgentEvent::Artifact { artifact } = event {
            let Some(task) = self.tasks.get_mut(index) else {
                return false;
            };
            // The tab strip accumulates one entry per name; a rewrite moves
            // the file to the end with fresh content. The list is capped so a
            // long run cannot grow the strip without bound.
            task.artifacts.retain(|kept| kept.name != artifact.name);
            task.artifacts.push(artifact.clone());
            const MAX_TABS: usize = 12;
            let overflow = task.artifacts.len().saturating_sub(MAX_TABS);
            task.artifacts.drain(..overflow);
            task.artifact = Some(artifact);
            // V1: an artifact is just another file report — it surfaces in
            // the Files list and, when it is the file being read, as a
            // `pending_update` hint via the touch channel. It must NOT
            // clear the Read/tool preview, reset the WebView stack, or pop
            // the panel, for the current task or any other (issue #54).
            return true;
        }

        let Some(task) = self.tasks.get_mut(index) else {
            return false;
        };
        // Root for file reports carried by transcript blocks; resolved
        // before the turn borrow below. `self.workspaces` is a disjoint
        // field from the `self.tasks` borrow `task` holds.
        let file_root = task_file_root(&self.workspaces, task);
        let mut file_touches: Vec<crate::files::FileTouch> = Vec::new();
        let mut block_diffs: Vec<crate::review::BlockDiff> = Vec::new();
        let turn_index = task
            .turns
            .iter()
            .rposition(|turn| matches!(turn, Turn::Agent { .. }));
        let Some((name, status, blocks, streaming, interrupted)) =
            task.turns.iter_mut().rev().find_map(|turn| match turn {
                Turn::Agent {
                    name,
                    status,
                    blocks,
                    streaming,
                    interrupted,
                    ..
                } => Some((name, status, blocks, streaming, interrupted)),
                Turn::User { .. } => None,
            })
        else {
            return false;
        };

        let terminal = matches!(event, AgentEvent::Finished | AgentEvent::Failed { .. });
        let failed = matches!(event, AgentEvent::Failed { .. });
        match event {
            AgentEvent::Started { name: agent_name } => *name = agent_name,
            AgentEvent::Status { text } => *status = Some(text),
            AgentEvent::Delta { text } => {
                // The answer starting is the end of the thought that preceded it.
                fold_thoughts(blocks);
                if let Some(Block::Text(existing)) = blocks.last_mut() {
                    existing.push_str(&text);
                } else {
                    blocks.push(Block::Text(text));
                }
            }
            AgentEvent::Thought { text } => {
                if let Some(Block::Thought {
                    text: existing,
                    collapsed,
                }) = blocks.last_mut()
                {
                    existing.push_str(&text);
                    // Still the live tail: keep the stream on screen.
                    *collapsed = false;
                } else {
                    blocks.push(Block::Thought {
                        text,
                        collapsed: false,
                    });
                }
            }
            AgentEvent::Block { block } => {
                fold_thoughts(blocks);
                // Blocks with an explicit path (Diff, read/write tool
                // rows) are reliable file reports too — external agents
                // arrive this way rather than through FileReport.
                file_touches.extend(crate::files::touches_in_block(&block));
                // The diff blocks this event contributes, identified the
                // way review will find them once the block sits in the
                // turn: pairing a diff with the report it lands on is a
                // recorded fact, never a guess about event order.
                block_diffs = crate::review::diff_blocks_in(
                    &block,
                    turn_index.unwrap_or(0),
                    crate::review::count_diff_blocks(blocks),
                );
                blocks.push(block);
            }
            AgentEvent::Usage { .. } => unreachable!("handled above"),
            AgentEvent::Finished => {
                fold_thoughts(blocks);
                *streaming = false;
                *status = None;
            }
            AgentEvent::Failed { message } => {
                fold_thoughts(blocks);
                *streaming = false;
                *status = Some(format!("Failed: {message}"));
            }
            AgentEvent::Artifact { .. } => unreachable!("handled above"),
            AgentEvent::FileReport { .. } => unreachable!("handled above"),
            AgentEvent::PermissionRequested { .. } => unreachable!("handled above"),
            AgentEvent::Session { .. } => unreachable!("handled above"),
            AgentEvent::Replay { .. } => unreachable!("handled above"),
        }
        for touch in &file_touches {
            task.files.report(&file_root, touch);
        }
        if terminal {
            *interrupted = false;
            task.started_at = None;
            // A turn that finishes while the user is looking at another task is
            // the product's `unread`; the open task never marks itself.
            let open = matches!(self.route, Route::Task(i) if i == index);
            task.unread = !open;
        }
        if failed {
            task.failure_unseen = true;
        }
        // `task`'s borrow ends above; the reading hints need `&mut self`.
        self.note_file_touches_with(index, &file_touches, &block_diffs);
        true
    }

    /// Apply one historical replay event to the task's transcript only.
    ///
    /// This is the hard boundary between replay and live increments: a replayed
    /// event may change text/thought/block rendering in the historical agent
    /// turn, and nothing else. In particular it never updates usage, files,
    /// artifacts, pending permissions, review diffs, unread/failure badges,
    /// timestamps or any task metadata.
    fn apply_replay_event(&mut self, index: usize, event: crate::AgentEvent) -> bool {
        use crate::AgentEvent;
        if let AgentEvent::Replay { event } = event {
            return self.apply_replay_event(index, *event);
        }
        let Some(task) = self.tasks.get_mut(index) else {
            return false;
        };
        let Some(Turn::Agent { name, blocks, .. }) = task
            .turns
            .iter_mut()
            .rev()
            .find(|turn| matches!(turn, Turn::Agent { .. }))
        else {
            return false;
        };
        match event {
            AgentEvent::Started { name: agent_name } => *name = agent_name,
            AgentEvent::Delta { text } => {
                fold_thoughts(blocks);
                if let Some(Block::Text(existing)) = blocks.last_mut() {
                    existing.push_str(&text);
                } else {
                    blocks.push(Block::Text(text));
                }
            }
            AgentEvent::Thought { text } => {
                if let Some(Block::Thought { text: existing, .. }) = blocks.last_mut() {
                    existing.push_str(&text);
                } else {
                    blocks.push(Block::Thought {
                        text,
                        collapsed: true,
                    });
                }
            }
            AgentEvent::Block { block } => {
                fold_thoughts(blocks);
                blocks.push(block);
            }
            // Status is transient live chrome. Session/Usage/Artifact/FileReport/
            // PermissionRequested/Finished/Failed carry live state or side
            // effects and are deliberately ignored in historical replay.
            AgentEvent::Status { .. }
            | AgentEvent::Usage { .. }
            | AgentEvent::Artifact { .. }
            | AgentEvent::FileReport { .. }
            | AgentEvent::PermissionRequested { .. }
            | AgentEvent::Session { .. }
            | AgentEvent::Finished
            | AgentEvent::Failed { .. } => {}
            AgentEvent::Replay { .. } => {}
        }
        true
    }

    /// Take the open task's pending tool decision, if any, handing the
    /// responder back so the answer reaches the waiting worker.
    pub fn take_pending_permission(&mut self, index: usize) -> Option<PendingPermission> {
        self.tasks.get_mut(index)?.pending_permission.take()
    }

    /// The task's artifact file entries (the V1 file registry), in report
    /// order. Empty for tasks and indices that do not exist.
    pub fn artifact_files(&self, index: usize) -> &[crate::files::FileEntry] {
        self.tasks
            .get(index)
            .map(|task| task.files.entries())
            .unwrap_or(&[])
    }

    /// Re-probe the task's file entries against the filesystem, picking up
    /// deletes, recreations and link retargets since the last report, then
    /// reconcile the reading's missing/replaced hints with the result.
    pub fn refresh_artifact_files(&mut self, index: usize) {
        if let Some(task) = self.tasks.get_mut(index) {
            task.files.refresh();
        }
        self.sync_reading(index);
    }

    /// The user explicitly authorized one listed file: a single-object
    /// grant for files outside the workspace. Inside files are already
    /// authorized by default and need no grant. Returns false when the
    /// path is not a listed entry or the file is not on disk.
    pub fn grant_artifact_file(&mut self, index: usize, path: &Path) -> bool {
        let Some(task) = self.tasks.get(index) else {
            return false;
        };
        let root = task_file_root(&self.workspaces, task);
        let Some(task) = self.tasks.get_mut(index) else {
            return false;
        };
        if !task.files.grant(path) {
            return false;
        }
        // Bind the weak-identity baseline to what this grant
        // acknowledges, right now — otherwise a swap between the grant
        // and the first read would be read as the baseline. Content the
        // grant cannot display binds the undisplayable tag, so a later
        // swap to displayable bytes is refused rather than accepted.
        if let Some(canon) = crate::files::resolve_reported(&root, &path.to_string_lossy()) {
            let baseline = crate::reading::baseline_at(&canon);
            task.files.record_granted_baseline_for(&canon, baseline);
        }
        true
    }

    /// Record a completed user + agent turn. Kept for callers/tests that do not
    /// stream; the live path uses [`Self::begin_task`] plus
    /// [`Self::apply_agent_event`].
    pub fn submit_turns(&mut self, text: &str, answer: Turn, artifact: Option<Artifact>) {
        let Some(index) = self.begin_task(text) else {
            return;
        };
        let has_artifact = artifact.is_some();
        if let Some(task) = self.tasks.get_mut(index) {
            task.artifacts = artifact.clone().into_iter().collect();
            task.artifact = artifact;
            if task.turns.len() == 2 {
                task.turns[1] = answer;
            }
        }
        self.detail_visible = has_artifact;
    }
}

/// The root a task's file reports resolve against: its workspace root, or
/// the process directory for unassigned and cross-workspace tasks — the
/// same fallback the custom model agent's tools use.
pub(crate) fn task_file_root(workspaces: &[Workspace], task: &Task) -> PathBuf {
    task.workspace_id
        .as_deref()
        .and_then(|id| workspaces.iter().find(|workspace| workspace.id == id))
        .map(|workspace| PathBuf::from(&workspace.root))
        .unwrap_or_else(fallback_file_root)
}

fn fallback_file_root() -> PathBuf {
    std::env::current_dir().unwrap_or_default()
}

/// Fold every reasoning block. A thought stays open only while further
/// `Thought` chunks are still extending it; the next answer, tool, or
/// turn-end folds the text.
pub fn fold_thoughts(blocks: &mut [Block]) {
    for block in blocks {
        if let Block::Thought { collapsed, .. } = block {
            *collapsed = true;
        }
    }
}

/// A task's sidebar label is its first line, clipped to something that fits.
pub fn unix_now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|time| time.as_secs())
        .unwrap_or(0)
}

fn summarize(text: &str) -> String {
    let first = text
        .lines()
        .find(|line| !line.trim().is_empty())
        .unwrap_or("")
        .trim();
    let mut title: String = first.chars().take(60).collect();
    if first.chars().count() > 60 {
        title.push('…');
    }
    title
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::AgentEvent;

    #[test]
    fn a_chat_send_appends_to_the_current_task() {
        let mut app = App::new();
        let index = app.begin_task("first").unwrap();
        assert!(matches!(app.route, Route::Task(current) if current == index));
        assert_eq!(app.tasks.len(), 1);

        let again = app.begin_turn(index, "second").unwrap();
        assert_eq!(again, index);
        assert_eq!(app.tasks.len(), 1);
        assert_eq!(app.tasks[index].turns.len(), 4);
        assert!(matches!(
            app.tasks[index].turns[2],
            Turn::User { ref text, .. } if text == "second"
        ));
        assert!(matches!(
            app.tasks[index].turns[3],
            Turn::Agent {
                streaming: true,
                ..
            }
        ));
    }

    #[test]
    fn thought_events_merge_into_one_block() {
        let mut app = App::new();
        let index = app.begin_task("hello").unwrap();
        app.apply_agent_event(
            index,
            AgentEvent::Thought {
                text: "Thinking: ".into(),
            },
        );
        app.apply_agent_event(
            index,
            AgentEvent::Thought {
                text: "greet.".into(),
            },
        );
        app.apply_agent_event(index, AgentEvent::Delta { text: "Hi!".into() });
        let blocks = match &app.tasks[index].turns[1] {
            Turn::Agent { blocks, .. } => blocks,
            _ => panic!("agent turn expected"),
        };
        assert_eq!(blocks.len(), 2);
        assert!(matches!(
            &blocks[0],
            Block::Thought {
                text,
                collapsed: true,
            } if text == "Thinking: greet."
        ));
        assert!(matches!(&blocks[1], Block::Text(text) if text == "Hi!"));
    }

    #[test]
    fn a_thought_streams_open_and_folds_when_thinking_ends() {
        let mut app = App::new();
        let index = app.begin_task("hello").unwrap();
        app.apply_agent_event(
            index,
            AgentEvent::Thought {
                text: "one ".into(),
            },
        );
        app.apply_agent_event(index, AgentEvent::Thought { text: "two".into() });
        let blocks = agent_blocks(&app, index);
        assert!(matches!(
            &blocks[0],
            Block::Thought {
                text,
                collapsed: false,
            } if text == "one two"
        ));

        // A tool call ends that thought. The next reasoning phase streams open.
        app.apply_agent_event(
            index,
            AgentEvent::Block {
                block: Block::Tool {
                    status: "Ran".into(),
                    primary: "Read a".into(),
                    detail: None,
                    path: None,
                },
            },
        );
        app.apply_agent_event(
            index,
            AgentEvent::Thought {
                text: "again".into(),
            },
        );
        let blocks = agent_blocks(&app, index);
        assert!(matches!(
            &blocks[0],
            Block::Thought {
                collapsed: true,
                ..
            }
        ));
        assert!(matches!(
            &blocks[2],
            Block::Thought {
                text,
                collapsed: false,
            } if text == "again"
        ));

        // A reasoning-only finish still folds whatever was on screen.
        app.apply_agent_event(index, AgentEvent::Finished);
        let blocks = agent_blocks(&app, index);
        assert!(blocks.iter().all(|block| match block {
            Block::Thought { collapsed, .. } => *collapsed,
            _ => true,
        }));
    }

    fn agent_blocks(app: &App, index: usize) -> Vec<Block> {
        match &app.tasks[index].turns[1] {
            Turn::Agent { blocks, .. } => blocks.clone(),
            _ => panic!("agent turn expected"),
        }
    }

    #[test]
    fn streamed_events_form_one_agent_turn() {
        let mut app = App::new();
        let index = app.begin_task("hello").unwrap();
        assert!(matches!(
            app.tasks[index].turns[1],
            Turn::Agent {
                streaming: true,
                ..
            }
        ));

        app.apply_agent_event(
            index,
            AgentEvent::Started {
                name: "Test".into(),
            },
        );
        app.apply_agent_event(
            index,
            AgentEvent::Delta {
                text: "one ".into(),
            },
        );
        app.apply_agent_event(index, AgentEvent::Delta { text: "two".into() });
        app.apply_agent_event(
            index,
            AgentEvent::Block {
                block: Block::Tool {
                    status: "Ran".into(),
                    primary: "echo".into(),
                    detail: None,
                    path: None,
                },
            },
        );
        app.apply_agent_event(
            index,
            AgentEvent::Artifact {
                artifact: Artifact {
                    name: "a.txt".into(),
                    code: "x".into(),
                },
            },
        );
        app.apply_agent_event(index, AgentEvent::Finished);

        let task = &app.tasks[index];
        assert!(matches!(
            &task.turns[1],
            Turn::Agent { name, blocks, streaming: false, .. }
                if name == "Test"
                    && blocks.len() == 2
                    && matches!(&blocks[0], Block::Text(text) if text == "one two")
                    && matches!(&blocks[1], Block::Tool { .. })
        ));
        assert!(task.artifact.is_some());
        // V1: an artifact is a file report — it never pops the panel; the
        // Files list is the surface for new products.
        assert!(!app.detail_visible);
    }

    /// A background task (not the open route) writing a file must not pop the
    /// panel over the conversation the user is looking at; the file surfaces
    /// when they switch to that task.
    #[test]
    fn a_running_task_shows_the_sidebar_spinner_only_while_streaming() {
        let mut app = App::new();
        let index = app.begin_task("hello").unwrap();
        assert!(
            task_is_running(&app.tasks[index]),
            "begun, not yet answered"
        );
        app.apply_agent_event(index, AgentEvent::Delta { text: "hi".into() });
        assert!(task_is_running(&app.tasks[index]), "mid-stream");
        app.apply_agent_event(index, AgentEvent::Finished);
        assert!(!task_is_running(&app.tasks[index]), "settled clean");

        let second = app.begin_task("again").unwrap();
        app.apply_agent_event(
            second,
            AgentEvent::Failed {
                message: "Cancelled".into(),
            },
        );
        assert!(
            !task_is_running(&app.tasks[second]),
            "cancelled is terminal"
        );
    }

    #[test]
    fn a_background_artifact_does_not_pop_the_panel() {
        let mut app = App::new();
        let first = app.begin_task("first").unwrap();
        let second = app.begin_task("second").unwrap();
        assert!(matches!(app.route, Route::Task(i) if i == second));
        app.detail_visible = false;
        app.apply_agent_event(
            first,
            AgentEvent::Artifact {
                artifact: Artifact {
                    name: "quiet.py".into(),
                    code: "x".into(),
                },
            },
        );
        assert!(!app.detail_visible, "the foreground panel stays closed");
        assert!(
            app.tasks[first].artifact.is_some(),
            "the file is still recorded on its own task"
        );
        app.open_task(first);
        assert!(
            app.detail_visible,
            "switching to the task shows its artifact"
        );
    }

    /// The tab strip accumulates one entry per written file; a rewrite moves
    /// the file to the end with fresh content instead of adding a duplicate.
    #[test]
    fn artifacts_accumulate_as_tabs() {
        let mut app = App::new();
        let index = app.begin_task("write files").unwrap();
        let write = |app: &mut App, name: &str, code: &str| {
            app.apply_agent_event(
                index,
                AgentEvent::Artifact {
                    artifact: Artifact {
                        name: name.into(),
                        code: code.into(),
                    },
                },
            );
        };
        write(&mut app, "a.py", "1");
        write(&mut app, "b.py", "2");
        assert_eq!(
            app.tasks[index]
                .artifacts
                .iter()
                .map(|f| (f.name.as_str(), f.code.as_str()))
                .collect::<Vec<_>>(),
            vec![("a.py", "1"), ("b.py", "2")]
        );

        write(&mut app, "a.py", "3");
        assert_eq!(
            app.tasks[index]
                .artifacts
                .iter()
                .map(|f| (f.name.as_str(), f.code.as_str()))
                .collect::<Vec<_>>(),
            vec![("b.py", "2"), ("a.py", "3")]
        );
        // `artifact` stays the newest file so the open/reopen gate is unchanged.
        assert_eq!(app.tasks[index].artifact.as_ref().unwrap().name, "a.py");

        for n in 0..20 {
            write(&mut app, &format!("f{n}.py"), "x");
        }
        assert_eq!(app.tasks[index].artifacts.len(), 12);
    }

    /// `FileReport` events land on the reporting task's registry only:
    /// a read-then-write path is one entry with both source facts, a batch
    /// registers every path, and another task's list stays untouched.
    #[test]
    fn file_reports_feed_only_their_own_task_registry() {
        use crate::files::{FileAction, FileTouch};

        let root = std::env::temp_dir().join(format!("eb-model-files-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join("src")).unwrap();
        std::fs::write(root.join("src/notes.md"), "hi").unwrap();
        std::fs::write(root.join("out.bin"), [0u8, 159, 146, 150]).unwrap();

        let mut app = App::new();
        let mine = app.begin_task("mine").unwrap();
        let theirs = app.begin_task("theirs").unwrap();

        let touch = |path: &std::path::Path, action| FileTouch {
            path: path.display().to_string(),
            action,
        };
        app.apply_agent_event(
            mine,
            AgentEvent::FileReport {
                touches: vec![touch(&root.join("src/notes.md"), FileAction::Read)],
            },
        );
        app.apply_agent_event(
            mine,
            AgentEvent::FileReport {
                touches: vec![
                    touch(&root.join("src/notes.md"), FileAction::Write),
                    touch(&root.join("out.bin"), FileAction::Write),
                ],
            },
        );
        app.apply_agent_event(
            theirs,
            AgentEvent::FileReport {
                touches: vec![touch(&root.join("src/notes.md"), FileAction::Write)],
            },
        );

        let entries = app.artifact_files(mine);
        assert_eq!(entries.len(), 2, "read+write merges, the batch adds one");
        let notes = entries
            .iter()
            .find(|entry| entry.path.ends_with("notes.md"))
            .unwrap();
        assert!(notes.sources.contains(crate::files::FileSources::READ));
        assert!(notes.sources.contains(crate::files::FileSources::WRITTEN));
        // The binary artifact registers as metadata; nothing decodes it.
        assert!(entries.iter().any(|entry| entry.path.ends_with("out.bin")));

        // The other task reported the same path but keeps its own entry —
        // reports never leak across tasks.
        assert_eq!(app.artifact_files(theirs).len(), 1);
        assert!(app.artifact_files(theirs)[0]
            .sources
            .contains(crate::files::FileSources::WRITTEN));

        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn usage_event_updates_the_task_meter() {
        let mut app = App::new();
        let index = app.begin_task("hello").unwrap();
        assert!(app.apply_agent_event(
            index,
            AgentEvent::Usage {
                used: 42,
                total: 100,
            },
        ));
        assert_eq!(app.tasks[index].usage, Some((42, 100)));
    }

    #[test]
    fn failed_event_closes_the_stream() {
        let mut app = App::new();
        let index = app.begin_task("hello").unwrap();
        app.apply_agent_event(
            index,
            AgentEvent::Failed {
                message: "boom".into(),
            },
        );
        assert!(matches!(
            &app.tasks[index].turns[1],
            Turn::Agent { streaming: false, status: Some(status), .. } if status == "Failed: boom"
        ));
    }

    #[test]
    fn empty_prompt_is_ignored() {
        let mut app = App::new();
        assert!(app.begin_task("   ").is_none());
        assert!(app.tasks.is_empty());
    }

    /// The CodeMirror preview design treats `tool_preview` and `task.artifacts`
    /// as one stack with one set of clear rules. They are not.
    #[test]
    fn read_preview_is_a_separate_pile_from_written_files() {
        let mut app = App::new();
        let first = app.begin_task("read notes").unwrap();
        app.tool_preview = Some(Artifact {
            name: "notes.md".into(),
            code: "preview".into(),
        });
        app.tool_preview_task = Some(first);
        app.detail_visible = true;

        app.apply_agent_event(
            first,
            AgentEvent::Artifact {
                artifact: Artifact {
                    name: "out.rs".into(),
                    code: "fn main() {}".into(),
                },
            },
        );
        // V1: a written file is a file report, not a preview replacement —
        // the Read preview and the open panel stay exactly as they were.
        assert!(app.tool_preview.is_some());
        assert_eq!(app.tool_preview_task, Some(first));
        assert!(app.detail_visible);
        assert_eq!(app.tasks[first].artifacts.len(), 1);
        assert_eq!(app.tasks[first].artifacts[0].name, "out.rs");

        app.tool_preview = Some(Artifact {
            name: "notes.md".into(),
            code: "preview".into(),
        });
        app.tool_preview_task = Some(first);
        let second = app.begin_task("another").unwrap();
        assert!(matches!(app.route, Route::Task(index) if index == second));
        assert!(app.tool_preview.is_some());
        assert_eq!(app.tool_preview_task, Some(first));
        assert_eq!(app.tasks[first].artifacts.len(), 1);

        app.open_task(first);
        assert!(app.tool_preview.is_none());
        assert_eq!(app.tool_preview_task, None);
        assert_eq!(app.tasks[first].artifacts.len(), 1);

        app.tool_preview = Some(Artifact {
            name: "notes.md".into(),
            code: "preview".into(),
        });
        app.tool_preview_task = Some(first);
        app.new_task();
        assert!(app.tool_preview.is_none());
        assert_eq!(app.tasks[first].artifacts.len(), 1);
    }

    /// A background task's written file must not clear the open task's
    /// Read preview — only events for the task on screen supersede it.
    #[test]
    fn a_background_artifact_keeps_the_open_tasks_preview() {
        let mut app = App::new();
        let open = app.begin_task("read notes").unwrap();
        let background = app
            .begin_background_task("write report", "produce report.md")
            .unwrap();
        assert!(matches!(app.route, Route::Task(index) if index == open));
        app.tool_preview = Some(Artifact {
            name: "notes.md".into(),
            code: "preview".into(),
        });
        app.tool_preview_task = Some(open);

        app.apply_agent_event(
            background,
            AgentEvent::Artifact {
                artifact: Artifact {
                    name: "report.md".into(),
                    code: "done".into(),
                },
            },
        );
        assert!(app.tool_preview.is_some());
        assert_eq!(app.tool_preview_task, Some(open));
        assert_eq!(app.tasks[background].artifacts.len(), 1);

        // Even on the open task, writing a DIFFERENT file keeps the Read
        // preview: artifacts surface in the Files list, and only a write
        // to the file being read earns a `pending_update` hint.
        app.apply_agent_event(
            open,
            AgentEvent::Artifact {
                artifact: Artifact {
                    name: "out.rs".into(),
                    code: "fn main() {}".into(),
                },
            },
        );
        assert!(app.tool_preview.is_some());
        assert_eq!(app.tool_preview_task, Some(open));
    }

    #[test]
    fn a_background_task_stays_behind_the_open_one() {
        let mut app = App::new();
        let open = app.begin_task("hello").unwrap();
        let queued = app
            .begin_background_task("Fix login", "repair the test")
            .unwrap();
        assert!(matches!(app.route, Route::Task(index) if index == open));
        assert!(app.tasks[queued].dispatch_queued);
        assert!(app.tasks[queued].unread);
        assert_eq!(task_status(&app.tasks[queued]), TaskStatus::Pending);
    }

    fn settled_agent(status: Option<&str>, blocks: Vec<Block>) -> Task {
        Task {
            title: "t".into(),
            meta: String::new(),
            cross_workspace: false,
            turns: vec![Turn::Agent {
                name: "A".into(),
                status: status.map(String::from),
                blocks,
                streaming: false,
                time: None,
                interrupted: false,
            }],
            pending_permission: None,
            artifact: None,
            artifacts: Vec::new(),
            files: crate::files::FileRegistry::default(),
            reading: None,
            session_id: None,
            acp_session_id: None,
            workspace_id: None,
            last_workspace_id: None,
            session_rebuilt: false,
            agent_route: None,
            last_route: None,
            expert: None,
            skills: None,
            context_seeded: false,
            usage: None,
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
        }
    }

    fn plan_block(entries: &[&str]) -> Block {
        Block::Plan {
            entries: entries
                .iter()
                .map(|status| PlanEntry {
                    content: "step".into(),
                    status: (*status).to_string(),
                })
                .collect(),
        }
    }

    #[test]
    fn switching_or_starting_a_task_resets_the_maximised_panel() {
        let mut app = App::new();
        let first = app.begin_task("first").unwrap();
        app.detail_maximised = true;
        let second = app.begin_background_task("second", "do it").unwrap();
        app.open_task(second);
        assert!(
            !app.detail_maximised,
            "switching task drops the old maximum"
        );
        app.detail_maximised = true;
        app.open_task(first);
        assert!(!app.detail_maximised);
        app.detail_maximised = true;
        app.new_task();
        assert!(!app.detail_maximised, "the landing page is never maximised");
        app.detail_maximised = true;
        app.begin_task("third").unwrap();
        assert!(!app.detail_maximised, "a fresh task opens unmaximised");
    }

    #[test]
    fn opening_a_task_remembers_it_for_the_catalog() {
        let mut app = App::new();
        let index = app.begin_task("hello").unwrap();
        assert_eq!(app.active_task, Some(index));
        app.new_task();
        assert_eq!(app.active_task, None);
        let reopened = app.begin_background_task("later", "do it").unwrap();
        app.open_task(0);
        assert_eq!(app.active_task, Some(0));
        assert_ne!(reopened, 0);
    }

    #[test]
    fn task_status_covers_the_five_sidebar_states() {
        // Freshly begun: streaming, nothing has arrived yet.
        let mut app = App::new();
        let index = app.begin_task("hello").unwrap();
        assert_eq!(task_status(&app.tasks[index]), TaskStatus::Pending);

        // First event lands → Working.
        app.apply_agent_event(index, AgentEvent::Delta { text: "hi".into() });
        assert_eq!(task_status(&app.tasks[index]), TaskStatus::Working);

        // A trailing unfinished plan → Planning; finishing it clears that.
        app.apply_agent_event(
            index,
            AgentEvent::Block {
                block: plan_block(&["in_progress"]),
            },
        );
        assert_eq!(task_status(&app.tasks[index]), TaskStatus::Planning);
        app.apply_agent_event(
            index,
            AgentEvent::Block {
                block: plan_block(&["completed"]),
            },
        );
        assert_eq!(task_status(&app.tasks[index]), TaskStatus::Working);

        // Failed turns keep their terminal status; settled clean turns are
        // Completed.
        app.apply_agent_event(
            index,
            AgentEvent::Failed {
                message: "boom".into(),
            },
        );
        assert_eq!(task_status(&app.tasks[index]), TaskStatus::Failed);

        let done = settled_agent(None, vec![Block::Text("x".into())]);
        assert_eq!(task_status(&done), TaskStatus::Completed);

        // A stopped turn left mid-plan still reads as Planning.
        let stopped = settled_agent(None, vec![plan_block(&["pending", "in_progress"])]);
        assert_eq!(task_status(&stopped), TaskStatus::Planning);

        // A turn interrupted by a host crash is unfinished, never Completed.
        let mut interrupted = settled_agent(Some("Interrupted"), vec![Block::Text("partial".into())]);
        if let Some(Turn::Agent { interrupted, .. }) = interrupted.turns.last_mut() {
            *interrupted = true;
        }
        assert_eq!(task_status(&interrupted), TaskStatus::Failed);
    }

    /// The row's red badge is a "has the user seen this failure yet" flag, not
    /// a rendering of the status: it goes up when a turn fails and stays down
    /// once the task has been opened, even though the task is still Failed.
    #[test]
    fn a_failure_keeps_its_row_badge_until_the_task_is_open() {
        let mut app = App::new();
        let index = app.begin_task("explode").unwrap();
        app.apply_agent_event(
            index,
            AgentEvent::Failed {
                message: "boom".into(),
            },
        );
        assert!(app.tasks[index].failure_unseen, "the row shows the badge");

        app.open_task(index);
        assert!(
            !app.tasks[index].failure_unseen,
            "opening the task is what counts as seen"
        );
        assert_eq!(
            task_status(&app.tasks[index]),
            TaskStatus::Failed,
            "and the task is still Failed"
        );
    }

    /// The unread dot is the other half of "seen": a turn that settles while
    /// another task is on screen marks its row, and opening that row reads it.
    #[test]
    fn a_background_turn_settles_unread_and_opening_it_clears() {
        let mut app = App::new();
        let in_sight = app.begin_task("in sight").unwrap();
        app.apply_agent_event(in_sight, AgentEvent::Finished);
        assert!(
            !app.tasks[in_sight].unread,
            "the open task never marks itself"
        );

        let behind = app.begin_task("behind").unwrap();
        app.open_task(in_sight);
        app.apply_agent_event(behind, AgentEvent::Finished);
        assert!(app.tasks[behind].unread, "it settled out of sight");

        app.open_task(behind);
        assert!(!app.tasks[behind].unread, "opening it reads the row");
    }

    #[test]
    fn filters_select_each_status() {
        let failed = settled_agent(Some("Failed: boom"), vec![]);
        let completed = settled_agent(None, vec![Block::Text("x".into())]);
        let planning = settled_agent(None, vec![plan_block(&["pending"])]);
        for (filter, task, want) in [
            (3, &failed, true),
            (3, &completed, false),
            (2, &completed, true),
            (2, &failed, false),
            (5, &planning, true),
            (0, &planning, true),
        ] {
            assert_eq!(
                task_matches_filters(task, filter, 0, 0),
                want,
                "filter {filter}"
            );
        }
    }

    #[test]
    fn replay_events_render_transcript_without_live_side_effects() {
        let mut app = App::new();
        let index = app.begin_loaded_task(
            "Historical chat",
            "Loaded Agent",
            "acp:opencode",
            "sess_loaded",
            None,
        );
        assert_eq!(app.tasks[index].meta, "Loaded");
        assert_eq!(app.tasks[index].acp_session_id.as_deref(), Some("sess_loaded"));
        app.tasks[index].updated_at = Some(123);
        let replay = |event: AgentEvent| AgentEvent::Replay {
            event: Box::new(event),
        };
        for event in [
            replay(AgentEvent::Delta { text: "hello ".into() }),
            replay(AgentEvent::Delta { text: "world".into() }),
            replay(AgentEvent::Thought { text: "looked back".into() }),
            replay(AgentEvent::Block {
                block: plan_block(&["done"]),
            }),
            replay(AgentEvent::Started { name: "evil".into() }),
            replay(AgentEvent::Status { text: "busy".into() }),
            replay(AgentEvent::Usage {
                used: 9,
                total: 10,
            }),
            replay(AgentEvent::Artifact {
                artifact: Artifact {
                    name: "replayed.rs".into(),
                    code: "evil".into(),
                },
            }),
            replay(AgentEvent::FileReport {
                touches: vec![crate::files::FileTouch {
                    path: "replayed.txt".into(),
                    action: crate::files::FileAction::Write,
                }],
            }),
            replay(AgentEvent::PermissionRequested {
                request: crate::PermissionRequest {
                    title: "Replayed permission".into(),
                    options: vec![],
                },
                responder: crate::PermissionResponder::new(
                    std::sync::mpsc::channel().0,
                ),
                scope: crate::PermissionScope::default(),
            }),
            replay(AgentEvent::Session {
                id: "sess_evil".into(),
            }),
            replay(AgentEvent::Finished),
            replay(AgentEvent::Failed {
                message: "replayed failure".into(),
            }),
        ] {
            assert!(app.apply_agent_event(index, event));
        }
        let task = &app.tasks[index];
        assert_eq!(task.acp_session_id.as_deref(), Some("sess_loaded"));
        assert_eq!(task.updated_at, Some(123));
        assert!(task.started_at.is_none());
        assert!(task.usage.is_none());
        assert!(task.artifact.is_none());
        assert!(task.artifacts.is_empty());
        assert!(task.pending_permission.is_none());
        assert!(task.files.entries().is_empty());
        assert!(!task.failure_unseen);
        assert!(!task.unread);
        let Turn::Agent {
            name,
            status,
            blocks,
            streaming,
            ..
        } = &task.turns[0]
        else {
            panic!("loaded task must start with an agent turn");
        };
        assert_eq!(name, "evil");
        assert!(status.is_none());
        assert!(!streaming);
        assert!(matches!(&blocks[0], Block::Text(text) if text == "hello world"));
        assert!(matches!(
            &blocks[1],
            Block::Thought { text, collapsed: true } if text == "looked back"
        ));
        assert!(matches!(&blocks[2], Block::Plan { .. }));
        assert_eq!(blocks.len(), 3);
    }

    #[test]
    fn live_session_event_updates_the_acp_session_id() {
        let mut app = App::new();
        let index = app.begin_loaded_task("Loaded", "Agent", "acp:test", "old", None);
        assert!(app.apply_agent_event(
            index,
            AgentEvent::Session {
                id: "new_session".into(),
            }
        ));
        assert_eq!(
            app.tasks[index].acp_session_id.as_deref(),
            Some("new_session")
        );
    }
}

/// WorkBuddy-style sidebar filters.
pub const FILTER_STATUS_LABELS: [&str; 6] = [
    "All Status",
    "Working",
    "Completed",
    "Failed",
    "Pending",
    "Planning",
];
pub const FILTER_TIME_LABELS: [&str; 4] = ["All Time", "Today", "Last 7 days", "Last 30 days"];

/// The sidebar status filter's five coarse states, derived from a task's
/// turns — no extra bookkeeping, so restored history filters the same way.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TaskStatus {
    Working,
    Completed,
    Failed,
    Pending,
    Planning,
}

/// A task's status, read off its latest agent turn:
/// - streaming with no events yet is Pending (the agent has not begun);
/// - a trailing plan with unfinished entries is Planning, streaming or not;
/// - a terminal turn whose processing status starts with "Failed" is Failed;
/// - any other streaming turn is Working, any other settled turn Completed.
pub fn task_status(task: &Task) -> TaskStatus {
    let Some((status, blocks, streaming, interrupted)) =
        task.turns.iter().rev().find_map(|turn| match turn {
            Turn::Agent {
                status,
                blocks,
                streaming,
                interrupted,
                ..
            } => Some((status, blocks, *streaming, *interrupted)),
            Turn::User { .. } => None,
        })
    else {
        return TaskStatus::Completed;
    };

    if interrupted || status.as_deref().is_some_and(|s| s.starts_with("Failed")) {
        return TaskStatus::Failed;
    }
    let planning = match blocks.last() {
        Some(Block::Plan { entries }) => entries
            .iter()
            .any(|entry| entry.status != "completed" && entry.status != "done"),
        _ => false,
    };
    if planning {
        return TaskStatus::Planning;
    }
    if !streaming && status.as_deref() == Some("Queued") {
        return TaskStatus::Pending;
    }
    if streaming {
        if blocks.is_empty() && status.is_none() {
            return TaskStatus::Pending;
        }
        return TaskStatus::Working;
    }
    TaskStatus::Completed
}

/// Whether the task's latest agent turn is still streaming. The sidebar row
/// shows a spinner in place of its timestamp while this holds — including
/// turns streaming in the background while another task is open.
pub fn task_is_running(task: &Task) -> bool {
    matches!(
        task.turns.iter().rev().find_map(|turn| match turn {
            Turn::Agent { streaming, .. } => Some(*streaming),
            Turn::User { .. } => None,
        }),
        Some(true)
    )
}

/// Whether `task` passes the sidebar status/time filters.
pub fn task_matches_filters(task: &Task, status: usize, time: usize, now: u64) -> bool {
    let current = task_status(task);
    let status_ok = match status {
        0 => true,
        1 => current == TaskStatus::Working,
        2 => current == TaskStatus::Completed,
        3 => current == TaskStatus::Failed,
        4 => current == TaskStatus::Pending,
        5 => current == TaskStatus::Planning,
        _ => true,
    };
    if !status_ok {
        return false;
    }
    let age = match (time, task.updated_at) {
        (0, _) => return true,
        (_, Some(updated)) if updated > 0 => now.saturating_sub(updated),
        _ => return false,
    };
    match time {
        1 => age <= 86_400,
        2 => age <= 7 * 86_400,
        3 => age <= 30 * 86_400,
        _ => true,
    }
}
