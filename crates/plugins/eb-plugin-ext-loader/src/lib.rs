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

mod approval;
mod content;
mod manifest;
mod runtime;
mod spool;
mod state;
pub mod host_invoke;

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::PathBuf;
use std::sync::{Arc, Mutex, OnceLock};

use state::{ApprovalRecord, PersistedState, RejectionRecord};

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
    /// The last state snapshot known to be on disk, so a scan or approval
    /// change that agrees with it writes nothing.
    written: PersistedState,
    /// Why the persisted disabled set could not be read or written. The
    /// in-memory switches stay effective either way.
    state_error: Option<String>,
}

static REGISTRY: OnceLock<Mutex<Registry>> = OnceLock::new();

fn registry() -> &'static Mutex<Registry> {
    REGISTRY.get_or_init(|| {
        let state_path = state::default_state_path();
        let (persisted, problem) = match state::load(&state_path) {
            Ok(persisted) => (persisted, None),
            Err(reason) => (
                PersistedState::default(),
                Some(format!("{}: {reason}", state_path.display())),
            ),
        };
        let on_disk = persisted.clone();
        Mutex::new(Registry {
            supervisor: None,
            written: on_disk,
            table: Table::with_state(persisted),
            state_path,
            state_error: problem,
        })
    })
}

fn state_snapshot(registry: &Registry) -> PersistedState {
    PersistedState {
        disabled: registry.table.disabled.clone(),
        approvals: registry.table.approvals.clone(),
        last_rejections: registry.table.last_rejections.clone(),
    }
}

/// Write the current persisted state out, remembering a failure instead of
/// swallowing it. No-op when the snapshot already matches what is on disk.
fn persist(registry: &mut Registry) -> Result<(), String> {
    let desired = state_snapshot(registry);
    if registry.written == desired {
        return Ok(());
    }
    match state::save(&registry.state_path, &desired) {
        Ok(()) => {
            registry.state_error = None;
            registry.written = desired;
            Ok(())
        }
        Err(reason) => {
            let message = format!("{} 无法写入：{reason}", registry.state_path.display());
            registry.state_error = Some(message.clone());
            Err(reason)
        }
    }
}

static HOST_INVOKE_BACKEND: OnceLock<
    Mutex<Option<(Arc<dyn host_invoke::HostInvokeHost>, Arc<dyn host_invoke::InvokeExecutor>)>>,
> = OnceLock::new();

fn host_invoke_backend_slot(
) -> &'static Mutex<Option<(Arc<dyn host_invoke::HostInvokeHost>, Arc<dyn host_invoke::InvokeExecutor>)>> {
    HOST_INVOKE_BACKEND.get_or_init(|| Mutex::new(None))
}

/// Install a host-side adapter/executor override for `host.invoke`. The
/// default backend below reads the live registry, persisted approvals and
/// content fingerprints; this seam remains for tests or alternative hosts.
pub fn set_host_invoke_backend(
    host: Arc<dyn host_invoke::HostInvokeHost>,
    executor: Arc<dyn host_invoke::InvokeExecutor>,
) {
    *host_invoke_backend_slot().lock().unwrap() = Some((host, executor));
}

thread_local! {
    static DEFERRED_CALL_REJECTIONS: std::cell::RefCell<Option<Vec<(String, Value)>>> =
        std::cell::RefCell::new(None);
}

/// Defers `plugin.call_rejected` sink delivery until after the approval gate
/// lock is released, so an event subscriber that queries approval state cannot
/// deadlock against the gate.
struct DeferredCallRejections;

impl DeferredCallRejections {
    fn begin() -> Self {
        DEFERRED_CALL_REJECTIONS.with(|slot| *slot.borrow_mut() = Some(Vec::new()));
        Self
    }

    fn flush(&self) {
        let events = DEFERRED_CALL_REJECTIONS
            .with(|slot| slot.borrow_mut().take())
            .unwrap_or_default();
        for (plugin_id, payload) in events {
            emit_event(&plugin_id, "plugin.call_rejected", payload);
        }
    }
}

impl Drop for DeferredCallRejections {
    fn drop(&mut self) {
        self.flush();
    }
}

fn evaluate_current(plugin_id: &str) -> Option<approval::Evaluation> {
    let (discovered, record, rejection) = {
        let registry = registry().lock().ok()?;
        let discovered = registry.table.current_discovered(plugin_id)?.clone();
        let record = registry.table.approvals.get(plugin_id).cloned();
        let rejection = registry.table.last_rejections.get(plugin_id).cloned();
        (discovered, record, rejection)
    };
    let hash = content::hash_plugin(&discovered);
    Some(approval::evaluate(
        &discovered.manifest,
        hash,
        record.as_ref(),
        rejection.as_ref(),
    ))
}

fn report_from_evaluation(evaluation: &approval::Evaluation) -> host_invoke::ApprovalReport {
    use host_invoke::{ApprovalReport, ApprovalState, FingerprintCheck};
    match evaluation.verdict {
        approval::Verdict::Approved => ApprovalReport {
            state: ApprovalState::Approved,
            fingerprint: FingerprintCheck::Matching,
        },
        approval::Verdict::Pending => ApprovalReport {
            state: ApprovalState::Pending,
            fingerprint: FingerprintCheck::Matching,
        },
        approval::Verdict::Revoked => ApprovalReport {
            state: ApprovalState::Revoked,
            fingerprint: FingerprintCheck::Matching,
        },
        approval::Verdict::Invalid => ApprovalReport {
            state: ApprovalState::Invalid,
            fingerprint: FingerprintCheck::Changed,
        },
        approval::Verdict::Unavailable => ApprovalReport {
            state: ApprovalState::Unavailable,
            fingerprint: FingerprintCheck::Unavailable,
        },
    }
}

fn reason_from_evaluation(evaluation: &approval::Evaluation) -> Option<host_invoke::RejectionReason> {
    match evaluation.verdict {
        approval::Verdict::Approved => None,
        approval::Verdict::Pending => Some(host_invoke::RejectionReason::NotApproved),
        approval::Verdict::Revoked => Some(host_invoke::RejectionReason::Revoked),
        approval::Verdict::Invalid => Some(host_invoke::RejectionReason::FingerprintChanged),
        approval::Verdict::Unavailable => Some(host_invoke::RejectionReason::IntegrityUnavailable),
    }
}

/// Latest host-side fallback rejection record for a plugin, read from the
/// persisted state. Survives an undeliverable event and is visible to the next
/// status query.
pub fn last_call_rejection(plugin_id: &str) -> Option<host_invoke::RejectionRecord> {
    let registry = registry().lock().ok()?;
    let record = registry.table.last_rejections.get(plugin_id)?;
    let reason = host_invoke::RejectionReason::parse(&record.reason)?;
    Some(host_invoke::RejectionRecord {
        interface: record.interface.clone(),
        service: record.service.clone(),
        method: record.method.clone(),
        capability: (!record.capability.is_empty()).then(|| record.capability.clone()),
        reason,
        code: record.code,
        at: record.at.clone(),
    })
}

struct DefaultInvokeHost;

impl host_invoke::HostInvokeHost for DefaultInvokeHost {
    fn is_disabled(&self, plugin_id: &str) -> bool {
        registry()
            .lock()
            .map(|registry| registry.table.disabled.contains(plugin_id))
            .unwrap_or(true)
    }

    fn declared_capabilities(&self, plugin_id: &str) -> Vec<String> {
        registry()
            .lock()
            .ok()
            .and_then(|registry| {
                registry
                    .table
                    .current_discovered(plugin_id)
                    .map(|discovered| discovered.manifest.capabilities.clone())
            })
            .unwrap_or_default()
    }

    fn approval_report(&self, plugin_id: &str) -> host_invoke::ApprovalReport {
        match evaluate_current(plugin_id) {
            Some(evaluation) => report_from_evaluation(&evaluation),
            None => host_invoke::ApprovalReport::unavailable(),
        }
    }

    fn recheck_before_invoke(&self, plugin_id: &str) -> Option<host_invoke::RejectionReason> {
        #[cfg(test)]
        run_toctou_hook(plugin_id);
        match evaluate_current(plugin_id) {
            Some(evaluation) => reason_from_evaluation(&evaluation),
            None => Some(host_invoke::RejectionReason::IntegrityUnavailable),
        }
    }

    fn record_rejection(
        &self,
        plugin_id: &str,
        record: &host_invoke::RejectionRecord,
    ) -> Result<(), String> {
        let stored = RejectionRecord {
            interface: record.interface.clone(),
            service: record.service.clone(),
            method: record.method.clone(),
            capability: record.capability.clone().unwrap_or_default(),
            reason: record.reason.as_str().to_string(),
            code: record.code,
            at: record.at.clone(),
        };
        let mut registry = registry()
            .lock()
            .map_err(|error| format!("拒绝记录存储锁失效：{error}"))?;
        registry
            .table
            .last_rejections
            .insert(plugin_id.to_string(), stored);
        match persist(&mut registry) {
            Ok(()) => Ok(()),
            Err(reason) => Err(registry.state_error.clone().unwrap_or(reason)),
        }
    }

    fn emit_call_rejected(&self, plugin_id: &str, payload: &Value) {
        let queued = DEFERRED_CALL_REJECTIONS.with(|slot| {
            let mut guard = slot.borrow_mut();
            if let Some(events) = guard.as_mut() {
                events.push((plugin_id.to_string(), payload.clone()));
                true
            } else {
                false
            }
        });
        if !queued {
            emit_event(plugin_id, "plugin.call_rejected", payload.clone());
        }
    }
}

/// Routes a registered `host.invoke` method to the host handler registered for
/// its capability; unwired services fail as `unavailable` after the gate has
/// authorized the call.
struct DefaultInvokeExecutor;

impl host_invoke::InvokeExecutor for DefaultInvokeExecutor {
    fn invoke(
        &self,
        plugin_id: &str,
        service: &str,
        method: &str,
        params: &Value,
    ) -> Result<Value, host_invoke::InvokeFailure> {
        let capability = eb_api::registry::HOST_INVOKE_METHODS
            .iter()
            .find(|entry| entry.service == service && entry.method == method)
            .map(|entry| entry.capability)
            .ok_or_else(|| {
                host_invoke::InvokeFailure::InvalidParams(format!(
                    "unknown host.invoke method '{service}.{method}'"
                ))
            })?;
        let Some(handler) = host_capability_handler(capability) else {
            return Err(host_invoke::InvokeFailure::Service {
                kind: host_invoke::ServiceFailureKind::Unavailable,
                message: format!("host service {service}.{method} is not wired"),
            });
        };
        match handler(plugin_id, params) {
            Ok(result) => Ok(result),
            Err(failure) if failure.code == -32602 => {
                Err(host_invoke::InvokeFailure::InvalidParams(failure.message))
            }
            Err(failure) => Err(host_invoke::InvokeFailure::Service {
                kind: host_invoke::ServiceFailureKind::Unavailable,
                message: failure.message,
            }),
        }
    }
}

pub(crate) fn handle_host_invoke_frame(plugin_id: &str, message: &Value) -> Option<Value> {
    if let Some((host, executor)) = host_invoke_backend_slot().lock().unwrap().clone() {
        let gate = host_invoke::HostInvokeGate::new(host.as_ref(), executor.as_ref());
        return gate.handle_frame(plugin_id, message);
    }
    let deferred = DeferredCallRejections::begin();
    let gate_lock = APPROVAL_GATE.lock().unwrap();
    let host = DefaultInvokeHost;
    let executor = DefaultInvokeExecutor;
    let gate = host_invoke::HostInvokeGate::new(&host, &executor);
    let response = gate.handle_frame(plugin_id, message);
    drop(gate_lock);
    deferred.flush();
    response
}

/// Let a scan's pruning reach disk, but only if the file does not already say the
/// same thing — and never over a file this session could not read, which still
/// holds what the user asked for and is shown to them as it is.
fn settle_state(registry: &mut Registry) {
    if registry.state_error.is_none() && state_snapshot(registry) != registry.written {
        let _ = persist(registry);
    }
}

/// The live plugin set, held apart from the process-global so the rescan and
/// enable/disable logic is testable without touching `HOME`.
struct Table {
    runtimes: HashMap<String, Arc<PluginRuntime>>,
    /// Current manifests per plugin id. Updated on every scan even when the
    /// runtime process is kept (same root + version), so declaration changes
    /// and approval evaluation never read a stale copy.
    manifests: HashMap<String, Discovered>,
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
    approvals: BTreeMap<String, ApprovalRecord>,
    last_rejections: BTreeMap<String, RejectionRecord>,
}

impl Table {
    #[cfg(test)]
    fn new(disabled: BTreeSet<String>) -> Self {
        Self::with_state(PersistedState {
            disabled,
            approvals: BTreeMap::new(),
            last_rejections: BTreeMap::new(),
        })
    }

    fn with_state(state: PersistedState) -> Self {
        Self {
            runtimes: HashMap::new(),
            manifests: HashMap::new(),
            web_roots: HashMap::new(),
            order: Vec::new(),
            disabled: state.disabled,
            pending_shutdown: Vec::new(),
            rejected: Vec::new(),
            approvals: state.approvals,
            last_rejections: state.last_rejections,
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
            // Refresh the host-side manifest/web root even when the runtime is
            // kept; same-version rescan must not exempt content/declaration checks.
            self.manifests.insert(id.clone(), found.clone());
            match found.manifest.workbench.as_ref() {
                Some(wb) => {
                    self.web_roots
                        .insert(id.clone(), (wb.web_root.clone(), wb.entry_html.clone()));
                }
                None => {
                    self.web_roots.remove(&id);
                }
            }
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
        self.manifests.remove(id);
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

    fn current_discovered(&self, id: &str) -> Option<&Discovered> {
        self.manifests
            .get(id)
            .or_else(|| self.runtimes.get(id).map(|runtime| &runtime.discovered))
    }

    fn entries(&self) -> Vec<PluginEntry> {
        self.order
            .iter()
            .filter_map(|id| {
                let runtime = self.runtimes.get(id)?;
                let discovered = self.current_discovered(id)?;
                let manifest = &discovered.manifest;
                Some(PluginEntry {
                    id: manifest.id.clone(),
                    version: manifest.version.clone(),
                    root: discovered.root.clone(),
                    nav_label: manifest.nav_label.clone(),
                    enabled: self.is_enabled(&manifest.id),
                    phase: runtime.phase(),
                    capabilities: runtime.capabilities(),
                    declared_capabilities: manifest.capabilities.clone(),
                    execution: manifest.execution.as_str().to_string(),
                    has_backend: manifest.backend.is_some(),
                    has_web: manifest.workbench.is_some(),
                })
            })
            .collect()
    }

    fn nav_specs(&self) -> Vec<NavSpec> {
        self.enabled()
            .into_iter()
            .filter_map(|runtime| {
                let id = runtime.discovered.manifest.id.as_str();
                let discovered = self.current_discovered(id)?;
                let manifest = &discovered.manifest;
                if manifest.nav_label.is_empty() {
                    return None;
                }
                Some(NavSpec {
                    id: manifest.id.clone(),
                    glyph: manifest.nav_glyph.clone(),
                    label: manifest.nav_label.clone(),
                    badge: manifest.nav_badge.clone(),
                })
            })
            .collect()
    }

    fn workbench_specs(&self) -> Vec<WorkbenchSpec> {
        self.enabled()
            .into_iter()
            .filter_map(|runtime| {
                let discovered = self.current_discovered(&runtime.discovered.manifest.id)?;
                manifest::workbench_spec(discovered)
            })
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
    /// Manifest-declared capability set, sorted. Display/approval input only;
    /// never an authorization by itself.
    pub declared_capabilities: Vec<String>,
    /// Effective execution tier (`declarative` | `backend`).
    pub execution: String,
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

// ---- phase 2: approval fingerprint enforcement on host.invoke ----------

/// The approval gate serializes every approval decision and every controlled
/// call. It is always taken *before* the registry lock. All lifecycle
/// mutations that affect the table (`mount`, `rescan`, `enable`, `disable`,
/// `unload`, approvals) also take it, so a call cannot observe a declaration
/// or approval state that changes underneath it, and revocation cannot slip
/// between verification and the handler side effect.
static APPROVAL_GATE: Mutex<()> = Mutex::new(());

/// A host implementation for one controlled capability. Invoked under the
/// approval gate after verification; it must not call approval-management
/// APIs synchronously or it would deadlock on that gate.
pub type HostCapabilityHandler =
    Arc<dyn Fn(&str, &Value) -> Result<Value, RpcFailure> + Send + Sync>;

static HOST_CAPABILITY_HANDLERS: OnceLock<Mutex<HashMap<String, HostCapabilityHandler>>> =
    OnceLock::new();

fn host_capability_handlers() -> &'static Mutex<HashMap<String, HostCapabilityHandler>> {
    HOST_CAPABILITY_HANDLERS.get_or_init(|| Mutex::new(HashMap::new()))
}

/// Register the host implementation for one controlled capability (the
/// catalog side of `host.invoke`). Unknown declared capabilities are retained
/// in declarations/fingerprints but never reach a handler.
pub fn register_host_capability(
    capability: &str,
    handler: HostCapabilityHandler,
) -> Result<(), String> {
    if !manifest::valid_capability(capability) {
        return Err(format!(
            "invalid capability name '{capability}' (expected dot-separated lowercase identifier, 1-64 chars)"
        ));
    }
    host_capability_handlers()
        .lock()
        .unwrap()
        .insert(capability.to_string(), handler);
    Ok(())
}

/// Registered controlled capability names, sorted, for display labeling.
pub fn host_capabilities() -> Vec<String> {
    let mut names: Vec<String> = host_capability_handlers()
        .lock()
        .unwrap()
        .keys()
        .cloned()
        .collect();
    names.sort();
    names
}

/// One `host.invoke` registry row as Settings → Plugins shows it: the open
/// read methods from `HOST_INVOKE_METHODS` plus the reserved `mutation = true`
/// entries that stay `not_registered` until their authorization surface lands.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct HostInvokeRegistryEntry {
    pub entry: eb_api::registry::HostInvokeEntry,
    /// `false` for reserved mutation entries: visible in the registry view
    /// but refused by the gate at step 3 with reason `not_registered`.
    pub open: bool,
}

impl HostInvokeRegistryEntry {
    pub fn status(&self) -> &'static str {
        if self.open {
            "open"
        } else {
            "not_registered"
        }
    }
}

/// The full `host.invoke` registry for display: open entries first, then the
/// reserved mutation entries. Pure data; never enables execution.
pub fn host_invoke_registry() -> Vec<HostInvokeRegistryEntry> {
    eb_api::registry::HOST_INVOKE_METHODS
        .iter()
        .map(|entry| HostInvokeRegistryEntry {
            entry: *entry,
            open: true,
        })
        .chain(
            eb_api::registry::HOST_INVOKE_MUTATION_METHODS
                .iter()
                .map(|entry| HostInvokeRegistryEntry {
                    entry: *entry,
                    open: false,
                }),
        )
        .collect()
}

/// Metadata-only audit payload for the Settings → Plugins registry display:
/// service/method identity, capability, mutation/idempotent flags, Since and
/// open status. No inner params or user content are recorded.
pub fn host_invoke_registry_audit() -> Value {
    let entries: Vec<Value> = host_invoke_registry()
        .iter()
        .map(|row| {
            json!({
                "service": row.entry.service,
                "method": row.entry.method,
                "capability": row.entry.capability,
                "mutation": row.entry.mutation,
                "idempotent": row.entry.idempotent,
                "since": row.entry.since,
                "open": row.open,
                "status": row.status(),
            })
        })
        .collect();
    json!({
        "event": "plugin.host_invoke_registry_displayed",
        "entries": entries,
    })
}

fn host_capability_handler(capability: &str) -> Option<HostCapabilityHandler> {
    host_capability_handlers()
        .lock()
        .unwrap()
        .get(capability)
        .cloned()
}

/// One rejection as shown by the status query and persisted in
/// `plugin-state.json`'s `last_rejections`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PluginRejection {
    pub interface: String,
    pub service: Option<String>,
    pub method: Option<String>,
    pub capability: String,
    pub reason: String,
    pub code: i64,
    pub at: String,
}

impl PluginRejection {
    fn from_record(record: &RejectionRecord) -> Self {
        Self {
            interface: record.interface.clone(),
            service: record.service.clone(),
            method: record.method.clone(),
            capability: record.capability.clone(),
            reason: record.reason.clone(),
            code: record.code,
            at: record.at.clone(),
        }
    }

    fn to_value(&self) -> Value {
        json!({
            "interface": self.interface,
            "service": self.service,
            "method": self.method,
            "capability": self.capability,
            "reason": self.reason,
            "code": self.code,
            "at": self.at,
        })
    }
}

/// Current declaration/approval snapshot for one plugin. `capabilities`,
/// `execution`, `content_hash` are the current manifest/content values;
/// `approved_*` carry the last stored record for diffing.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ApprovalStatus {
    /// `approved | pending | revoked | invalid | unavailable`
    pub state: String,
    pub capabilities: Vec<String>,
    pub execution: String,
    pub content_hash: Option<String>,
    pub approved_at: Option<String>,
    pub approved_capabilities: Option<Vec<String>>,
    pub approved_execution: Option<String>,
    pub approved_content_hash: Option<String>,
    pub changed: bool,
    pub integrity_error: Option<String>,
    pub last_rejection: Option<PluginRejection>,
}

impl ApprovalStatus {
    /// JSON shape for a status query: `{ id, approval: {...}, last_rejection }`.
    pub fn query_value(&self, id: &str) -> Value {
        json!({
            "id": id,
            "approval": {
                "state": self.state,
                "capabilities": self.capabilities,
                "execution": self.execution,
                "content_hash": self.content_hash,
                "approved_at": self.approved_at,
                "approved_capabilities": self.approved_capabilities,
                "approved_execution": self.approved_execution,
                "approved_content_hash": self.approved_content_hash,
                "changed": self.changed,
                "integrity_error": self.integrity_error,
            },
            "last_rejection": self
                .last_rejection
                .as_ref()
                .map(PluginRejection::to_value),
        })
    }
}

fn status_from_evaluation(evaluation: approval::Evaluation) -> ApprovalStatus {
    ApprovalStatus {
        state: evaluation.state().to_string(),
        capabilities: evaluation.capabilities,
        execution: evaluation.execution,
        content_hash: evaluation.content_hash,
        approved_at: evaluation.approved_at,
        approved_capabilities: evaluation.approved_capabilities,
        approved_execution: evaluation.approved_execution,
        approved_content_hash: evaluation.approved_content_hash,
        changed: evaluation.changed,
        integrity_error: evaluation.integrity_error,
        last_rejection: evaluation
            .last_rejection
            .as_ref()
            .map(PluginRejection::from_record),
    }
}

fn plugin_snapshot(
    registry: &Registry,
    id: &str,
) -> Result<(Discovered, Option<ApprovalRecord>, Option<RejectionRecord>), String> {
    if !registry.table.runtimes.contains_key(id) {
        return Err(format!("no external plugin named '{id}'"));
    }
    let discovered = registry
        .table
        .current_discovered(id)
        .cloned()
        .ok_or_else(|| format!("no external plugin named '{id}'"))?;
    let record = registry.table.approvals.get(id).cloned();
    let rejection = registry.table.last_rejections.get(id).cloned();
    Ok((discovered, record, rejection))
}

/// Fresh status/approval query. Recomputes the content hash every time; never
/// reuses a cross-call cache.
pub fn approval_status(id: &str) -> Result<ApprovalStatus, String> {
    let _gate = APPROVAL_GATE.lock().unwrap();
    let (discovered, record, rejection) = {
        let registry = registry().lock().unwrap();
        plugin_snapshot(&registry, id)?
    };
    let hash = content::hash_plugin(&discovered);
    let evaluation =
        approval::evaluate(&discovered.manifest, hash, record.as_ref(), rejection.as_ref());
    Ok(status_from_evaluation(evaluation))
}

/// Status query as JSON: `{ id, approval, last_rejection }`. Always reflects
/// the host-side rejection record even when no SSE subscriber was connected.
pub fn approval_status_json(id: &str) -> Result<Value, String> {
    Ok(approval_status(id)?.query_value(id))
}

/// Explicitly approve the plugin's current fingerprint. Fails closed when
/// content integrity is unavailable or the state cannot be persisted.
pub fn approve(id: &str) -> Result<ApprovalStatus, String> {
    let _gate = APPROVAL_GATE.lock().unwrap();
    let discovered = {
        let registry = registry().lock().unwrap();
        if !registry.table.runtimes.contains_key(id) {
            return Err(format!("no external plugin named '{id}'"));
        }
        registry
            .table
            .current_discovered(id)
            .cloned()
            .ok_or_else(|| format!("no external plugin named '{id}'"))?
    };
    let hash = content::hash_plugin(&discovered)
        .map_err(|error| format!("内容完整性不可用：{error}"))?;
    let record = ApprovalRecord {
        capabilities: discovered.manifest.capabilities.clone(),
        execution: discovered.manifest.execution.as_str().to_string(),
        content_hash: Some(hash.clone()),
        approved_at: approval::utc_timestamp_now(),
        state: "approved".to_string(),
    };
    let mut registry = registry().lock().unwrap();
    let old_approval = registry.table.approvals.insert(id.to_string(), record.clone());
    let old_rejection = registry.table.last_rejections.remove(id);
    if let Err(reason) = persist(&mut registry) {
        match old_approval {
            Some(previous) => {
                registry.table.approvals.insert(id.to_string(), previous);
            }
            None => {
                registry.table.approvals.remove(id);
            }
        }
        if let Some(previous) = old_rejection {
            registry.table.last_rejections.insert(id.to_string(), previous);
        }
        return Err(format!("批准状态写入失败：{reason}"));
    }
    let evaluation = approval::evaluate(
        &discovered.manifest,
        Ok(hash),
        Some(&record),
        None,
    );
    Ok(status_from_evaluation(evaluation))
}

/// Immediately revoke approval and persist. The in-memory revocation stays
/// effective even if the disk write fails (fail closed); the error is also
/// surfaced through `state_error`.
pub fn revoke_approval(id: &str) -> Result<ApprovalStatus, String> {
    let _gate = APPROVAL_GATE.lock().unwrap();
    let (discovered, existing) = {
        let registry = registry().lock().unwrap();
        if !registry.table.runtimes.contains_key(id) {
            return Err(format!("no external plugin named '{id}'"));
        }
        let discovered = registry
            .table
            .current_discovered(id)
            .cloned()
            .ok_or_else(|| format!("no external plugin named '{id}'"))?;
        let existing = registry.table.approvals.get(id).cloned();
        (discovered, existing)
    };
    let hash = content::hash_plugin(&discovered);
    let record = match existing {
        Some(mut record) => {
            record.state = "revoked".to_string();
            record
        }
        None => ApprovalRecord {
            capabilities: discovered.manifest.capabilities.clone(),
            execution: discovered.manifest.execution.as_str().to_string(),
            content_hash: hash.as_ref().ok().cloned(),
            approved_at: approval::utc_timestamp_now(),
            state: "revoked".to_string(),
        },
    };
    let mut registry = registry().lock().unwrap();
    registry.table.approvals.insert(id.to_string(), record.clone());
    registry.table.last_rejections.remove(id);
    let save_error = persist(&mut registry).err();
    let evaluation = approval::evaluate(
        &discovered.manifest,
        hash,
        Some(&record),
        None,
    );
    let status = status_from_evaluation(evaluation);
    if let Some(reason) = save_error {
        return Err(format!("撤销已在内存生效，但状态写入失败：{reason}"));
    }
    Ok(status)
}

/// Acknowledge and clear the host-side last rejection record for one plugin.
pub fn clear_rejection(id: &str) -> Result<(), String> {
    let _gate = APPROVAL_GATE.lock().unwrap();
    let mut registry = registry().lock().unwrap();
    if !registry.table.runtimes.contains_key(id) {
        return Err(format!("no external plugin named '{id}'"));
    }
    let Some(previous) = registry.table.last_rejections.remove(id) else {
        return Ok(());
    };
    if let Err(reason) = persist(&mut registry) {
        registry.table.last_rejections.insert(id.to_string(), previous);
        return Err(format!("拒绝记录写入失败：{reason}"));
    }
    Ok(())
}

fn rejection_message(plugin_id: &str, capability: &str, reason: &str) -> String {
    match reason {
        "disabled" => format!("插件 '{plugin_id}' 已被禁用"),
        "undeclared" => format!(
            "插件 '{plugin_id}' 未声明能力 '{capability}'，受控调用被拒绝 (undeclared)"
        ),
        "not_approved" => format!(
            "插件 '{plugin_id}' 尚未批准能力 '{capability}'，受控调用被拒绝 (not_approved)"
        ),
        "revoked" => format!(
            "插件 '{plugin_id}' 的能力 '{capability}' 批准已被撤销，受控调用被拒绝 (revoked)"
        ),
        "fingerprint_changed" => format!(
            "插件 '{plugin_id}' 的声明或内容已变化，批准失效，受控调用被拒绝 (fingerprint_changed)"
        ),
        "integrity_unavailable" => format!(
            "插件 '{plugin_id}' 的内容完整性不可用，受控调用被拒绝 (integrity_unavailable)"
        ),
        other => format!(
            "插件 '{plugin_id}' 的受控调用被拒绝 ({other})"
        ),
    }
}

struct HostInvokeOutcome {
    result: Result<Value, RpcFailure>,
    rejection: Option<RejectionRecord>,
}

fn record_rejection(plugin_id: &str, capability: &str, reason: &str) -> RejectionRecord {
    let record = RejectionRecord {
        interface: "host.invoke".to_string(),
        service: None,
        method: None,
        capability: capability.to_string(),
        reason: reason.to_string(),
        code: -32000,
        at: approval::utc_timestamp_now(),
    };
    let mut registry = registry().lock().unwrap();
    registry
        .table
        .last_rejections
        .insert(plugin_id.to_string(), record.clone());
    // Keep the in-memory record even if the disk write fails;
    // state_error carries the persistence failure.
    let _ = persist(&mut registry);
    record
}

fn finish_rejection(plugin_id: &str, record: &RejectionRecord) {
    eprintln!(
        "{}",
        json!({
            "event": "plugin.call_rejected",
            "plugin": plugin_id,
            "interface": record.interface,
            "capability": record.capability,
            "reason": record.reason,
            "code": record.code,
            "at": record.at,
        })
    );
    emit_event(
        plugin_id,
        "plugin.call_rejected",
        json!({
            "interface": record.interface,
            "capability": record.capability,
            "reason": record.reason,
            "code": record.code,
            "at": record.at,
        }),
    );
}

fn reject_outcome(plugin_id: &str, capability: &str, reason: &str) -> HostInvokeOutcome {
    let record = record_rejection(plugin_id, capability, reason);
    HostInvokeOutcome {
        result: Err(RpcFailure {
            code: -32000,
            message: rejection_message(plugin_id, capability, reason),
        }),
        rejection: Some(record),
    }
}

enum InvokeLookup {
    Missing,
    Disabled,
    Ready {
        discovered: Box<Discovered>,
        record: Option<ApprovalRecord>,
    },
}

/// Controlled `host.invoke` enforcement. Checks disabled first, then the
/// manifest declaration, then the current fingerprint/content hash, then
/// rechecks the content immediately before invoking the host handler while
/// holding the approval gate.
pub(crate) fn host_invoke(
    plugin_id: &str,
    capability: &str,
    args: Value,
) -> Result<Value, RpcFailure> {
    if !manifest::valid_capability(capability) {
        return Err(RpcFailure {
            code: -32602,
            message: format!("受控能力名非法：'{capability}'"),
        });
    }
    let gate = APPROVAL_GATE.lock().unwrap();
    let outcome = host_invoke_under_gate(plugin_id, capability, args);
    drop(gate);
    if let Some(record) = outcome.rejection.as_ref() {
        finish_rejection(plugin_id, record);
    }
    outcome.result
}

fn host_invoke_under_gate(
    plugin_id: &str,
    capability: &str,
    args: Value,
) -> HostInvokeOutcome {
    let lookup = {
        let registry = registry().lock().unwrap();
        if !registry.table.runtimes.contains_key(plugin_id) {
            InvokeLookup::Missing
        } else if !registry.table.is_enabled(plugin_id) {
            InvokeLookup::Disabled
        } else {
            match registry.table.current_discovered(plugin_id).cloned() {
                Some(discovered) => InvokeLookup::Ready {
                    discovered: Box::new(discovered),
                    record: registry.table.approvals.get(plugin_id).cloned(),
                },
                None => InvokeLookup::Missing,
            }
        }
    };
    let (discovered, record) = match lookup {
        InvokeLookup::Missing => {
            return HostInvokeOutcome {
                result: Err(RpcFailure {
                    code: -32602,
                    message: format!("no external plugin named '{plugin_id}'"),
                }),
                rejection: None,
            };
        }
        InvokeLookup::Disabled => {
            return reject_outcome(plugin_id, capability, "disabled");
        }
        InvokeLookup::Ready { discovered, record } => (*discovered, record),
    };

    if !discovered
        .manifest
        .capabilities
        .iter()
        .any(|declared| declared == capability)
    {
        return reject_outcome(plugin_id, capability, "undeclared");
    }

    // First verification: recompute content hash and evaluate the record.
    let first_hash = content::hash_plugin(&discovered);
    let evaluation = approval::evaluate(
        &discovered.manifest,
        first_hash.clone(),
        record.as_ref(),
        None,
    );
    if let Some(reason) = evaluation.verdict.rejection_reason() {
        return reject_outcome(plugin_id, capability, reason);
    }
    let expected_hash = match record
        .as_ref()
        .and_then(|record| record.content_hash.as_deref())
    {
        Some(hash) => hash.to_string(),
        None => return reject_outcome(plugin_id, capability, "integrity_unavailable"),
    };
    let first_hash = match first_hash {
        Ok(hash) => hash,
        Err(_) => return reject_outcome(plugin_id, capability, "integrity_unavailable"),
    };
    if first_hash != expected_hash {
        return reject_outcome(plugin_id, capability, "fingerprint_changed");
    }

    #[cfg(test)]
    run_toctou_hook(plugin_id);


    // Second verification immediately before the side effect. The approval
    // gate is still held, so only the files themselves can have changed.
    let second_hash = content::hash_plugin(&discovered);
    match second_hash {
        Err(_) => return reject_outcome(plugin_id, capability, "integrity_unavailable"),
        Ok(hash) => {
            if hash != expected_hash || first_hash != hash {
                return reject_outcome(plugin_id, capability, "fingerprint_changed");
            }
        }
    }
    let Some(handler) = host_capability_handler(capability) else {
        return HostInvokeOutcome {
            result: Err(RpcFailure {
                code: -32601,
                message: format!("宿主未实现受控能力 '{capability}'"),
            }),
            rejection: None,
        };
    };
    HostInvokeOutcome {
        result: handler(plugin_id, &args),
        rejection: None,
    }
}

#[cfg(test)]
pub(crate) static TEST_SERIAL: Mutex<()> = Mutex::new(());

/// Test-only reset of the process-global registry. Never touches the user's
/// real `~/.evobuddy` state path: the caller supplies a scratch path.
#[cfg(test)]
pub(crate) fn test_reset_registry(state_path: PathBuf) {
    let (persisted, problem) = match state::load(&state_path) {
        Ok(persisted) => (persisted, None),
        Err(reason) => (
            PersistedState::default(),
            Some(format!("{}: {reason}", state_path.display())),
        ),
    };
    let mut guard = registry().lock().unwrap();
    *guard = Registry {
        supervisor: None,
        written: persisted.clone(),
        table: Table::with_state(persisted),
        state_path,
        state_error: problem,
    };
}

/// Test-only registration of a live runtime + manifest in the global table.
#[cfg(test)]
pub(crate) fn test_register_runtime(runtime: Arc<PluginRuntime>) {
    let mut guard = registry().lock().unwrap();
    let id = runtime.discovered.manifest.id.clone();
    let found = runtime.discovered.clone();
    match found.manifest.workbench.as_ref() {
        Some(workbench) => {
            guard
                .table
                .web_roots
                .insert(id.clone(), (workbench.web_root.clone(), workbench.entry_html.clone()));
        }
        None => {
            guard.table.web_roots.remove(&id);
        }
    }
    guard.table.manifests.insert(id.clone(), found);
    guard.table.runtimes.insert(id.clone(), runtime);
    if !guard.table.order.iter().any(|known| known == &id) {
        guard.table.order.push(id);
    }
}

#[cfg(test)]
type ToctouHook = Arc<dyn Fn(&str) + Send + Sync>;

#[cfg(test)]
static TOCTOU_HOOK: OnceLock<Mutex<Option<ToctouHook>>> = OnceLock::new();

#[cfg(test)]
pub(crate) fn set_toctou_hook(hook: Option<ToctouHook>) {
    let slot = TOCTOU_HOOK.get_or_init(|| Mutex::new(None));
    *slot.lock().unwrap() = hook;
}

#[cfg(test)]
fn run_toctou_hook(plugin_id: &str) {
    let hook = TOCTOU_HOOK
        .get_or_init(|| Mutex::new(None))
        .lock()
        .unwrap()
        .clone();
    if let Some(hook) = hook {
        hook(plugin_id);
    }
}

/// Discovery/rescan fingerprint pass: the manifest and content hash are
/// recomputed for every plugin that has an approval record, never reused from
/// an earlier pass. A mismatch is already observable as `invalid` through the
/// fresh status query and blocks the next controlled call; logging it here
/// records that discovery observed the change.
fn approval_recheck_snapshots(
    registry: &Registry,
) -> Vec<(String, Discovered, ApprovalRecord)> {
    registry
        .table
        .order
        .iter()
        .filter_map(|id| {
            let discovered = registry.table.current_discovered(id)?.clone();
            let record = registry.table.approvals.get(id)?.clone();
            Some((id.clone(), discovered, record))
        })
        .collect()
}

fn recheck_approvals(snapshots: Vec<(String, Discovered, ApprovalRecord)>) {
    for (id, discovered, record) in snapshots {
        let hash = content::hash_plugin(&discovered);
        let evaluation = approval::evaluate(
            &discovered.manifest,
            hash,
            Some(&record),
            None,
        );
        if evaluation.verdict != approval::Verdict::Approved {
            eprintln!(
                "{}",
                json!({
                    "event": "plugin.approval_recheck",
                    "plugin": id,
                    "state": evaluation.state(),
                    "reason": evaluation.verdict.rejection_reason(),
                })
            );
        }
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
        let gate = APPROVAL_GATE.lock().unwrap();
        let (runtimes, stopping, snapshots) = {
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
                approval_recheck_snapshots(&registry),
            )
        };
        recheck_approvals(snapshots);
        drop(gate);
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
    let gate = APPROVAL_GATE.lock().unwrap();
    let (changes, stopping, snapshots) = {
        let mut registry = registry().lock().unwrap();
        let supervisor = registry
            .supervisor
            .clone()
            .ok_or("loader 尚未挂载，无法派生子进程")?;
        let changes = registry
            .table
            .sync_scan(scan, &move |found| PluginRuntime::new(found, supervisor.clone()));
        settle_state(&mut registry);
        (
            changes,
            registry.table.take_pending_shutdown(),
            approval_recheck_snapshots(&registry),
        )
    };
    recheck_approvals(snapshots);
    drop(gate);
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
        let _gate = APPROVAL_GATE.lock().unwrap();
        let mut registry = registry().lock().unwrap();
        registry.table.set_enabled(id, enabled)?;
        let _ = persist(&mut registry);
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
        let _gate = APPROVAL_GATE.lock().unwrap();
        let mut registry = registry().lock().unwrap();
        if !registry.table.runtimes.contains_key(id) {
            return Err(format!("no external plugin named '{id}'"));
        }
        registry.table.retire(id, None);
        let _ = persist(&mut registry);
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
            written: PersistedState::default(),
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

    // ---- phase 2 approval enforcement: behavior matrix and probes --------

    fn test_plugin_manifest(id: &str, capabilities: &[&str], execution: &str) -> String {
        json!({
            "schema_version": 1,
            "id": id,
            "version": "1.0.0",
            "capabilities": capabilities,
            "execution": execution,
            "workbench": {"web_dir": "web", "entry_html": "index.html"},
            "backend": {"command": "backend/plugin.sh", "args": [], "activation": "on_open"}
        })
        .to_string()
    }

    fn test_plugin_manifest_without_capabilities(id: &str) -> String {
        json!({
            "schema_version": 1,
            "id": id,
            "version": "1.0.0",
            "workbench": {"web_dir": "web", "entry_html": "index.html"},
            "backend": {"command": "backend/plugin.sh", "args": [], "activation": "on_open"}
        })
        .to_string()
    }

    struct GlobalPlugin {
        scratch: Scratch,
        state_path: PathBuf,
        root: PathBuf,
        runtime: Arc<PluginRuntime>,
    }

    fn install_global_plugin(tag: &str, id: &str, manifest_text: &str) -> GlobalPlugin {
        let scratch = Scratch::new(tag);
        let state_path = scratch.base.join("state").join("plugin-state.json");
        test_reset_registry(state_path.clone());
        let root = write_plugin(&scratch.base, "plugins/one", manifest_text);
        let text = std::fs::read_to_string(root.join("plugin.json")).unwrap();
        let discovered = manifest::parse(&root, &text).unwrap();
        let supervisor = Arc::new(CountingSupervisor::new());
        let runtime = PluginRuntime::with_paths(
            discovered,
            supervisor,
            RuntimePaths::under(&scratch.base, id),
        );
        test_register_runtime(runtime.clone());
        GlobalPlugin {
            scratch,
            state_path,
            root,
            runtime,
        }
    }

    fn resync_plugin(plugin: &GlobalPlugin) {
        let gate = APPROVAL_GATE.lock().unwrap();
        let scan = manifest::scan_roots(&[plugin.root.clone()]);
        let supervisor = Arc::new(CountingSupervisor::new());
        let base = plugin.scratch.base.clone();
        let snapshots = {
            let mut registry = registry().lock().unwrap();
            registry.table.sync_scan(scan, &move |found| {
                let id = found.manifest.id.clone();
                PluginRuntime::with_paths(
                    found,
                    supervisor.clone(),
                    RuntimePaths::under(&base, &id),
                )
            });
            let _ = persist(&mut registry);
            approval_recheck_snapshots(&registry)
        };
        recheck_approvals(snapshots);
        drop(gate);
    }

    fn install_counter_handler(capability: &str) -> Arc<AtomicUsize> {
        let calls = Arc::new(AtomicUsize::new(0));
        let counter = calls.clone();
        register_host_capability(
            capability,
            Arc::new(move |plugin, args| {
                counter.fetch_add(1, Ordering::SeqCst);
                Ok(json!({ "ok": true, "plugin": plugin, "args": args }))
            }),
        )
        .unwrap();
        calls
    }

    fn capture_call_rejections() -> Arc<Mutex<Vec<(String, Value)>>> {
        let events = Arc::new(Mutex::new(Vec::new()));
        let sink = events.clone();
        set_event_sink(Arc::new(move |plugin, topic, payload| {
            if topic == "plugin.call_rejected" {
                sink.lock()
                    .unwrap()
                    .push((plugin.to_string(), payload.clone()));
            }
        }));
        events
    }

    fn read_state_json(path: &std::path::Path) -> Value {
        serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap()
    }

    #[test]
    fn behavior_matrix_undeclared_capability_never_falls_back_to_legacy_full_set() {
        let _serial = TEST_SERIAL.lock().unwrap();
        let calls = install_counter_handler("probe.undeclared");
        let manifest = test_plugin_manifest_without_capabilities("undeclared-plugin");
        let plugin = install_global_plugin("undeclared", "undeclared-plugin", &manifest);
        let error = host_invoke("undeclared-plugin", "probe.undeclared", json!({ "a": 1 })).unwrap_err();
        assert_eq!(error.code, -32000);
        assert!(error.message.contains("undeclared"), "{}", error.message);
        assert_eq!(calls.load(Ordering::SeqCst), 0);
        let status = approval_status("undeclared-plugin").unwrap();
        assert_eq!(status.state, "pending");
        assert!(status.capabilities.is_empty());
        let rejection = status.last_rejection.expect("rejection recorded");
        assert_eq!(rejection.interface, "host.invoke");
        assert_eq!(rejection.capability, "probe.undeclared");
        assert_eq!(rejection.reason, "undeclared");
        assert_eq!(rejection.code, -32000);
        assert!(!rejection.at.is_empty());
        let persisted = read_state_json(&plugin.state_path);
        assert_eq!(persisted["schema_version"], json!(1));
        assert_eq!(
            persisted["last_rejections"]["undeclared-plugin"]["reason"],
            json!("undeclared")
        );
    }

    #[test]
    fn behavior_matrix_unapproved_is_rejected_until_user_approves() {
        let _serial = TEST_SERIAL.lock().unwrap();
        let calls = install_counter_handler("probe.approve");
        let manifest = test_plugin_manifest("approve-plugin", &["probe.approve"], "backend");
        let plugin = install_global_plugin("approve", "approve-plugin", &manifest);
        let error = host_invoke("approve-plugin", "probe.approve", json!({})).unwrap_err();
        assert_eq!(error.code, -32000);
        assert!(error.message.contains("not_approved"), "{}", error.message);
        assert_eq!(calls.load(Ordering::SeqCst), 0);
        assert_eq!(approval_status("approve-plugin").unwrap().state, "pending");

        let approved = approve("approve-plugin").unwrap();
        assert_eq!(approved.state, "approved");
        assert!(approved.changed == false);
        let hash = approved.content_hash.clone().expect("hash computed");
        assert!(hash.starts_with("sha256:"));
        assert_eq!(approved.approved_content_hash.as_deref(), Some(hash.as_str()));
        assert!(approved.approved_at.is_some());
        assert!(approved.last_rejection.is_none());

        let persisted = read_state_json(&plugin.state_path);
        assert_eq!(persisted["schema_version"], json!(1));
        assert_eq!(persisted["approvals"]["approve-plugin"]["state"], json!("approved"));
        assert_eq!(
            persisted["approvals"]["approve-plugin"]["content_hash"],
            json!(hash)
        );
        assert_eq!(
            persisted["approvals"]["approve-plugin"]["capabilities"],
            json!(["probe.approve"])
        );
        assert_eq!(
            persisted["approvals"]["approve-plugin"]["execution"],
            json!("backend")
        );

        let result = host_invoke("approve-plugin", "probe.approve", json!({ "v": 2 })).unwrap();
        assert_eq!(result["ok"], json!(true));
        assert_eq!(result["args"], json!({ "v": 2 }));
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        let status = approval_status("approve-plugin").unwrap();
        assert_eq!(status.state, "approved");
        assert!(status.last_rejection.is_none());
    }

    #[test]
    fn behavior_matrix_declaration_change_invalidates_and_requires_reapproval() {
        let _serial = TEST_SERIAL.lock().unwrap();
        let old_calls = install_counter_handler("probe.keep");
        let new_calls = install_counter_handler("probe.new");
        let manifest = test_plugin_manifest("decl-plugin", &["probe.keep", "probe.old"], "backend");
        let plugin = install_global_plugin("declaration", "decl-plugin", &manifest);
        approve("decl-plugin").unwrap();
        let runtime_before = plugin.runtime.clone();

        let changed = test_plugin_manifest("decl-plugin", &["probe.keep", "probe.new"], "backend");
        std::fs::write(plugin.root.join("plugin.json"), changed).unwrap();
        resync_plugin(&plugin);
        {
            let registry = registry().lock().unwrap();
            assert!(
                Arc::ptr_eq(&runtime_before, &registry.table.runtimes["decl-plugin"]),
                "same id/version must keep the process"
            );
        }
        let status = approval_status("decl-plugin").unwrap();
        assert_eq!(status.state, "invalid");
        assert_eq!(status.capabilities, vec!["probe.keep", "probe.new"]);
        assert_eq!(status.approved_capabilities.as_deref(), Some(&["probe.keep".to_string(), "probe.old".to_string()][..]));
        assert!(status.changed);
        assert_eq!(status.execution, "backend");

        let error = host_invoke("decl-plugin", "probe.keep", json!({})).unwrap_err();
        assert_eq!(error.code, -32000);
        assert!(error.message.contains("fingerprint_changed"), "{}", error.message);
        assert_eq!(old_calls.load(Ordering::SeqCst), 0);
        let error = host_invoke("decl-plugin", "probe.old", json!({})).unwrap_err();
        assert!(error.message.contains("undeclared"), "{}", error.message);

        approve("decl-plugin").unwrap();
        let result = host_invoke("decl-plugin", "probe.new", json!({})).unwrap();
        assert_eq!(result["ok"], json!(true));
        assert_eq!(new_calls.load(Ordering::SeqCst), 1);
        assert_eq!(old_calls.load(Ordering::SeqCst), 0);
        let error = host_invoke("decl-plugin", "probe.old", json!({})).unwrap_err();
        assert!(error.message.contains("undeclared"), "{}", error.message);
    }

    #[test]
    fn behavior_matrix_execution_tier_change_invalidates_approval() {
        let _serial = TEST_SERIAL.lock().unwrap();
        let calls = install_counter_handler("probe.tier");
        // Approve a declarative plugin first, then add a backend + flip the
        // effective tier while keeping the same id and version.
        let scratch = Scratch::new("tier");
        let state_path = scratch.base.join("state").join("plugin-state.json");
        test_reset_registry(state_path);
        let root = scratch.base.join("plugins").join("tier");
        std::fs::create_dir_all(root.join("web")).unwrap();
        std::fs::write(root.join("web/index.html"), "ok").unwrap();
        let declarative = json!({
            "schema_version": 1,
            "id": "tier-plugin",
            "version": "1.0.0",
            "capabilities": ["probe.tier"],
            "execution": "declarative",
            "workbench": {"web_dir": "web", "entry_html": "index.html"}
        })
        .to_string();
        std::fs::write(root.join("plugin.json"), &declarative).unwrap();
        let discovered = manifest::parse(&root, &declarative).unwrap();
        let runtime = PluginRuntime::with_paths(
            discovered,
            Arc::new(CountingSupervisor::new()),
            RuntimePaths::under(&scratch.base, "tier-plugin"),
        );
        test_register_runtime(runtime);
        approve("tier-plugin").unwrap();
        assert_eq!(approval_status("tier-plugin").unwrap().execution, "declarative");

        std::fs::create_dir_all(root.join("backend")).unwrap();
        std::fs::write(root.join("backend/plugin.sh"), "#!/bin/sh\n").unwrap();
        let backend = test_plugin_manifest("tier-plugin", &["probe.tier"], "backend");
        std::fs::write(root.join("plugin.json"), &backend).unwrap();
        let tier_runtime = {
            let registry = registry().lock().unwrap();
            registry.table.runtimes["tier-plugin"].clone()
        };
        let state_path = scratch_state(&root);
        let plugin = GlobalPlugin {
            scratch,
            state_path,
            root,
            runtime: tier_runtime,
        };
        resync_plugin(&plugin);
        let status = approval_status("tier-plugin").unwrap();
        assert_eq!(status.state, "invalid");
        assert_eq!(status.execution, "backend");
        assert_eq!(status.approved_execution.as_deref(), Some("declarative"));
        let error = host_invoke("tier-plugin", "probe.tier", json!({})).unwrap_err();
        assert!(error.message.contains("fingerprint_changed"), "{}", error.message);
        assert_eq!(calls.load(Ordering::SeqCst), 0);
    }

    fn scratch_state(root: &std::path::Path) -> PathBuf {
        // state path lives at <scratch>/state/plugin-state.json; recover it
        // from the plugin root under <scratch>/plugins/tier.
        root.ancestors()
            .nth(2)
            .expect("scratch root")
            .join("state")
            .join("plugin-state.json")
    }

    #[test]
    fn content_tamper_invalidates_approval_and_next_call_is_rejected() {
        let _serial = TEST_SERIAL.lock().unwrap();
        let calls = install_counter_handler("probe.tamper");
        let manifest = test_plugin_manifest("tamper-plugin", &["probe.tamper"], "backend");
        let plugin = install_global_plugin("tamper", "tamper-plugin", &manifest);
        approve("tamper-plugin").unwrap();
        host_invoke("tamper-plugin", "probe.tamper", json!({})).unwrap();
        assert_eq!(calls.load(Ordering::SeqCst), 1);

        std::fs::write(plugin.root.join("web/index.html"), "tampered").unwrap();
        let error = host_invoke("tamper-plugin", "probe.tamper", json!({})).unwrap_err();
        assert_eq!(error.code, -32000);
        assert!(error.message.contains("fingerprint_changed"), "{}", error.message);
        assert_eq!(calls.load(Ordering::SeqCst), 1, "handler must not run on tamper");
        let status = approval_status("tamper-plugin").unwrap();
        assert_eq!(status.state, "invalid");
        assert!(status.changed);
        assert_ne!(status.content_hash, status.approved_content_hash);
        assert_eq!(
            status.last_rejection.unwrap().reason,
            "fingerprint_changed"
        );

        approve("tamper-plugin").unwrap();
        host_invoke("tamper-plugin", "probe.tamper", json!({})).unwrap();
        assert_eq!(calls.load(Ordering::SeqCst), 2);

        // Backend entry bytes are covered too.
        std::fs::write(plugin.root.join("backend/plugin.sh"), "#!/bin/sh\necho tampered\n").unwrap();
        let error = host_invoke("tamper-plugin", "probe.tamper", json!({})).unwrap_err();
        assert!(error.message.contains("fingerprint_changed"), "{}", error.message);
        assert_eq!(calls.load(Ordering::SeqCst), 2);

        approve("tamper-plugin").unwrap();
        // Raw plugin.json byte change (whitespace only) must also invalidate.
        let original = std::fs::read_to_string(plugin.root.join("plugin.json")).unwrap();
        std::fs::write(plugin.root.join("plugin.json"), format!("{original}\n")).unwrap();
        let error = host_invoke("tamper-plugin", "probe.tamper", json!({})).unwrap_err();
        assert!(error.message.contains("fingerprint_changed"), "{}", error.message);
        assert_eq!(calls.load(Ordering::SeqCst), 2);
    }

    #[test]
    fn behavior_matrix_revocation_rejects_the_next_call_immediately() {
        let _serial = TEST_SERIAL.lock().unwrap();
        let calls = install_counter_handler("probe.revoke");
        let manifest = test_plugin_manifest("revoke-plugin", &["probe.revoke"], "backend");
        let plugin = install_global_plugin("revoke", "revoke-plugin", &manifest);
        approve("revoke-plugin").unwrap();
        host_invoke("revoke-plugin", "probe.revoke", json!({})).unwrap();
        assert_eq!(calls.load(Ordering::SeqCst), 1);

        let revoked = revoke_approval("revoke-plugin").unwrap();
        assert_eq!(revoked.state, "revoked");
        let persisted = read_state_json(&plugin.state_path);
        assert_eq!(persisted["approvals"]["revoke-plugin"]["state"], json!("revoked"));
        assert!(persisted["last_rejections"]
            .get("revoke-plugin")
            .is_none());

        let error = host_invoke("revoke-plugin", "probe.revoke", json!({})).unwrap_err();
        assert_eq!(error.code, -32000);
        assert!(error.message.contains("revoked"), "{}", error.message);
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        let status = approval_status("revoke-plugin").unwrap();
        assert_eq!(status.state, "revoked");
        assert_eq!(status.last_rejection.unwrap().reason, "revoked");

        approve("revoke-plugin").unwrap();
        host_invoke("revoke-plugin", "probe.revoke", json!({})).unwrap();
        assert_eq!(calls.load(Ordering::SeqCst), 2);
    }

    #[test]
    fn behavior_matrix_disabled_keeps_exact_error_and_precedes_approval_checks() {
        let _serial = TEST_SERIAL.lock().unwrap();
        let calls = install_counter_handler("probe.disable");
        let manifest = test_plugin_manifest("disable-plugin", &["probe.disable"], "backend");
        let _plugin = install_global_plugin("disable", "disable-plugin", &manifest);
        approve("disable-plugin").unwrap();
        host_invoke("disable-plugin", "probe.disable", json!({})).unwrap();
        assert_eq!(calls.load(Ordering::SeqCst), 1);

        disable("disable-plugin").unwrap();
        let error = host_invoke("disable-plugin", "probe.disable", json!({})).unwrap_err();
        assert_eq!(error.code, -32000);
        assert_eq!(error.message, "插件 'disable-plugin' 已被禁用");
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        let status = approval_status("disable-plugin").unwrap();
        assert_eq!(status.state, "approved", "disable must not revoke approval");
        assert_eq!(status.last_rejection.unwrap().reason, "disabled");

        enable("disable-plugin").unwrap();
        host_invoke("disable-plugin", "probe.disable", json!({})).unwrap();
        assert_eq!(calls.load(Ordering::SeqCst), 2);
    }

    #[test]
    fn behavior_matrix_integrity_unavailable_blocks_approval_and_calls() {
        let _serial = TEST_SERIAL.lock().unwrap();
        let calls = install_counter_handler("probe.integrity");
        let manifest = test_plugin_manifest("integrity-plugin", &["probe.integrity"], "backend");
        let plugin = install_global_plugin("integrity", "integrity-plugin", &manifest);
        std::fs::remove_dir_all(plugin.root.join("web")).unwrap();

        let status = approval_status("integrity-plugin").unwrap();
        assert_eq!(status.state, "unavailable");
        assert!(status.content_hash.is_none());
        assert!(status.integrity_error.is_some());
        let error = approve("integrity-plugin").unwrap_err();
        assert!(error.contains("内容完整性不可用"), "{error}");
        let error = host_invoke("integrity-plugin", "probe.integrity", json!({})).unwrap_err();
        assert_eq!(error.code, -32000);
        assert!(error.message.contains("integrity_unavailable"), "{}", error.message);
        assert_eq!(calls.load(Ordering::SeqCst), 0);
        let status = approval_status("integrity-plugin").unwrap();
        assert!(status.approved_capabilities.is_none());
        assert_eq!(status.last_rejection.unwrap().reason, "integrity_unavailable");

        std::fs::create_dir_all(plugin.root.join("web")).unwrap();
        std::fs::write(plugin.root.join("web/index.html"), "restored").unwrap();
        assert_eq!(approval_status("integrity-plugin").unwrap().state, "pending");
        approve("integrity-plugin").unwrap();
        host_invoke("integrity-plugin", "probe.integrity", json!({})).unwrap();
        assert_eq!(calls.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn old_approval_without_content_hash_is_unavailable_and_never_authorizes() {
        let _serial = TEST_SERIAL.lock().unwrap();
        let calls = install_counter_handler("probe.oldhash");
        let scratch = Scratch::new("old-hash");
        let state_path = scratch.base.join("state").join("plugin-state.json");
        std::fs::create_dir_all(state_path.parent().unwrap()).unwrap();
        std::fs::write(
            &state_path,
            json!({
                "schema_version": 1,
                "disabled": [],
                "approvals": {
                    "oldhash-plugin": {
                        "capabilities": ["probe.oldhash"],
                        "execution": "backend",
                        "approved_at": "2025-01-01T00:00:00Z",
                        "state": "approved"
                    }
                }
            })
            .to_string(),
        )
        .unwrap();
        test_reset_registry(state_path);
        let manifest = test_plugin_manifest("oldhash-plugin", &["probe.oldhash"], "backend");
        let root = write_plugin(&scratch.base, "plugins/old", &manifest);
        let discovered = manifest::parse(&root, &manifest).unwrap();
        let runtime = PluginRuntime::with_paths(
            discovered,
            Arc::new(CountingSupervisor::new()),
            RuntimePaths::under(&scratch.base, "oldhash-plugin"),
        );
        test_register_runtime(runtime);
        let status = approval_status("oldhash-plugin").unwrap();
        assert_eq!(status.state, "unavailable");
        assert!(status.integrity_error.as_deref().unwrap_or("").contains("content_hash"));
        let error = host_invoke("oldhash-plugin", "probe.oldhash", json!({})).unwrap_err();
        assert!(error.message.contains("integrity_unavailable"), "{}", error.message);
        assert_eq!(calls.load(Ordering::SeqCst), 0);
        revoke_approval("oldhash-plugin").unwrap();
        let error = host_invoke("oldhash-plugin", "probe.oldhash", json!({})).unwrap_err();
        assert!(error.message.contains("revoked"), "{}", error.message);
        assert_eq!(calls.load(Ordering::SeqCst), 0);
        approve("oldhash-plugin").unwrap();
        host_invoke("oldhash-plugin", "probe.oldhash", json!({})).unwrap();
        assert_eq!(calls.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn declared_but_unknown_capability_grants_no_host_interface() {
        let _serial = TEST_SERIAL.lock().unwrap();
        let manifest = test_plugin_manifest("unknown-cap-plugin", &["vendor.unknown"], "backend");
        let _plugin = install_global_plugin("unknown-cap", "unknown-cap-plugin", &manifest);
        approve("unknown-cap-plugin").unwrap();
        let error = host_invoke("unknown-cap-plugin", "vendor.unknown", json!({})).unwrap_err();
        assert_eq!(error.code, -32601);
        assert!(error.message.contains("未实现"), "{}", error.message);
        let status = approval_status("unknown-cap-plugin").unwrap();
        assert_eq!(status.state, "approved");
        assert!(status.last_rejection.is_none());
    }

    #[test]
    fn rejection_event_and_status_query_shape_are_recorded_without_subscriber_dependency() {
        let _serial = TEST_SERIAL.lock().unwrap();
        let events = capture_call_rejections();
        let manifest = test_plugin_manifest("event-plugin", &["probe.event"], "backend");
        let plugin = install_global_plugin("event", "event-plugin", &manifest);
        let error = host_invoke("event-plugin", "probe.event", json!({})).unwrap_err();
        assert!(error.message.contains("not_approved"), "{}", error.message);

        let captured = events.lock().unwrap().clone();
        let (plugin_id, payload) = captured
            .iter()
            .find(|(plugin, payload)| {
                plugin == "event-plugin" && payload["capability"] == json!("probe.event")
            })
            .expect("plugin.call_rejected event emitted");
        assert_eq!(plugin_id, "event-plugin");
        assert_eq!(payload["interface"], json!("host.invoke"));
        assert_eq!(payload["reason"], json!("not_approved"));
        assert_eq!(payload["code"], json!(-32000));
        assert!(!payload["at"].as_str().unwrap_or("").is_empty());

        let query = approval_status_json("event-plugin").unwrap();
        assert_eq!(query["id"], json!("event-plugin"));
        assert_eq!(query["approval"]["state"], json!("pending"));
        assert_eq!(query["approval"]["capabilities"], json!(["probe.event"]));
        assert_eq!(query["approval"]["execution"], json!("backend"));
        assert_eq!(query["approval"]["content_hash"].is_string(), true);
        assert_eq!(query["last_rejection"]["interface"], json!("host.invoke"));
        assert_eq!(query["last_rejection"]["capability"], json!("probe.event"));
        assert_eq!(query["last_rejection"]["reason"], json!("not_approved"));
        assert_eq!(query["last_rejection"]["code"], json!(-32000));
        let persisted = read_state_json(&plugin.state_path);
        assert_eq!(
            persisted["last_rejections"]["event-plugin"]["reason"],
            json!("not_approved")
        );

        clear_rejection("event-plugin").unwrap();
        let query = approval_status_json("event-plugin").unwrap();
        assert_eq!(query["last_rejection"], Value::Null);
        let persisted = read_state_json(&plugin.state_path);
        assert!(persisted["last_rejections"].get("event-plugin").is_none());
    }

    #[test]
    fn approval_rejections_and_disabled_state_survive_restart() {
        let _serial = TEST_SERIAL.lock().unwrap();
        let calls = install_counter_handler("probe.restart");
        let manifest = test_plugin_manifest("restart-plugin", &["probe.restart"], "backend");
        let plugin = install_global_plugin("restart", "restart-plugin", &manifest);
        approve("restart-plugin").unwrap();
        disable("restart-plugin").unwrap();
        let persisted = read_state_json(&plugin.state_path);
        assert_eq!(persisted["disabled"], json!(["restart-plugin"]));
        assert_eq!(persisted["approvals"]["restart-plugin"]["state"], json!("approved"));

        // Simulated restart: reload the same state file into a fresh registry
        // and re-register the plugin runtime.
        test_reset_registry(plugin.state_path.clone());
        test_register_runtime(plugin.runtime.clone());
        assert_eq!(approval_status("restart-plugin").unwrap().state, "approved");
        let error = host_invoke("restart-plugin", "probe.restart", json!({})).unwrap_err();
        assert_eq!(error.message, "插件 'restart-plugin' 已被禁用");
        assert_eq!(calls.load(Ordering::SeqCst), 0);

        enable("restart-plugin").unwrap();
        host_invoke("restart-plugin", "probe.restart", json!({})).unwrap();
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        revoke_approval("restart-plugin").unwrap();
        let error = host_invoke("restart-plugin", "probe.restart", json!({})).unwrap_err();
        assert!(error.message.contains("revoked"), "{}", error.message);

        test_reset_registry(plugin.state_path.clone());
        test_register_runtime(plugin.runtime.clone());
        let status = approval_status("restart-plugin").unwrap();
        assert_eq!(status.state, "revoked");
        assert_eq!(status.last_rejection.unwrap().reason, "revoked");
        let error = host_invoke("restart-plugin", "probe.restart", json!({})).unwrap_err();
        assert!(error.message.contains("revoked"), "{}", error.message);
        assert_eq!(calls.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn approval_persist_failure_rolls_back_and_fails_closed() {
        let _serial = TEST_SERIAL.lock().unwrap();
        let calls = install_counter_handler("probe.persist");
        let scratch = Scratch::new("persist-fail");
        // A directory occupying the target path makes the atomic rename fail.
        let state_path = scratch.base.join("state").join("plugin-state.json");
        std::fs::create_dir_all(&state_path).unwrap();
        test_reset_registry(state_path.clone());
        let manifest = test_plugin_manifest("persist-plugin", &["probe.persist"], "backend");
        let root = write_plugin(&scratch.base, "plugins/persist", &manifest);
        let discovered = manifest::parse(&root, &manifest).unwrap();
        let runtime = PluginRuntime::with_paths(
            discovered,
            Arc::new(CountingSupervisor::new()),
            RuntimePaths::under(&scratch.base, "persist-plugin"),
        );
        test_register_runtime(runtime);
        let error = approve("persist-plugin").unwrap_err();
        assert!(error.contains("批准状态写入失败"), "{error}");
        let status = approval_status("persist-plugin").unwrap();
        assert_eq!(status.state, "pending");
        assert!(status.approved_capabilities.is_none());
        let error = host_invoke("persist-plugin", "probe.persist", json!({})).unwrap_err();
        assert!(error.message.contains("not_approved"), "{}", error.message);
        assert_eq!(calls.load(Ordering::SeqCst), 0);
    }

    #[test]
    fn rescan_same_id_version_rechecks_content_but_keeps_process() {
        let _serial = TEST_SERIAL.lock().unwrap();
        let calls = install_counter_handler("probe.rescan");
        let manifest = test_plugin_manifest("rescan-plugin", &["probe.rescan"], "backend");
        let plugin = install_global_plugin("rescan", "rescan-plugin", &manifest);
        approve("rescan-plugin").unwrap();
        let runtime_before = plugin.runtime.clone();
        let state_before = std::fs::read(&plugin.state_path).unwrap();

        resync_plugin(&plugin);
        {
            let registry = registry().lock().unwrap();
            assert!(Arc::ptr_eq(&runtime_before, &registry.table.runtimes["rescan-plugin"]));
        }
        assert_eq!(approval_status("rescan-plugin").unwrap().state, "approved");
        assert_eq!(
            std::fs::read(&plugin.state_path).unwrap(),
            state_before,
            "unchanged rescan must not rewrite state"
        );

        std::fs::write(plugin.root.join("web/index.html"), "changed").unwrap();
        resync_plugin(&plugin);
        {
            let registry = registry().lock().unwrap();
            assert!(Arc::ptr_eq(&runtime_before, &registry.table.runtimes["rescan-plugin"]));
        }
        let status = approval_status("rescan-plugin").unwrap();
        assert_eq!(status.state, "invalid");
        assert!(status.changed);
        let error = host_invoke("rescan-plugin", "probe.rescan", json!({})).unwrap_err();
        assert!(error.message.contains("fingerprint_changed"), "{}", error.message);
        assert_eq!(calls.load(Ordering::SeqCst), 0);
        approve("rescan-plugin").unwrap();
        host_invoke("rescan-plugin", "probe.rescan", json!({})).unwrap();
        assert_eq!(calls.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn toctou_tamper_between_hash_verification_and_call_is_rejected() {
        let _serial = TEST_SERIAL.lock().unwrap();
        let calls = install_counter_handler("probe.toctou");
        let manifest = test_plugin_manifest("toctou-plugin", &["probe.toctou"], "backend");
        let plugin = install_global_plugin("toctou", "toctou-plugin", &manifest);
        approve("toctou-plugin").unwrap();

        let web_file = plugin.root.join("web/index.html");
        let hook_target = web_file.clone();
        set_toctou_hook(Some(Arc::new(move |plugin_id| {
            if plugin_id == "toctou-plugin" {
                std::fs::write(&hook_target, "tampered between first check and dispatch").unwrap();
            }
        })));
        let error = host_invoke("toctou-plugin", "probe.toctou", json!({})).unwrap_err();
        set_toctou_hook(None);
        assert_eq!(error.code, -32000);
        assert!(error.message.contains("fingerprint_changed"), "{}", error.message);
        assert_eq!(calls.load(Ordering::SeqCst), 0, "handler must not run");
        let status = approval_status("toctou-plugin").unwrap();
        assert_eq!(status.state, "invalid");
        assert_eq!(status.last_rejection.unwrap().reason, "fingerprint_changed");
    }

    #[test]
    fn in_flight_handler_holds_approval_gate_against_concurrent_revocation() {
        let _serial = TEST_SERIAL.lock().unwrap();
        let cap = "probe.concurrent";
        let entered = Arc::new((Mutex::new(false), std::sync::Condvar::new()));
        let release = Arc::new((Mutex::new(false), std::sync::Condvar::new()));
        let entered_handler = entered.clone();
        let release_handler = release.clone();
        register_host_capability(
            cap,
            Arc::new(move |_plugin, _args| {
                let (lock, cv) = &*entered_handler;
                *lock.lock().unwrap() = true;
                cv.notify_all();
                let (lock, cv) = &*release_handler;
                let mut guard = lock.lock().unwrap();
                while !*guard {
                    guard = cv.wait(guard).unwrap();
                }
                Ok(json!({ "ok": true }))
            }),
        )
        .unwrap();
        let manifest = test_plugin_manifest("concurrent-plugin", &[cap], "backend");
        let _plugin = install_global_plugin("concurrent", "concurrent-plugin", &manifest);
        approve("concurrent-plugin").unwrap();

        let invoke_thread =
            std::thread::spawn(move || host_invoke("concurrent-plugin", cap, json!({})));
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
        loop {
            if *entered.0.lock().unwrap() {
                break;
            }
            assert!(std::time::Instant::now() < deadline, "handler never entered");
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        assert!(
            APPROVAL_GATE.try_lock().is_err(),
            "gate must stay held across the handler side effect"
        );
        let done = Arc::new(AtomicUsize::new(0));
        let done_flag = done.clone();
        let revoke_thread = std::thread::spawn(move || {
            let status = revoke_approval("concurrent-plugin").unwrap();
            done_flag.store(1, Ordering::SeqCst);
            status
        });
        std::thread::sleep(std::time::Duration::from_millis(80));
        assert_eq!(done.load(Ordering::SeqCst), 0, "revocation must wait for in-flight handler");
        *release.0.lock().unwrap() = true;
        release.1.notify_all();
        let invoked = invoke_thread.join().unwrap().unwrap();
        assert_eq!(invoked["ok"], json!(true));
        let revoked = revoke_thread.join().unwrap();
        assert_eq!(revoked.state, "revoked");
        let error = host_invoke("concurrent-plugin", cap, json!({})).unwrap_err();
        assert!(error.message.contains("revoked"), "{}", error.message);
    }

    fn protocol_list_frame(id: u64) -> Value {
        json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": "host.invoke",
            "params": { "service": "schedule", "method": "list", "params": {} },
        })
    }

    fn last_protocol_event(events: &Arc<Mutex<Vec<(String, Value)>>>) -> (String, Value) {
        events
            .lock()
            .unwrap()
            .iter()
            .rev()
            .find(|(_, payload)| payload["interface"] == json!("host.invoke"))
            .cloned()
            .expect("plugin.call_rejected event")
    }

    #[test]
    fn protocol_gate_wires_real_approval_revocation_and_fingerprint_enforcement() {
        let _serial = TEST_SERIAL.lock().unwrap();
        let calls = install_counter_handler("schedule.read");
        let events = capture_call_rejections();
        let manifest = test_plugin_manifest("gate-plugin", &["schedule.read"], "backend");
        let plugin = install_global_plugin("gate", "gate-plugin", &manifest);

        // Bootstrap/unapproved window: pending approval rejects at step 5.
        let response = handle_host_invoke_frame("gate-plugin", &protocol_list_frame(101)).unwrap();
        let error = &response["error"];
        assert_eq!(error["code"], json!(-32000));
        assert_eq!(
            error["data"],
            json!({
                "service": "schedule",
                "method": "list",
                "capability": "schedule.read",
                "reason": "not_approved",
            })
        );
        assert!(
            error["message"]
                .as_str()
                .unwrap_or("")
                .contains("not_approved"),
            "{error}"
        );
        assert_eq!(calls.load(Ordering::SeqCst), 0);
        let record = last_call_rejection("gate-plugin").expect("fallback record");
        assert_eq!(record.reason, host_invoke::RejectionReason::NotApproved);
        assert_eq!(record.service.as_deref(), Some("schedule"));
        assert_eq!(record.method.as_deref(), Some("list"));
        assert_eq!(record.capability.as_deref(), Some("schedule.read"));
        let (event_plugin, event_payload) = last_protocol_event(&events);
        assert_eq!(event_plugin, "gate-plugin");
        assert_eq!(event_payload, record.payload());
        let persisted = read_state_json(&plugin.state_path);
        assert_eq!(
            persisted["last_rejections"]["gate-plugin"]["service"],
            json!("schedule")
        );
        assert_eq!(
            persisted["last_rejections"]["gate-plugin"]["method"],
            json!("list")
        );
        assert_eq!(
            persisted["last_rejections"]["gate-plugin"]["reason"],
            json!("not_approved")
        );
        let query = approval_status_json("gate-plugin").unwrap();
        assert_eq!(query["approval"]["state"], json!("pending"));
        assert_eq!(query["last_rejection"]["service"], json!("schedule"));
        assert_eq!(query["last_rejection"]["method"], json!("list"));
        assert_eq!(query["last_rejection"]["reason"], json!("not_approved"));

        // Approval stored by #110 unlocks the same gate call and reaches the handler.
        approve("gate-plugin").unwrap();
        let response = handle_host_invoke_frame("gate-plugin", &protocol_list_frame(102)).unwrap();
        assert!(response.get("error").is_none(), "{response}");
        assert_eq!(
            response["result"],
            json!({ "ok": true, "plugin": "gate-plugin", "args": {} })
        );
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        assert!(last_call_rejection("gate-plugin").is_none());

        // A fresh registry loaded from disk keeps the approved call working.
        test_reset_registry(plugin.state_path.clone());
        test_register_runtime(plugin.runtime.clone());
        let response = handle_host_invoke_frame("gate-plugin", &protocol_list_frame(103)).unwrap();
        assert!(response.get("error").is_none(), "{response}");
        assert_eq!(calls.load(Ordering::SeqCst), 2);

        // Revocation is effective immediately and leaves an auditable rejection.
        revoke_approval("gate-plugin").unwrap();
        let response = handle_host_invoke_frame("gate-plugin", &protocol_list_frame(104)).unwrap();
        let error = &response["error"];
        assert_eq!(error["code"], json!(-32000));
        assert_eq!(error["data"]["reason"], json!("revoked"));
        assert_eq!(calls.load(Ordering::SeqCst), 2);
        let record = last_call_rejection("gate-plugin").expect("revoked record");
        assert_eq!(record.reason, host_invoke::RejectionReason::Revoked);
        let (_, event_payload) = last_protocol_event(&events);
        assert_eq!(event_payload, record.payload());
        let persisted = read_state_json(&plugin.state_path);
        assert_eq!(
            persisted["approvals"]["gate-plugin"]["state"],
            json!("revoked")
        );
        assert_eq!(
            persisted["last_rejections"]["gate-plugin"]["reason"],
            json!("revoked")
        );

        // Content changes invalidate the approved fingerprint.
        approve("gate-plugin").unwrap();
        std::fs::write(plugin.root.join("web/index.html"), "tampered").unwrap();
        let response = handle_host_invoke_frame("gate-plugin", &protocol_list_frame(105)).unwrap();
        let error = &response["error"];
        assert_eq!(error["code"], json!(-32000));
        assert_eq!(error["data"]["reason"], json!("fingerprint_changed"));
        assert!(error["message"]
            .as_str()
            .unwrap_or("")
            .contains("fingerprint_changed"));
        assert_eq!(calls.load(Ordering::SeqCst), 2);
        assert_eq!(approval_status("gate-plugin").unwrap().state, "invalid");
        assert_eq!(
            last_call_rejection("gate-plugin").unwrap().reason,
            host_invoke::RejectionReason::FingerprintChanged
        );

        // Declaration changes invalidate the approval as well.
        std::fs::write(plugin.root.join("web/index.html"), "restored").unwrap();
        approve("gate-plugin").unwrap();
        let changed = test_plugin_manifest("gate-plugin", &["schedule.read", "secrets.own"], "backend");
        std::fs::write(plugin.root.join("plugin.json"), changed).unwrap();
        resync_plugin(&plugin);
        let response = handle_host_invoke_frame("gate-plugin", &protocol_list_frame(106)).unwrap();
        let error = &response["error"];
        assert_eq!(error["code"], json!(-32000));
        assert_eq!(error["data"]["reason"], json!("fingerprint_changed"));
        assert_eq!(calls.load(Ordering::SeqCst), 2);
        assert_eq!(approval_status("gate-plugin").unwrap().state, "invalid");

        // Unavailable integrity maps to integrity_unavailable instead of executing.
        std::fs::remove_dir_all(plugin.root.join("web")).unwrap();
        let response = handle_host_invoke_frame("gate-plugin", &protocol_list_frame(107)).unwrap();
        let error = &response["error"];
        assert_eq!(error["code"], json!(-32000));
        assert_eq!(error["data"]["reason"], json!("integrity_unavailable"));
        assert_eq!(calls.load(Ordering::SeqCst), 2);
        let status = approval_status("gate-plugin").unwrap();
        assert_eq!(status.state, "unavailable");
        let record = last_call_rejection("gate-plugin").expect("integrity record");
        assert_eq!(
            record.reason,
            host_invoke::RejectionReason::IntegrityUnavailable
        );
        let (_, event_payload) = last_protocol_event(&events);
        assert_eq!(event_payload, record.payload());
    }

    #[test]
    fn protocol_gate_rechecks_content_before_execution_toctou() {
        let _serial = TEST_SERIAL.lock().unwrap();
        let calls = install_counter_handler("schedule.read");
        let events = capture_call_rejections();
        let manifest = test_plugin_manifest("gate-toctou-plugin", &["schedule.read"], "backend");
        let plugin = install_global_plugin("gate-toctou", "gate-toctou-plugin", &manifest);
        approve("gate-toctou-plugin").unwrap();

        let web_file = plugin.root.join("web/index.html");
        set_toctou_hook(Some(Arc::new(move |plugin_id| {
            if plugin_id == "gate-toctou-plugin" {
                std::fs::write(&web_file, "tampered between step 5 and execution").unwrap();
            }
        })));
        let response = handle_host_invoke_frame("gate-toctou-plugin", &protocol_list_frame(201)).unwrap();
        set_toctou_hook(None);
        let error = &response["error"];
        assert_eq!(error["code"], json!(-32000));
        assert_eq!(error["data"]["reason"], json!("fingerprint_changed"));
        assert_eq!(calls.load(Ordering::SeqCst), 0, "executor must not run");
        let record = last_call_rejection("gate-toctou-plugin").expect("toctou record");
        assert_eq!(record.reason, host_invoke::RejectionReason::FingerprintChanged);
        let (_, event_payload) = last_protocol_event(&events);
        assert_eq!(event_payload, record.payload());
        assert_eq!(approval_status("gate-toctou-plugin").unwrap().state, "invalid");
    }

    #[test]
    fn protocol_gate_surfaces_fallback_record_persistence_failure() {
        let _serial = TEST_SERIAL.lock().unwrap();
        let calls = install_counter_handler("schedule.read");
        let events = capture_call_rejections();
        let manifest = test_plugin_manifest("gate-persist-plugin", &["schedule.read"], "backend");
        let plugin = install_global_plugin("gate-persist", "gate-persist-plugin", &manifest);
        std::fs::create_dir_all(&plugin.state_path).unwrap();

        let response =
            handle_host_invoke_frame("gate-persist-plugin", &protocol_list_frame(301)).unwrap();
        let error = &response["error"];
        assert_eq!(error["code"], json!(-32000));
        let message = error["message"].as_str().unwrap_or("");
        assert!(
            message.contains("兜底拒绝记录写入失败"),
            "persistence failure must be explicit: {message}"
        );
        assert_eq!(error["data"]["reason"], json!("not_approved"));
        assert_eq!(calls.load(Ordering::SeqCst), 0);
        let record = last_call_rejection("gate-persist-plugin").expect("in-memory fallback");
        assert_eq!(record.reason, host_invoke::RejectionReason::NotApproved);
        let (_, event_payload) = last_protocol_event(&events);
        assert_eq!(event_payload, record.payload());
        assert!(state_error().unwrap_or_default().contains("无法写入"));
    }

    #[test]
    fn runtime_host_invoke_enforces_approval_and_returns_handler_result() {
        let _serial = TEST_SERIAL.lock().unwrap();
        let calls = install_counter_handler("schedule.read");
        let root = fixture_root();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let script = root.join("backend").join("ndjson_plugin.sh");
            let mut permissions = std::fs::metadata(&script).unwrap().permissions();
            permissions.set_mode(0o755);
            std::fs::set_permissions(&script, permissions).unwrap();
        }
        let text = std::fs::read_to_string(root.join("plugin.json")).unwrap();
        let discovered = manifest::parse(&root, &text).unwrap();
        let scratch = Scratch::new("runtime-host-invoke");
        test_reset_registry(scratch.base.join("state").join("plugin-state.json"));
        let supervisor = Arc::new(CountingSupervisor::new());
        let runtime = PluginRuntime::with_paths(
            discovered,
            supervisor,
            RuntimePaths::under(&scratch.base, "fixture-plugin"),
        );
        test_register_runtime(runtime.clone());

        let unapproved = runtime
            .invoke("host_invoke", json!({ "n": 7 }))
            .expect("fixture command");
        let host_reply = &unapproved["host_reply"];
        assert_eq!(host_reply["error"]["code"], json!(-32000));
        assert!(host_reply["error"]["message"]
            .as_str()
            .unwrap_or("")
            .contains("not_approved"));
        assert_eq!(calls.load(Ordering::SeqCst), 0);

        approve("fixture-plugin").unwrap();
        let approved = runtime
            .invoke("host_invoke", json!({ "n": 7 }))
            .expect("fixture command");
        let host_reply = &approved["host_reply"];
        assert_eq!(host_reply["jsonrpc"], json!("2.0"));
        assert_eq!(host_reply["id"], json!(9001));
        assert_eq!(host_reply["result"]["ok"], json!(true));
        assert_eq!(host_reply["result"]["plugin"], json!("fixture-plugin"));
        assert_eq!(host_reply["result"]["args"], json!({ "n": 7 }));
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        runtime.shutdown();
    }

}
