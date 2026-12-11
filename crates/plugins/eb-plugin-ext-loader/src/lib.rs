//! `eb-plugin-ext-loader` — discovers out-of-process EvoBuddy plugins and
//! hosts their stdio NDJSON channel.
//!
//! This is the *only* crate that implements the external contract. External
//! plugins never link `eb-api`; they are separate binaries that speak
//! `plugin.json` + JSON-RPC over stdio. The host-facing surface here is a set
//! of free functions the `eb` binary calls (web server, shell, shutdown).

mod manifest;
mod runtime;

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, OnceLock};

use eb_api::contrib::{self, NavRow, WorkbenchSpec};
use eb_api::process::ProcessSupervisor;
use eb_api::{CordisError, EbPlugin, Ui};
use serde_json::Value;

pub use manifest::Discovered;
pub use runtime::{Phase, PluginRuntime, RpcFailure, MAX_FRAME};

/// Host-wide registry: one [`PluginRuntime`] per discovered plugin id.
struct Registry {
    supervisor: Option<Arc<dyn ProcessSupervisor>>,
    runtimes: HashMap<String, Arc<PluginRuntime>>,
    /// Canonical `web_dir` + entry file per plugin id, for the web server.
    web_roots: HashMap<String, (PathBuf, String)>,
}

static REGISTRY: OnceLock<Mutex<Registry>> = OnceLock::new();

fn registry() -> &'static Mutex<Registry> {
    REGISTRY.get_or_init(|| {
        Mutex::new(Registry {
            supervisor: None,
            runtimes: HashMap::new(),
            web_roots: HashMap::new(),
        })
    })
}

type EventSink = Arc<dyn Fn(&str, &str, Value) + Send + Sync>;
type HostAction = Arc<dyn Fn(&str) + Send + Sync>;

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

/// The host installs the handler for plugin `host.action` frames. Today the
/// only action is `draft_chat_prompt`, delivered as the prompt text.
pub fn set_host_action_handler(handler: HostAction) {
    *host_action_slot().lock().unwrap() = Some(handler);
}

fn emit_event(plugin_id: &str, topic: &str, payload: Value) {
    if let Some(sink) = event_sink_slot().lock().unwrap().clone() {
        sink(plugin_id, topic, payload);
    }
}

fn draft_chat_prompt(prompt: &str) {
    if let Some(handler) = host_action_slot().lock().unwrap().clone() {
        handler(prompt);
    }
}

/// The rutis-mounted face of the loader. Mounting scans the plugin dirs,
/// registers every valid manifest, and contributes each plugin's nav row and
/// workbench spec — after this, the plugin's UI exists even though its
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
        let discovered = manifest::discover();
        {
            let mut registry = registry().lock().unwrap();
            registry.supervisor = Some(self.supervisor.clone());
            for found in discovered {
                let id = found.manifest.id.clone();
                if registry.runtimes.contains_key(&id) {
                    continue;
                }
                let runtime = PluginRuntime::new(found.clone(), self.supervisor.clone());
                if let Some(wb) = found.manifest.workbench.as_ref() {
                    registry
                        .web_roots
                        .insert(id.clone(), (wb.web_root.clone(), wb.entry_html.clone()));
                }
                registry.runtimes.insert(id, runtime);
            }
        }
        // Contribute UI declarations for every registered plugin.
        let specs: Vec<(Option<NavRow>, Option<WorkbenchSpec>)> = {
            let registry = registry().lock().unwrap();
            registry
                .runtimes
                .values()
                .map(|runtime| {
                    let found = &runtime.discovered;
                    (nav_row(found), manifest::workbench_spec(found))
                })
                .collect()
        };
        for (row, spec) in specs {
            if let Some(row) = row {
                contrib::nav_row(ui, row);
            }
            if let Some(spec) = spec {
                contrib::workbench(ui, spec);
            }
        }
        Ok(())
    }
}

/// The sidebar row for a workbench plugin. Strings are leaked: manifests are
/// discovered once at startup and live for the process lifetime, and
/// [`NavRow`] is `&'static str` by contract.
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

// ---- host-facing API -------------------------------------------------

fn runtime_for(id: &str) -> Result<Arc<PluginRuntime>, RpcFailure> {
    registry()
        .lock()
        .unwrap()
        .runtimes
        .get(id)
        .cloned()
        .ok_or_else(|| RpcFailure {
            code: -32602,
            message: format!("no external plugin named '{id}'"),
        })
}

/// `rpc.invoke` from the web bridge: `(plugin_id, cmd, args)`.
pub fn invoke(id: &str, cmd: &str, args: Value) -> Result<Value, RpcFailure> {
    runtime_for(id)?.invoke(cmd, args)
}

/// Non-blocking warm-up for `activation: "on_open"`: the shell calls this
/// when the plugin's workbench route is selected; the actual handshake runs
/// on the runtime's own thread.
pub fn warm(id: &str) {
    if let Ok(runtime) = runtime_for(id) {
        if runtime.discovered.manifest.backend.is_some() {
            runtime.warm();
        }
    }
}

/// Canonical asset root + entry file for the plugin web server.
pub fn web_root(id: &str) -> Option<(PathBuf, String)> {
    registry().lock().unwrap().web_roots.get(id).cloned()
}

/// Lifecycle state for UI badges, if a surface wants one.
pub fn status(id: &str) -> Option<Phase> {
    registry()
        .lock()
        .unwrap()
        .runtimes
        .get(id)
        .map(|runtime| runtime.phase())
}

/// Graceful `system.shutdown` + process-group kill for every plugin.
/// Called from host shutdown paths.
pub fn shutdown_all() {
    let runtimes: Vec<Arc<PluginRuntime>> = registry()
        .lock()
        .unwrap()
        .runtimes
        .values()
        .cloned()
        .collect();
    for runtime in runtimes {
        runtime.shutdown();
    }
}
