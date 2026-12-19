//! `eb-plugin-ext-loader` — discovers out-of-process EvoBuddy plugins and
//! hosts their stdio NDJSON channel.
//!
//! This is the *only* crate that implements the external contract. External
//! plugins never link `eb-api`; they are separate binaries that speak
//! `plugin.json` + JSON-RPC over stdio. The host-facing surface here is a set
//! of free functions the `eb` binary calls (web server, shell, shutdown).
//!
//! [`rescan`], [`enable`], [`disable`] and [`unload`] are the management
//! surface (spec §2.7). They mutate the same registry the mount pass fills, so
//! a plugin can be switched off, hot-replaced, or dropped without restarting
//! the host. Disabling and unloading both shut the child down — the reaping
//! guarantee is asserted in the tests at the bottom of this file.

mod manifest;
mod runtime;
mod spool;
mod state;

use std::collections::{BTreeSet, HashMap};
use std::path::PathBuf;
use std::sync::{Arc, Mutex, OnceLock};

use eb_api::contrib::{self, NavRow, WorkbenchSpec};
use eb_api::process::ProcessSupervisor;
use eb_api::{CordisError, EbPlugin, Ui};
use serde_json::{json, Value};

pub use manifest::{Discovered, RejectedManifest};
pub use runtime::{Phase, PluginRuntime, RpcFailure, MAX_FRAME};

/// Host-wide registry: the live plugin set plus where the switches are stored.
struct Registry {
    supervisor: Option<Arc<dyn ProcessSupervisor>>,
    table: Table,
    state_path: PathBuf,
    /// The disabled set as it last reached disk, so a scan that agrees with the
    /// file writes nothing.
    written: BTreeSet<String>,
    /// Why the persisted disabled set could not be read or written. The
    /// in-memory switches stay effective either way.
    state_error: Option<String>,
}

static REGISTRY: OnceLock<Mutex<Registry>> = OnceLock::new();

fn registry() -> &'static Mutex<Registry> {
    REGISTRY.get_or_init(|| {
        let state_path = state::default_state_path();
        let (disabled, problem) = match state::load(&state_path) {
            Ok(disabled) => (disabled, None),
            Err(reason) => (
                BTreeSet::new(),
                Some(format!("{}: {reason}", state_path.display())),
            ),
        };
        let on_disk = disabled.clone();
        Mutex::new(Registry {
            supervisor: None,
            written: on_disk,
            table: Table::new(disabled),
            state_path,
            state_error: problem,
        })
    })
}

/// Write the disabled set out, remembering a failure instead of swallowing it.
fn persist(registry: &mut Registry) {
    registry.state_error = state::save(&registry.state_path, &registry.table.disabled)
        .err()
        .map(|reason| format!("{} 无法写入：{reason}", registry.state_path.display()));
    if registry.state_error.is_none() {
        registry.written = registry.table.disabled.clone();
    }
}

/// Let a scan's pruning reach disk, but only if the file does not already say the
/// same thing — and never over a file this session could not read, which still
/// holds what the user asked for and is shown to them as it is.
fn settle_state(registry: &mut Registry) {
    if registry.state_error.is_none() && registry.written != registry.table.disabled {
        persist(registry);
    }
}

/// The live plugin set, held apart from the process-global so the rescan and
/// enable/disable logic is testable without touching `HOME`.
struct Table {
    runtimes: HashMap<String, Arc<PluginRuntime>>,
    /// Canonical `web_dir` + entry file per plugin id, for the web server.
    web_roots: HashMap<String, (PathBuf, String)>,
    /// Registration order, so a rescan cannot reshuffle the sidebar.
    order: Vec<String>,
    disabled: BTreeSet<String>,
    /// Runtimes that left the table but whose process is still running. Ending
    /// a plugin can take its whole grace period, so the lock holder drains this
    /// after releasing the registry lock instead of shutting down in place.
    pending_shutdown: Vec<Arc<PluginRuntime>>,
    /// Manifests refused by the last discovery pass. Kept for the Plugins
    /// page only: no id, token, route, runtime, or state-file entry is created.
    rejected: Vec<RejectedManifest>,
}

impl Table {
    fn new(disabled: BTreeSet<String>) -> Self {
        Self {
            runtimes: HashMap::new(),
            web_roots: HashMap::new(),
            order: Vec::new(),
            disabled,
            pending_shutdown: Vec::new(),
            rejected: Vec::new(),
        }
    }

    fn is_enabled(&self, id: &str) -> bool {
        !self.disabled.contains(id)
    }

    /// Bring the table in line with a fresh directory scan: unknown ids are
    /// registered, ids whose root or version moved are replaced, ids that
    /// disappeared from disk are unloaded. A replaced or vanished plugin has its
    /// child shut down first, so no process outlives its registry entry.
    ///
    /// `build` is a seam: production registers with [`PluginRuntime::new`],
    /// tests point a runtime at a scratch data directory instead of `~/.evobuddy`.
    fn sync(
        &mut self,
        discovered: Vec<Discovered>,
        build: &dyn Fn(Discovered) -> Arc<PluginRuntime>,
    ) -> Changes {
        let mut changes = Changes::default();
        let mut seen: BTreeSet<String> = BTreeSet::new();
        for found in discovered {
            let id = found.manifest.id.clone();
            seen.insert(id.clone());
            let known = self.runtimes.get(&id).cloned();
            if let Some(current) = known {
                if same_content(&current, &found) {
                    continue;
                }
                self.pending_shutdown.push(current);
                changes.updated.push(id.clone());
            } else {
                changes.added.push(id.clone());
                self.order.push(id.clone());
            }
            match found.manifest.workbench.as_ref() {
                Some(wb) => {
                    self.web_roots
                        .insert(id.clone(), (wb.web_root.clone(), wb.entry_html.clone()));
                }
                None => {
                    self.web_roots.remove(&id);
                }
            }
            self.runtimes.insert(id, build(found));
        }

        let vanished: Vec<String> = self
            .order
            .iter()
            .filter(|id| !seen.contains(id.as_str()))
            .cloned()
            .collect();
        for id in vanished {
            self.retire(&id, Some(&mut changes.removed));
        }
        // A plugin that is off disk has no switch worth remembering.
        self.disabled.retain(|id| self.runtimes.contains_key(id));

        for list in [
            &mut changes.added,
            &mut changes.updated,
            &mut changes.removed,
        ] {
            list.sort();
        }
        changes
    }

    /// Apply one discovery pass: refresh the rejected-list snapshot and sync the
    /// accepted manifests. A rescan always revalidates every manifest because
    /// nothing is cached as rejected.
    fn sync_scan(
        &mut self,
        scan: manifest::Discovery,
        build: &dyn Fn(Discovered) -> Arc<PluginRuntime>,
    ) -> Changes {
        self.rejected = scan.rejected;
        self.sync(scan.accepted, build)
    }

    /// Drop one plugin from the table, reaping its process.
    fn retire(&mut self, id: &str, log: Option<&mut Vec<String>>) {
        if let Some(runtime) = self.runtimes.remove(id) {
            self.pending_shutdown.push(runtime);
            if let Some(log) = log {
                log.push(id.to_string());
            }
        }
        self.web_roots.remove(id);
        self.order.retain(|known| known != id);
        self.disabled.remove(id);
    }

    fn set_enabled(&mut self, id: &str, enabled: bool) -> Result<(), String> {
        let runtime = self
            .runtimes
            .get(id)
            .cloned()
            .ok_or_else(|| format!("no external plugin named '{id}'"))?;
        if enabled {
            self.disabled.remove(id);
        } else {
            self.disabled.insert(id.to_string());
            // The switch ends the process, it does not merely block new calls.
            self.pending_shutdown.push(runtime);
        }
        Ok(())
    }

    /// Hands over the processes the caller still has to end. Empty means the
    /// table change spawned nothing to reap.
    fn take_pending_shutdown(&mut self) -> Vec<Arc<PluginRuntime>> {
        std::mem::take(&mut self.pending_shutdown)
    }

    fn enabled(&self) -> Vec<Arc<PluginRuntime>> {
        self.order
            .iter()
            .filter_map(|id| self.runtimes.get(id))
            .filter(|runtime| self.is_enabled(&runtime.discovered.manifest.id))
            .cloned()
            .collect()
    }

    fn entries(&self) -> Vec<PluginEntry> {
        self.order
            .iter()
            .filter_map(|id| self.runtimes.get(id))
            .map(|runtime| PluginEntry {
                id: runtime.discovered.manifest.id.clone(),
                version: runtime.discovered.manifest.version.clone(),
                root: runtime.discovered.root.clone(),
                nav_label: runtime.discovered.manifest.nav_label.clone(),
                enabled: self.is_enabled(&runtime.discovered.manifest.id),
                phase: runtime.phase(),
                capabilities: runtime.capabilities(),
                has_backend: runtime.discovered.manifest.backend.is_some(),
                has_web: runtime.discovered.manifest.workbench.is_some(),
            })
            .collect()
    }

    fn nav_specs(&self) -> Vec<NavSpec> {
        self.enabled()
            .into_iter()
            .filter(|runtime| !runtime.discovered.manifest.nav_label.is_empty())
            .map(|runtime| {
                let manifest = &runtime.discovered.manifest;
                NavSpec {
                    id: manifest.id.clone(),
                    glyph: manifest.nav_glyph.clone(),
                    label: manifest.nav_label.clone(),
                    badge: manifest.nav_badge.clone(),
                }
            })
            .collect()
    }

    fn workbench_specs(&self) -> Vec<WorkbenchSpec> {
        self.enabled()
            .into_iter()
            .filter_map(|runtime| manifest::workbench_spec(&runtime.discovered))
            .collect()
    }
}

/// A plugin and its state as the management surface shows it.
#[derive(Clone, Debug)]
pub struct PluginEntry {
    pub id: String,
    pub version: String,
    pub root: PathBuf,
    pub nav_label: String,
    pub enabled: bool,
    pub phase: Phase,
    /// Empty until the handshake, and clipped to the baseline once degraded.
    pub capabilities: Vec<String>,
    pub has_backend: bool,
    pub has_web: bool,
}

/// What a rescan changed.
#[derive(Clone, Debug, Default)]
pub struct Changes {
    pub added: Vec<String>,
    pub updated: Vec<String>,
    pub removed: Vec<String>,
}

impl Changes {
    pub fn is_empty(&self) -> bool {
        self.added.is_empty() && self.updated.is_empty() && self.removed.is_empty()
    }

    pub fn summary(&self) -> String {
        let part = |name: &str, ids: &[String]| -> Option<String> {
            (!ids.is_empty()).then(|| format!("{name} {}", ids.join(", ")))
        };
        let parts: Vec<String> = [
            part("新增", &self.added),
            part("更新", &self.updated),
            part("移除", &self.removed),
        ]
        .into_iter()
        .flatten()
        .collect();
        if parts.is_empty() {
            "无变化".to_string()
        } else {
            parts.join("；")
        }
    }
}

/// A re-read manifest counts as a different plugin only when its root or
/// version moved; assets under the same version are served from disk live.
fn same_content(current: &PluginRuntime, found: &Discovered) -> bool {
    current.discovered.root == found.root
        && current.discovered.manifest.version == found.manifest.version
}

type EventSink = Arc<dyn Fn(&str, &str, Value) + Send + Sync>;
type HostAction = Arc<dyn Fn(&str, &str, &Value) + Send + Sync>;

static EVENT_SINK: OnceLock<Mutex<Option<EventSink>>> = OnceLock::new();
static HOST_ACTION: OnceLock<Mutex<Option<HostAction>>> = OnceLock::new();

fn event_sink_slot() -> &'static Mutex<Option<EventSink>> {
    EVENT_SINK.get_or_init(|| Mutex::new(None))
}

fn host_action_slot() -> &'static Mutex<Option<HostAction>> {
    HOST_ACTION.get_or_init(|| Mutex::new(None))
}

/// The host installs one sink that receives every plugin's `event.emit`
/// notifications as `(plugin_id, topic, payload)`.
pub fn set_event_sink(sink: EventSink) {
    *event_sink_slot().lock().unwrap() = Some(sink);
}

/// The host installs the handler for plugin `host.action` frames as
/// `(plugin_id, type, params)`. Only the types named in
/// [`HOST_ACTION_TYPES`] reach it; anything else is reported back to the
/// plugin page as a `plugin.action_rejected` event.
pub fn set_host_action_handler(handler: HostAction) {
    *host_action_slot().lock().unwrap() = Some(handler);
}

/// The `host.action` types the host understands. A plugin that announces a
/// different set is not wrong — the extras simply get rejected.
pub const HOST_ACTION_TYPES: &[&str] = &["draft_chat_prompt", "open_eb_action"];

fn emit_event(plugin_id: &str, topic: &str, payload: Value) {
    if let Some(sink) = event_sink_slot().lock().unwrap().clone() {
        sink(plugin_id, topic, payload);
    }
}

fn apply_host_action(plugin_id: &str, kind: &str, params: &Value) {
    if let Some(handler) = host_action_slot().lock().unwrap().clone() {
        handler(plugin_id, kind, params);
    }
}

/// The rutis-mounted face of the loader. Mounting scans the plugin dirs,
/// registers every valid manifest, and contributes each *enabled* plugin's nav
/// row and workbench spec — after this, the plugin's UI exists even though its
/// process has not been spawned yet (`activation: "on_open"`).
pub struct ExtLoaderPlugin {
    supervisor: Arc<dyn ProcessSupervisor>,
}

impl ExtLoaderPlugin {
    pub fn new(supervisor: Arc<dyn ProcessSupervisor>) -> Self {
        Self { supervisor }
    }
}

impl EbPlugin for ExtLoaderPlugin {
    fn id(&self) -> &'static str {
        "eb-plugin-ext-loader"
    }

    fn mount(&self, ui: &Ui) -> Result<(), CordisError> {
        let scan = manifest::discover_all();
        let (runtimes, stopping) = {
            let mut registry = registry().lock().unwrap();
            registry.supervisor = Some(self.supervisor.clone());
            let supervisor = self.supervisor.clone();
            registry.table.sync_scan(scan, &move |found| {
                PluginRuntime::new(found, supervisor.clone())
            });
            settle_state(&mut registry);
            (
                registry.table.enabled(),
                registry.table.take_pending_shutdown(),
            )
        };
        end_processes(stopping);
        // Contribute UI declarations for every enabled plugin.
        for runtime in runtimes {
            if let Some(row) = nav_row(&runtime.discovered) {
                contrib::nav_row(ui, row);
            }
            if let Some(spec) = manifest::workbench_spec(&runtime.discovered) {
                contrib::workbench(ui, spec);
            }
        }
        Ok(())
    }
}

/// The sidebar row for a workbench plugin. Strings are leaked: [`NavRow`] is
/// `&'static str` by contract, and the mount pass contributes rows once.
fn nav_row(found: &Discovered) -> Option<NavRow> {
    let manifest = &found.manifest;
    if manifest.nav_label.is_empty() {
        return None;
    }
    let leak = |s: &str| -> &'static str { Box::leak(s.to_string().into_boxed_str()) };
    Some(NavRow {
        glyph: leak(&manifest.nav_glyph),
        label: leak(&manifest.nav_label),
        badge: leak(&manifest.nav_badge),
        unbuilt_route: leak(&manifest.id),
    })
}

/// What the shell needs to draw one plugin row without leaking: the same data
/// as [`nav_row`] but owned, for a sidebar rebuilt at runtime (spec §2.7).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NavSpec {
    pub id: String,
    pub glyph: String,
    pub label: String,
    pub badge: String,
}

// ---- host-facing API -------------------------------------------------

fn runtime_for(id: &str) -> Result<Arc<PluginRuntime>, RpcFailure> {
    let registry = registry().lock().unwrap();
    let runtime = registry
        .table
        .runtimes
        .get(id)
        .cloned()
        .ok_or_else(|| RpcFailure {
            code: -32602,
            message: format!("no external plugin named '{id}'"),
        })?;
    if !registry.table.is_enabled(id) {
        return Err(RpcFailure {
            code: -32000,
            message: format!("插件 '{id}' 已被禁用"),
        });
    }
    Ok(runtime)
}

/// `rpc.invoke` from the web bridge: `(plugin_id, cmd, args)`.
pub fn invoke(id: &str, cmd: &str, args: Value) -> Result<Value, RpcFailure> {
    runtime_for(id)?.invoke(cmd, args)
}

/// Non-blocking warm-up for `activation: "on_open"`: the shell calls this
/// when the plugin's workbench route is selected; the actual handshake runs
/// on the runtime's own thread. A disabled plugin is never spawned.
pub fn warm(id: &str) {
    if let Ok(runtime) = runtime_for(id) {
        if runtime.discovered.manifest.backend.is_some() {
            runtime.warm();
        }
    }
}

/// Canonical asset root + entry file for the plugin web server. `None` for a
/// disabled plugin, so its page stops being served along with its backend.
pub fn web_root(id: &str) -> Option<(PathBuf, String)> {
    let registry = registry().lock().unwrap();
    if !registry.table.is_enabled(id) {
        return None;
    }
    registry.table.web_roots.get(id).cloned()
}

/// Lifecycle state for UI badges, if a surface wants one.
pub fn status(id: &str) -> Option<Phase> {
    registry()
        .lock()
        .unwrap()
        .table
        .runtimes
        .get(id)
        .map(|runtime| runtime.phase())
}

/// Every known plugin, in registration order, switched on or not.
pub fn list() -> Vec<PluginEntry> {
    registry().lock().unwrap().table.entries()
}

/// Manifests refused by the most recent discovery pass, for the Plugins
/// page's rejected-list section. These never entered the runtime registry.
pub fn rejected() -> Vec<RejectedManifest> {
    registry().lock().unwrap().table.rejected.clone()
}

/// Whether the management surface can reach this plugin. An id that was never
/// discovered is not enabled: there is nothing to reach.
pub fn is_enabled(id: &str) -> bool {
    let registry = registry().lock().unwrap();
    registry.table.runtimes.contains_key(id) && registry.table.is_enabled(id)
}

/// Rows for the enabled plugins, owned, for a sidebar rebuilt at runtime.
/// Order matches [`workbench_specs`].
pub fn nav_specs() -> Vec<NavSpec> {
    registry().lock().unwrap().table.nav_specs()
}

/// Workbench declarations for the enabled plugins, for a stack that gains and
/// loses pages without a restart.
pub fn workbench_specs() -> Vec<WorkbenchSpec> {
    registry().lock().unwrap().table.workbench_specs()
}

/// Re-scan the plugin directories: pick up installed plugins, replace the ones
/// whose version moved, unload the ones that disappeared.
pub fn rescan() -> Result<Changes, String> {
    let scan = manifest::discover_all();
    let (changes, stopping) = {
        let mut registry = registry().lock().unwrap();
        let supervisor = registry
            .supervisor
            .clone()
            .ok_or("loader 尚未挂载，无法派生子进程")?;
        let changes = registry
            .table
            .sync_scan(scan, &move |found| PluginRuntime::new(found, supervisor.clone()));
        settle_state(&mut registry);
        (changes, registry.table.take_pending_shutdown())
    };
    end_processes(stopping);
    for id in changes
        .added
        .iter()
        .chain(changes.updated.iter())
        .chain(changes.removed.iter())
    {
        emit_event(id, "plugin.rescan", json!({ "changes": changes.summary() }));
    }
    Ok(changes)
}

/// Switch a plugin on: its nav row and page become reachable again. The child
/// still starts lazily, on the first call.
pub fn enable(id: &str) -> Result<(), String> {
    set_enabled(id, true)
}

/// Switch a plugin off, which also ends its process.
pub fn disable(id: &str) -> Result<(), String> {
    set_enabled(id, false)
}

fn set_enabled(id: &str, enabled: bool) -> Result<(), String> {
    let stopping = {
        let mut registry = registry().lock().unwrap();
        registry.table.set_enabled(id, enabled)?;
        persist(&mut registry);
        registry.table.take_pending_shutdown()
    };
    end_processes(stopping);
    emit_event(
        id,
        if enabled { "plugin.enabled" } else { "plugin.disabled" },
        json!({ "enabled": enabled }),
    );
    Ok(())
}

/// Drop a plugin from this session's registry and reap its process. The files
/// on disk stay, so a later [`rescan`] re-registers it.
pub fn unload(id: &str) -> Result<(), String> {
    let stopping = {
        let mut registry = registry().lock().unwrap();
        if !registry.table.runtimes.contains_key(id) {
            return Err(format!("no external plugin named '{id}'"));
        }
        registry.table.retire(id, None);
        persist(&mut registry);
        registry.table.take_pending_shutdown()
    };
    end_processes(stopping);
    emit_event(id, "plugin.unloaded", json!({}));
    Ok(())
}

/// Why the disabled set could not be read or written, for the management page.
pub fn state_error() -> Option<String> {
    registry().lock().unwrap().state_error.clone()
}

/// Ends the processes a table change orphaned. Deliberately called with the
/// registry lock released: one plugin that ignores `system.shutdown` costs its
/// own grace period, not every other plugin's `invoke`/`list`/`web_root`.
fn end_processes(stopping: Vec<Arc<PluginRuntime>>) {
    for runtime in stopping {
        runtime.shutdown();
    }
}

/// Graceful `system.shutdown` + process-group kill for every plugin.
/// Called from host shutdown paths.
pub fn shutdown_all() {
    let runtimes: Vec<Arc<PluginRuntime>> = registry()
        .lock()
        .unwrap()
        .table
        .runtimes
        .values()
        .cloned()
        .collect();
    for runtime in runtimes {
        runtime.shutdown();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::runtime::RuntimePaths;
    use eb_api::process::{ManagedChild, ManagedPid, ManagedProcessInfo, SidecarSpec};
    use std::sync::atomic::{AtomicUsize, Ordering};

    /// A supervisor that really spawns and really reaps, so the "unloading
    /// leaves no child behind" claim is about OS processes and not a mock.
    struct CountingSupervisor {
        children: Mutex<HashMap<ManagedPid, std::process::Child>>,
        spawned: AtomicUsize,
        stopped: Mutex<Vec<u64>>,
    }

    impl CountingSupervisor {
        fn new() -> Self {
            Self {
                children: Mutex::new(HashMap::new()),
                spawned: AtomicUsize::new(0),
                stopped: Mutex::new(Vec::new()),
            }
        }

        fn alive_pids(&self) -> Vec<u64> {
            self.children.lock().unwrap().keys().map(|pid| pid.0).collect()
        }
    }

    impl ProcessSupervisor for CountingSupervisor {
        fn spawn_managed(&self, _plugin_id: &str, _spec: SidecarSpec) -> Result<ManagedPid, String> {
            Err("the registry tests only use stdio channels".to_string())
        }

        fn spawn_channel(&self, _plugin_id: &str, spec: SidecarSpec) -> Result<ManagedChild, String> {
            let mut child = std::process::Command::new(&spec.program)
                .args(&spec.args)
                .stdin(std::process::Stdio::piped())
                .stdout(std::process::Stdio::piped())
                .stderr(std::process::Stdio::null())
                .spawn()
                .map_err(|error| error.to_string())?;
            self.spawned.fetch_add(1, Ordering::SeqCst);
            let pid = ManagedPid(child.id() as u64);
            let stdin = child.stdin.take();
            let stdout = child.stdout.take();
            self.children.lock().unwrap().insert(pid, child);
            Ok(ManagedChild { pid, stdin, stdout })
        }

        fn stop_managed(&self, pid: ManagedPid) -> Result<(), String> {
            let child = self.children.lock().unwrap().remove(&pid);
            if let Some(mut child) = child {
                let _ = child.kill();
                let _ = child.wait();
            }
            self.stopped.lock().unwrap().push(pid.0);
            Ok(())
        }

        fn list_managed(&self, plugin_id: &str) -> Vec<ManagedProcessInfo> {
            self.children
                .lock()
                .unwrap()
                .keys()
                .copied()
                .map(|pid| ManagedProcessInfo {
                    pid,
                    plugin_id: plugin_id.to_string(),
                    name: "fixture".to_string(),
                    running: true,
                })
                .collect()
        }
    }

    fn fixture_root() -> PathBuf {
        PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/ext-fixture")
    }

    fn discovered(version: &str) -> Discovered {
        let manifest = json!({
            "schema_version": 1,
            "id": "table-plugin",
            "version": version,
            "nav": {"glyph": "T", "label": "Table", "badge": "3"},
            "workbench": {"web_dir": "web", "entry_html": "index.html"},
            "backend": {"command": "backend/ndjson_plugin.sh", "args": ["--stdio"]}
        });
        manifest::parse(&fixture_root(), &manifest.to_string()).unwrap()
    }

    /// Each runtime gets its own scratch data root so a test cannot leave
    /// residue under `~/.evobuddy` or inherit another plugin's spool.
    struct Scratch {
        base: PathBuf,
    }

    impl Scratch {
        fn new(tag: &str) -> Self {
            static SEQUENCES: AtomicUsize = AtomicUsize::new(0);
            let base = std::env::temp_dir().join(format!(
                "eb-table-{tag}-{}-{}",
                std::process::id(),
                SEQUENCES.fetch_add(1, Ordering::SeqCst)
            ));
            let _ = std::fs::remove_dir_all(&base);
            Self { base }
        }

        fn build(&self, supervisor: &Arc<CountingSupervisor>) -> impl Fn(Discovered) -> Arc<PluginRuntime> + '_ {
            let supervisor = supervisor.clone();
            let base = self.base.clone();
            move |found: Discovered| {
                let paths = RuntimePaths::under(&base, &found.manifest.id);
                PluginRuntime::with_paths(found, supervisor.clone(), paths)
            }
        }
    }

    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.base);
        }
    }

    #[test]
    fn a_first_sync_registers_the_plugin_without_spawning_it() {
        let supervisor = Arc::new(CountingSupervisor::new());
        let scratch = Scratch::new("first");
        let mut table = Table::new(BTreeSet::new());
        let changes = table.sync(vec![discovered("1.0.0")], &scratch.build(&supervisor));

        assert_eq!(changes.added, vec!["table-plugin".to_string()]);
        assert!(changes.updated.is_empty() && changes.removed.is_empty());
        let entries = table.entries();
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].version, "1.0.0");
        assert_eq!(entries[0].nav_label, "Table");
        assert!(entries[0].enabled && entries[0].has_backend && entries[0].has_web);
        assert!(matches!(entries[0].phase, Phase::Stopped));
        assert!(supervisor.alive_pids().is_empty(), "sync must not start a child");
        assert_eq!(table.web_roots["table-plugin"].1, "index.html");
        assert_eq!(table.nav_specs().len(), 1);
        assert_eq!(table.workbench_specs().len(), 1);
    }

    #[test]
    fn re_reading_an_unchanged_manifest_changes_nothing() {
        let supervisor = Arc::new(CountingSupervisor::new());
        let scratch = Scratch::new("same");
        let mut table = Table::new(BTreeSet::new());
        table.sync(vec![discovered("1.0.0")], &scratch.build(&supervisor));
        let changes = table.sync(vec![discovered("1.0.0")], &scratch.build(&supervisor));

        assert!(changes.is_empty(), "{}", changes.summary());
        assert_eq!(table.order, vec!["table-plugin".to_string()]);
    }

    #[test]
    fn a_version_bump_replaces_the_runtime_and_keeps_its_slot() {
        let supervisor = Arc::new(CountingSupervisor::new());
        let scratch = Scratch::new("bump");
        let mut table = Table::new(BTreeSet::new());
        table.sync(vec![discovered("1.0.0")], &scratch.build(&supervisor));
        let old = table.runtimes["table-plugin"].clone();

        let changes = table.sync(vec![discovered("2.0.0")], &scratch.build(&supervisor));
        assert_eq!(changes.updated, vec!["table-plugin".to_string()]);
        assert!(changes.added.is_empty());
        assert_eq!(table.entries()[0].version, "2.0.0");
        assert_eq!(table.order, vec!["table-plugin".to_string()]);
        assert!(!Arc::ptr_eq(&old, &table.runtimes["table-plugin"]));
    }

    #[test]
    fn a_vanished_plugin_is_unloaded_and_its_child_reaped() {
        let supervisor = Arc::new(CountingSupervisor::new());
        let scratch = Scratch::new("vanish");
        let mut table = Table::new(BTreeSet::new());
        table.sync(vec![discovered("1.0.0")], &scratch.build(&supervisor));
        let runtime = table.runtimes["table-plugin"].clone();
        runtime.invoke("ping", json!({})).unwrap();
        assert!(matches!(runtime.phase(), Phase::Ready));
        let pids = supervisor.alive_pids();
        assert_eq!(pids.len(), 1, "one child while the plugin is live");

        let changes = table.sync(vec![], &scratch.build(&supervisor));
        assert_eq!(changes.removed, vec!["table-plugin".to_string()]);
        assert!(table.entries().is_empty());
        assert!(table.web_roots.is_empty());
        assert!(table.nav_specs().is_empty());
        // The table hands the process over instead of ending it under the lock,
        // so a plugin that ignores `system.shutdown` cannot stall every caller.
        let stale = table.take_pending_shutdown();
        assert_eq!(stale.len(), 1, "退场的运行时必须交给调用者收尾");
        assert_eq!(
            supervisor.alive_pids(),
            pids,
            "交接时进程仍未被锁内收尾"
        );
        end_processes(stale);
        assert!(
            supervisor.alive_pids().is_empty(),
            "卸载后仍有子进程: {:?}",
            supervisor.alive_pids()
        );
        assert_eq!(supervisor.stopped.lock().unwrap().as_slice(), pids.as_slice());
        assert!(!matches!(runtime.phase(), Phase::Ready), "{:?}", runtime.phase());
    }

    #[test]
    fn disabling_ends_the_child_and_hides_every_surface() {
        let supervisor = Arc::new(CountingSupervisor::new());
        let scratch = Scratch::new("disable");
        let mut table = Table::new(BTreeSet::new());
        table.sync(vec![discovered("1.0.0")], &scratch.build(&supervisor));
        let runtime = table.runtimes["table-plugin"].clone();
        runtime.invoke("ping", json!({})).unwrap();
        assert_eq!(supervisor.alive_pids().len(), 1);

        let pids = supervisor.alive_pids();
        table.set_enabled("table-plugin", false).unwrap();
        let stale = table.take_pending_shutdown();
        assert_eq!(stale.len(), 1, "开关必须交接进程，而不是在锁内等它退");
        assert_eq!(supervisor.alive_pids(), pids, "锁内不得收尾");
        end_processes(stale);
        assert!(supervisor.alive_pids().is_empty(), "禁用必须结束子进程");
        assert!(!table.entries()[0].enabled);
        assert!(table.nav_specs().is_empty());
        assert!(table.workbench_specs().is_empty());
        assert!(!table.is_enabled("table-plugin"));

        table.set_enabled("table-plugin", true).unwrap();
        assert!(table.entries()[0].enabled);
        assert_eq!(table.nav_specs().len(), 1);
        assert_eq!(table.workbench_specs().len(), 1);
        assert_eq!(supervisor.alive_pids().len(), 0, "启用不会立刻起进程");
    }

    #[test]
    fn a_disabled_id_survives_a_rescan_of_the_same_plugin() {
        let supervisor = Arc::new(CountingSupervisor::new());
        let scratch = Scratch::new("sticky");
        let mut table = Table::new(BTreeSet::new());
        table.sync(vec![discovered("1.0.0")], &scratch.build(&supervisor));
        table.set_enabled("table-plugin", false).unwrap();

        table.sync(vec![discovered("1.0.0")], &scratch.build(&supervisor));
        assert!(!table.is_enabled("table-plugin"), "重扫不得把禁用洗回启用");
        table.sync(vec![discovered("2.0.0")], &scratch.build(&supervisor));
        assert!(!table.is_enabled("table-plugin"));
    }

    #[test]
    fn a_replaced_version_resets_the_negotiated_capability_set() {
        let supervisor = Arc::new(CountingSupervisor::new());
        let scratch = Scratch::new("reset");
        let mut table = Table::new(BTreeSet::new());
        table.sync(vec![discovered("1.0.0")], &scratch.build(&supervisor));
        let old = table.runtimes["table-plugin"].clone();
        old.invoke("ping", json!({})).unwrap();
        assert!(!old.capabilities().is_empty());

        table.sync(vec![discovered("2.0.0")], &scratch.build(&supervisor));
        let fresh = table.runtimes["table-plugin"].clone();
        assert!(fresh.capabilities().is_empty(), "新运行时必须重新握手");
        end_processes(table.take_pending_shutdown());
        assert!(
            matches!(old.phase(), Phase::Stopped | Phase::Dead(_)),
            "旧运行时应当被结束：{:?}",
            old.phase()
        );
    }

    #[test]
    fn an_unknown_id_cannot_be_toggled_or_unloaded() {
        let supervisor = Arc::new(CountingSupervisor::new());
        let scratch = Scratch::new("ghost");
        let mut table = Table::new(BTreeSet::new());
        table.sync(vec![discovered("1.0.0")], &scratch.build(&supervisor));
        assert_eq!(
            table.set_enabled("ghost", false).err(),
            Some("no external plugin named 'ghost'".to_string())
        );
        assert_eq!(
            table.set_enabled("ghost", true).err(),
            Some("no external plugin named 'ghost'".to_string())
        );
    }

    #[test]
    fn a_switched_off_id_loses_the_remembered_state_once_the_dir_is_gone() {
        let supervisor = Arc::new(CountingSupervisor::new());
        let scratch = Scratch::new("prune");
        let mut table = Table::new(["gone-plugin".to_string(), "table-plugin".to_string()]
            .into_iter()
            .collect());
        table.sync(vec![discovered("1.0.0")], &scratch.build(&supervisor));
        assert!(!table.disabled.contains("gone-plugin"), "卸载后不留残开关");
        assert!(table.disabled.contains("table-plugin"), "在场插件的禁用要留住");
        assert!(!table.entries()[0].enabled);
    }

    fn write_plugin(base: &std::path::Path, dir: &str, manifest: &str) -> PathBuf {
        let root = base.join(dir);
        std::fs::create_dir_all(root.join("web")).unwrap();
        std::fs::create_dir_all(root.join("backend")).unwrap();
        std::fs::write(root.join("web").join("index.html"), "ok").unwrap();
        std::fs::write(root.join("backend").join("plugin.sh"), "#!/bin/sh\n").unwrap();
        std::fs::write(root.join("plugin.json"), manifest).unwrap();
        root
    }

    #[test]
    fn rejected_manifest_has_no_side_effects_and_is_listed() {
        let scratch = Scratch::new("zero-side-effects");
        let root = write_plugin(
            &scratch.base,
            "plugins/rejected-probe",
            r#"{
                "schema_version": 1,
                "id": "rejected-probe",
                "version": "1.0.0",
                "nav": {"glyph": "R", "label": "Rejected"},
                "workbench": {"web_dir": "web", "entry_html": "index.html"},
                "backend": {"command": "backend/plugin.sh"},
                "future_key": true
            }"#,
        );
        let discovery = manifest::scan_roots(&[root.clone()]);
        assert!(discovery.accepted.is_empty());
        assert_eq!(discovery.rejected.len(), 1);

        let supervisor = Arc::new(CountingSupervisor::new());
        let state_path = scratch.base.join("state").join("plugin-state.json");
        let mut registry = Registry {
            supervisor: None,
            table: Table::new(BTreeSet::new()),
            state_path: state_path.clone(),
            written: BTreeSet::new(),
            state_error: None,
        };
        let changes = registry
            .table
            .sync_scan(discovery, &|_| panic!("rejected manifest created a runtime"));
        settle_state(&mut registry);

        assert!(changes.is_empty(), "{}", changes.summary());
        assert_eq!(registry.table.rejected.len(), 1);
        let item = &registry.table.rejected[0];
        assert_eq!(item.root, root);
        assert_eq!(item.id.as_deref(), Some("rejected-probe"));
        assert_eq!(item.unknown_keys, vec!["$.future_key".to_string()]);
        assert!(!item.suggested_action.is_empty());
        // No registration, route/token surface, runtime, child, or state write.
        assert!(registry.table.runtimes.is_empty());
        assert!(registry.table.web_roots.is_empty());
        assert!(registry.table.order.is_empty());
        assert!(registry.table.nav_specs().is_empty());
        assert!(registry.table.workbench_specs().is_empty());
        assert!(registry.table.entries().is_empty());
        assert!(registry.table.enabled().is_empty());
        assert!(registry.table.runtimes.get("rejected-probe").is_none());
        assert!(registry.table.pending_shutdown.is_empty());
        assert!(registry.table.disabled.is_empty());
        assert_eq!(supervisor.spawned.load(Ordering::SeqCst), 0);
        assert!(supervisor.alive_pids().is_empty());
        assert!(registry.supervisor.is_none());
        assert!(registry.state_error.is_none());
        assert!(
            !state_path.exists(),
            "rejected manifest must not write plugin-state.json"
        );
    }

    #[test]
    fn a_rejected_manifest_does_not_block_the_same_id_valid_plugin() {
        let supervisor = Arc::new(CountingSupervisor::new());
        let scratch = Scratch::new("same-id");
        let bad = write_plugin(
            &scratch.base,
            "plugins/bad",
            r#"{
                "schema_version": 1,
                "id": "contested",
                "version": "1.0.0",
                "workbench": {"web_dir": "web"},
                "backend": {"command": "backend/plugin.sh"},
                "future_key": true
            }"#,
        );
        let good = write_plugin(
            &scratch.base,
            "plugins/good",
            r#"{
                "schema_version": 1,
                "id": "contested",
                "version": "1.0.0",
                "workbench": {"web_dir": "web"},
                "backend": {"command": "backend/plugin.sh"}
            }"#,
        );
        let scan = manifest::scan_roots(&[bad.clone(), good.clone()]);
        let mut table = Table::new(BTreeSet::new());
        let changes = table.sync_scan(scan, &scratch.build(&supervisor));
        assert_eq!(changes.added, vec!["contested".to_string()]);
        assert_eq!(table.entries().len(), 1);
        assert_eq!(table.entries()[0].root, good);
        assert_eq!(table.rejected.len(), 1);
        assert_eq!(table.rejected[0].root, bad);
        assert_eq!(table.rejected[0].unknown_keys, vec!["$.future_key".to_string()]);
        assert_eq!(supervisor.spawned.load(Ordering::SeqCst), 0);
    }

    #[test]
    fn rescan_revalidates_a_manifest_and_clears_the_rejected_list() {
        let supervisor = Arc::new(CountingSupervisor::new());
        let scratch = Scratch::new("rescan-revalidate");
        let root = write_plugin(
            &scratch.base,
            "plugins/revalidated",
            r#"{
                "schema_version": 1,
                "id": "revalidated-plugin",
                "version": "1.0.0",
                "workbench": {"web_dir": "web"},
                "backend": {"command": "backend/plugin.sh"},
                "future_key": true
            }"#,
        );
        let mut table = Table::new(BTreeSet::new());
        let first = table.sync_scan(manifest::scan_roots(&[root.clone()]), &scratch.build(&supervisor));
        assert!(first.is_empty(), "{}", first.summary());
        assert_eq!(table.rejected.len(), 1);
        assert!(table.entries().is_empty());
        assert!(table.runtimes.is_empty());

        std::fs::write(
            root.join("plugin.json"),
            r#"{
                "schema_version": 1,
                "id": "revalidated-plugin",
                "version": "1.0.0",
                "workbench": {"web_dir": "web"},
                "backend": {"command": "backend/plugin.sh"}
            }"#,
        )
        .unwrap();
        let second =
            table.sync_scan(manifest::scan_roots(&[root.clone()]), &scratch.build(&supervisor));
        assert_eq!(second.added, vec!["revalidated-plugin".to_string()]);
        assert_eq!(table.entries().len(), 1);
        assert!(table.rejected.is_empty());
        assert_eq!(supervisor.spawned.load(Ordering::SeqCst), 0);
    }
}
