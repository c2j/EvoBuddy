//! The live answer-source router.
//!
//! Host::mount installs this router once. Settings update its route in place;
//! each new turn resolves the current default without rebuilding GTK or the
//! rutis host. Existing turns keep the source they started on.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, OnceLock, RwLock};

pub use eb_api::{permission_mode, set_permission_mode};
use eb_api::{AgentSink, AnswerHandle, AnswerSource, PermissionPrompter};
use eb_plugin_acp_agent::{AcpAgent, AcpConfig, TailPolicy};

use crate::agents::{self, AgentEntry};
use crate::custom_model::{CustomConfig, CustomModel};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DefaultRoute {
    Acp,
    Dsh,
    Custom,
    Demo,
}

impl DefaultRoute {
    pub fn id(self) -> &'static str {
        match self {
            Self::Acp => "acp",
            Self::Dsh => "dsh",
            Self::Custom => "custom",
            Self::Demo => "demo",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Acp => "ACP agent",
            Self::Dsh => "dsh",
            Self::Custom => "Custom Model",
            Self::Demo => "Demo",
        }
    }

    fn parse(value: &str) -> Self {
        match value {
            "dsh" => Self::Dsh,
            "custom" => Self::Custom,
            "demo" => Self::Demo,
            _ => Self::Acp,
        }
    }
}

#[derive(Clone, Debug)]
pub struct RouterConfig {
    pub default: DefaultRoute,
    /// The selected ACP agent's manifest id. A string rather than an enum: the
    /// set of agents is data (`agents::all()`), and `router.json` already
    /// stored the id.
    pub acp: String,
    pub custom: CustomConfig,
}

impl Default for RouterConfig {
    fn default() -> Self {
        // Same precedence as `agents::selected`: EVOBUDDY_ACP_AGENT, then
        // ~/.evobuddy/acp.json, then the first manifest entry.
        let acp = agents::selected().id().to_string();
        let default = if std::env::var("EB_AGENT").ok().as_deref() == Some("demo")
            || crate::selftest::requested()
        {
            DefaultRoute::Demo
        } else if std::env::var("EB_AGENT").ok().as_deref() == Some("dsh") {
            DefaultRoute::Dsh
        } else {
            DefaultRoute::Acp
        };
        Self {
            default,
            acp,
            custom: CustomConfig::default(),
        }
    }
}

fn config_path() -> PathBuf {
    home().join(".evobuddy/router.json")
}

fn home() -> PathBuf {
    std::env::var_os("HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("."))
}

pub fn load() -> RouterConfig {
    let mut config = RouterConfig::default();
    if std::env::var_os("EB_DEBUG").is_some() {
        eprintln!(
            "router: loading {}",
            config_path().display()
        );
    }
    if let Ok(text) = std::fs::read_to_string(config_path()) {
        if let Ok(value) = serde_json::from_str::<serde_json::Value>(&text) {
            if let Some(default) = value["default"].as_str() {
                config.default = DefaultRoute::parse(default);
            }
            if let Some(acp) = value["acp"]
                .as_str()
                .and_then(agents::find)
                .filter(|entry| entry.selectable())
            {
                config.acp = acp.id().to_string();
            }
            set_permission_mode(value["permission_mode"].as_u64().unwrap_or(0) as usize);
            match serde_json::from_value::<CustomConfig>(value["custom"].clone()) {
                Ok(custom) => config.custom = custom,
                // A failed parse must not masquerade as "no custom model":
                // router.json deliberately omits api_key (it lives in
                // credentials.json), which used to fail the whole struct and
                // silently wipe the saved model on every restart.
                Err(error) if value.get("custom").is_some() => {
                    if std::env::var_os("EB_DEBUG").is_some() {
                        eprintln!("router: custom config failed to parse: {error}");
                    }
                }
                _ => {}
            }
        }
    }
    config.custom.api_key = credential("CUSTOM_MODEL_API_KEY");
    // An explicit agent choice outranks the harness default: EB_SHOT and
    // friends force Demo so screenshots are deterministic, but the ACP
    // verification recipe sets EVOBUDDY_ACP_AGENT precisely to *not* get Demo.
    if let Ok(agent) = std::env::var("EVOBUDDY_ACP_AGENT") {
        config.default = DefaultRoute::Acp;
        if let Some(entry) = agents::find(&agent).filter(|entry| entry.selectable()) {
            config.acp = entry.id().to_string();
        }
    } else if crate::selftest::requested()
        || std::env::var("EB_AGENT").ok().as_deref() == Some("demo")
    {
        config.default = DefaultRoute::Demo;
    } else if std::env::var("EB_AGENT").ok().as_deref() == Some("dsh") {
        config.default = DefaultRoute::Dsh;
    }
    if std::env::var_os("EB_DEBUG").is_some() {
        eprintln!(
            "router: default={} custom={{name: {:?}, base_url: {:?}, model: {:?}, api_key: {}}}",
            config.default.id(),
            config.custom.name,
            config.custom.base_url,
            config.custom.model,
            if config.custom.api_key.is_empty() { "missing" } else { "present" }
        );
    }
    config
}

fn credential(name: &str) -> String {
    if let Some(key) = crate::models::stored_credentials()[name].as_str() {
        return key.into();
    }
    std::env::var(name).unwrap_or_default()
}

/// The stored custom-model key, or the environment fallback. Settings needs it
/// to list models and to test a connection with exactly the key that
/// [`Router::set_custom`] would save when the key field is left blank.
pub fn custom_key() -> String {
    credential("CUSTOM_MODEL_API_KEY")
}

fn save(config: &RouterConfig) -> Result<(), String> {
    let root = home().join(".evobuddy");
    std::fs::create_dir_all(&root).map_err(|error| error.to_string())?;
    let value = serde_json::json!({
        "default": config.default.id(),
        "acp": config.acp,
        "permission_mode": permission_mode(),
        "custom": {
            "name": config.custom.name,
            "base_url": config.custom.base_url,
            "model": config.custom.model,
        }
    });
    std::fs::write(
        config_path(),
        serde_json::to_string_pretty(&value).unwrap_or_default(),
    )
    .map_err(|error| error.to_string())?;
    if !config.custom.api_key.trim().is_empty() {
        crate::models::update_credentials(|credentials| {
            credentials["CUSTOM_MODEL_API_KEY"] =
                serde_json::json!(config.custom.api_key.trim());
        })?;
    }
    Ok(())
}

/// The spawn configuration for one manifest entry. Shared by the router's
/// session cache and the `EB_ACP_PROBE` harness, so a probe tests exactly what
/// a real turn would run.
pub fn acp_config(entry: &AgentEntry) -> AcpConfig {
    let (program, args) = match entry.launch() {
        Some(launch) => launch,
        // Nothing resolved: keep the first candidate so the spawn failure names
        // the path we looked for instead of an empty command.
        None => (
            PathBuf::from(entry.commands().first().map_or(entry.id(), String::as_str)),
            entry.args().to_vec(),
        ),
    };
    let mut env = crate::agents::external_env();
    env.extend(
        entry
            .env()
            .iter()
            .map(|(key, value)| (key.clone(), value.clone())),
    );
    AcpConfig {
        program: program.to_string_lossy().to_string(),
        args,
        cwd: std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")),
        auto_approve: std::env::var("EVOBUDDY_ACP_AUTO_APPROVE")
            .map(|value| matches!(value.as_str(), "1" | "true" | "yes"))
            .unwrap_or(false),
        name: entry.label().into(),
        debug: std::env::var_os("EVOBUDDY_ACP_DEBUG").is_some(),
        env,
        auth_method: std::env::var("EVOBUDDY_ACP_AUTH_METHOD").ok(),
        tail: TailPolicy::from_env(),
        log: AcpConfig::log_from_env(),
    }
}

pub struct AgentRouter {
    config: RwLock<RouterConfig>,
    acp: Mutex<HashMap<String, Arc<AcpAgent>>>,
    dsh: Arc<crate::dsh_agent::DshAgent>,
    demo: Arc<eb_plugin_demo_agent::DemoAgent>,
}

impl AgentRouter {
    pub fn new(config: RouterConfig) -> Self {
        Self {
            config: RwLock::new(config),
            acp: Mutex::new(HashMap::new()),
            dsh: Arc::new(crate::dsh_agent::DshAgent),
            demo: Arc::new(eb_plugin_demo_agent::DemoAgent::new()),
        }
    }

    pub fn config(&self) -> RouterConfig {
        self.config.read().unwrap().clone()
    }

    /// Stop every cached ACP agent process tree and return verified stop
    /// evidence. Fails closed if an ACP turn is in flight or a tree survives.
    pub fn quiesce_all(&self) -> Result<Vec<eb_transfer::ProcessStopEvidence>, String> {
        let agents: Vec<Arc<AcpAgent>> = {
            let cache = self
                .acp
                .lock()
                .map_err(|_| "ACP agent cache lock is poisoned".to_string())?;
            cache.values().cloned().collect()
        };
        let mut evidence: Vec<eb_transfer::ProcessStopEvidence> = Vec::new();
        for agent in agents {
            for report in agent.quiesce()? {
                if !report.verified_stopped
                    || !report.root_stopped
                    || !report.alive_pids.is_empty()
                {
                    return Err(format!(
                        "ACP process {} (group {:?}) not verified stopped: {}",
                        report.root_pid, report.group_id, report.detail
                    ));
                }
                if evidence.iter().any(|existing| existing.root_pid == report.root_pid) {
                    continue;
                }
                evidence.push(eb_transfer::ProcessStopEvidence {
                    root_pid: report.root_pid,
                    group_id: report.group_id,
                    observed_pids: report.observed_pids,
                    root_stopped: report.root_stopped,
                    in_group_pids: report.in_group_pids,
                    escaped_pids: report.escaped_pids,
                    alive_pids: report.alive_pids,
                    verified_stopped: report.verified_stopped,
                    detail: format!(
                        "ACP agent pid {} (group {:?}) stopped and verified",
                        report.root_pid, report.group_id
                    ),
                });
            }
        }
        evidence.sort_by_key(|report| report.root_pid);
        Ok(evidence)
    }

    pub fn set_default(&self, route: DefaultRoute) -> Result<(), String> {
        let mut config = self.config.write().unwrap();
        config.default = route;
        save(&config)?;
        if route != DefaultRoute::Acp {
            // Idle ACP processes are dropped; a running turn keeps its own
            // clone until it finishes.
            self.acp.lock().unwrap().clear();
        }
        Ok(())
    }

    pub fn set_acp(&self, entry: &AgentEntry) -> Result<(), String> {
        if !entry.selectable() {
            return Err(format!(
                "{} is experimental; set EVOBUDDY_ACP_EXPERIMENTAL=1 to select it",
                entry.label()
            ));
        }
        let mut config = self.config.write().unwrap();
        config.acp = entry.id().to_string();
        config.default = DefaultRoute::Acp;
        save(&config)?;
        let id = config.acp.clone();
        self.acp.lock().unwrap().retain(|cached, _| *cached == id);
        Ok(())
    }

    pub fn set_custom(&self, mut custom: CustomConfig) -> Result<(), String> {
        if custom.api_key.trim().is_empty() {
            custom.api_key = credential("CUSTOM_MODEL_API_KEY");
        }
        let mut config = self.config.write().unwrap();
        config.custom = custom;
        config.default = DefaultRoute::Custom;
        save(&config)?;
        self.acp.lock().unwrap().clear();
        Ok(())
    }

    fn acp_source(&self, entry: &AgentEntry) -> Arc<AcpAgent> {
        let mut cache = self.acp.lock().unwrap();
        if let Some(agent) = cache.get(entry.id()) {
            return agent.clone();
        }
        let agent = Arc::new(AcpAgent::new(acp_config(entry)));
        cache.insert(entry.id().to_string(), agent.clone());
        agent
    }

    fn source(&self, config: &RouterConfig) -> Arc<dyn AnswerSource> {
        match config.default {
            DefaultRoute::Acp => self.acp_source(
                agents::find(&config.acp)
                    .filter(|entry| entry.selectable())
                    .unwrap_or_else(agents::default_entry),
            ),
            DefaultRoute::Dsh => self.dsh.clone(),
            DefaultRoute::Custom => Arc::new(CustomModel::new(config.custom.clone())),
            DefaultRoute::Demo => self.demo.clone(),
        }
    }
}

impl AnswerSource for AgentRouter {
    fn start(&self, prompt: &str, sink: AgentSink) -> Box<dyn AnswerHandle> {
        let config = self.config();
        let source = self.source(&config);
        source.start(prompt, sink)
    }

    fn start_in(
        &self,
        prompt: &str,
        sink: AgentSink,
        permissions: Arc<dyn PermissionPrompter>,
        workspace: Option<PathBuf>,
    ) -> Box<dyn AnswerHandle> {
        let config = self.config();
        let source = self.source(&config);
        source.start_in(prompt, sink, permissions, workspace)
    }

    fn start_in_route(
        &self,
        prompt: &str,
        sink: AgentSink,
        permissions: Arc<dyn PermissionPrompter>,
        workspace: Option<PathBuf>,
        route: Option<&str>,
    ) -> Box<dyn AnswerHandle> {
        let config = self.config();
        let source: Arc<dyn AnswerSource> = match route {
            Some(route) => match acp_route_entry(route) {
                Some(entry) => self.acp_source(entry),
                None => self.fallback(route, &config),
            },
            None => self.source(&config),
        };
        source.start_in(prompt, sink, permissions, workspace)
    }

    fn start_in_context(
        &self,
        prompt: &str,
        sink: AgentSink,
        permissions: Arc<dyn PermissionPrompter>,
        workspace: Option<PathBuf>,
        route: Option<&str>,
        context: eb_api::TurnContext,
    ) -> Box<dyn AnswerHandle> {
        let config = self.config();
        let source: Arc<dyn AnswerSource> = match route {
            Some(route) => match acp_route_entry(route) {
                Some(entry) => self.acp_source(entry),
                None => self.fallback(route, &config),
            },
            None => self.source(&config),
        };
        source.start_in_context(prompt, sink, permissions, workspace, route, context)
    }
}

impl AgentRouter {
    /// The non-ACP route ids; anything unknown keeps the configured default.
    fn fallback(&self, route: &str, config: &RouterConfig) -> Arc<dyn AnswerSource> {
        match route {
            "dsh" => self.dsh.clone(),
            "custom" => Arc::new(CustomModel::new(config.custom.clone())),
            _ => self.source(config),
        }
    }
}

static ROUTER: OnceLock<Arc<AgentRouter>> = OnceLock::new();

/// One lock for the whole process, for every test that writes the composer
/// permission mode or asserts on what a gated tool call does under it. The
/// mode is a single process-global, so a lock private to one test module only
/// stops that module's own tests from colliding — two modules still write the
/// same global in parallel. Test-only: nothing in the product takes it.
#[cfg(test)]
pub fn mode_test_lock() -> std::sync::MutexGuard<'static, ()> {
    static LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
    // A test that panicked while holding it must not turn every later test
    // into a lock-poisoning panic: the failure that matters is already
    // reported by the test that made it.
    LOCK.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// Remember the composer ◇ choice across restarts. `load` only updates the
/// in-memory mode; the picker is what writes `router.json`. Write or
/// permission errors are returned to the caller instead of being swallowed
/// (EvoBuddy#83 item 2, aligned with #80's fail-loud credentials writes).
pub fn persist_permission_mode(mode: usize) -> Result<(), String> {
    set_permission_mode(mode);
    if let Some(router) = router() {
        let config = router.config();
        save(&config)?;
    }
    Ok(())
}

pub fn install(router: Arc<AgentRouter>) {
    let _ = ROUTER.set(router);
}

pub fn router() -> Option<Arc<AgentRouter>> {
    ROUTER.get().cloned()
}

/// Stop every ACP process tree owned by the installed router and return
/// verified stop evidence. Called by the transfer quiescence orchestrator.
pub fn quiesce_all() -> Result<Vec<eb_transfer::ProcessStopEvidence>, String> {
    match router() {
        Some(router) => router.quiesce_all(),
        None => Ok(Vec::new()),
    }
}

pub fn set_default(route: DefaultRoute) -> Result<(), String> {
    match router() {
        Some(router) => router.set_default(route),
        None => Err("agent router is not installed yet".into()),
    }
}

pub fn set_acp(entry: &AgentEntry) -> Result<(), String> {
    match router() {
        Some(router) => router.set_acp(entry),
        None => Err("agent router is not installed yet".into()),
    }
}

pub fn set_custom(config: CustomConfig) -> Result<(), String> {
    match router() {
        Some(router) => router.set_custom(config),
        None => Err("agent router is not installed yet".into()),
    }
}

/// The cached ACP agent for a task route (or the configured ACP agent when
/// `route` is `None` and the default route is ACP). Returns the agent and its
/// canonical `acp:<id>` route.
pub fn acp_agent_for_route(
    route: Option<&str>,
) -> Result<(Arc<AcpAgent>, String), String> {
    let router = router().ok_or("agent router is not installed yet")?;
    let config = router.config();
    let entry = match route {
        Some(route) => acp_route_entry(route)
            .ok_or_else(|| format!("{route} is not an ACP agent route"))?,
        None if config.default == DefaultRoute::Acp => agents::find(&config.acp)
            .filter(|entry| entry.selectable())
            .unwrap_or_else(agents::default_entry),
        None => return Err("current agent route is not an ACP agent".into()),
    };
    let canonical = format!("acp:{}", entry.id());
    Ok((router.acp_source(entry), canonical))
}

/// Whether the live ACP session for `route` would have to be rebuilt for a
/// turn at `workspace`/`session_id`. Returns `false` for non-ACP routes or
/// when the router holds no live slot (the host's own restore/workspace
/// tracking still supplies the rebuild signal).
pub fn acp_session_will_rebuild(
    route: &str,
    workspace: &std::path::Path,
    session_id: Option<&str>,
) -> bool {
    if !route.starts_with("acp") {
        return false;
    }
    let Ok((agent, _)) = acp_agent_for_route(Some(route)) else {
        return false;
    };
    agent.session_will_rebuild(workspace, session_id)
}

pub fn current() -> RouterConfig {
    router().map(|router| router.config()).unwrap_or_else(load)
}

pub fn label() -> String {
    let config = current();
    match config.default {
        DefaultRoute::Acp => format!(
            "ACP · {}",
            agents::find(&config.acp).map_or(config.acp.as_str(), AgentEntry::label)
        ),
        DefaultRoute::Dsh => format!("dsh · {}", crate::models::active_label()),
        DefaultRoute::Custom => format!(
            "Custom · {}",
            if config.custom.name.trim().is_empty() {
                config.custom.model
            } else {
                config.custom.name
            }
        ),
        DefaultRoute::Demo => "Demo".into(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The exact restart scenario from the field: router.json is saved
    /// without api_key (it lives in credentials.json), and load() must
    /// restore the custom model and re-attach the key.
    #[test]
    fn custom_config_survives_a_restart() {
        let _guard = crate::agents::home_test_lock();
        let temp = std::env::temp_dir().join(format!("eb-router-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&temp);
        std::fs::create_dir_all(temp.join(".evobuddy")).unwrap();
        std::fs::write(
            temp.join(".evobuddy/router.json"),
            r#"{"acp":"opencode","custom":{"base_url":"https://open.bigmodel.cn/api/coding/paas/v4","model":"glm-5.3-flash","name":"GLM2"},"default":"custom"}"#,
        )
        .unwrap();
        std::fs::write(
            temp.join(".evobuddy/credentials.json"),
            r#"{"CUSTOM_MODEL_API_KEY":"k-123"}"#,
        )
        .unwrap();

        let previous_home = std::env::var("HOME").ok();
        std::env::set_var("HOME", &temp);
        let config = load();
        match previous_home {
            Some(home) => std::env::set_var("HOME", home),
            None => std::env::remove_var("HOME"),
        }

        assert_eq!(config.default, DefaultRoute::Custom);
        assert_eq!(config.custom.name, "GLM2");
        assert_eq!(config.custom.model, "glm-5.3-flash");
        assert_eq!(config.custom.base_url, "https://open.bigmodel.cn/api/coding/paas/v4");
        assert_eq!(config.custom.api_key, "k-123");
        std::fs::remove_dir_all(&temp).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn router_save_writes_private_credentials() {
        use std::os::unix::fs::PermissionsExt;

        let _guard = crate::agents::home_test_lock();
        let temp = std::env::temp_dir().join(format!(
            "eb-router-credentials-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&temp).unwrap();
        let previous_home = std::env::var_os("HOME");
        std::env::set_var("HOME", &temp);
        let mut config = RouterConfig::default();
        config.custom.api_key = "k-router-secret".into();
        let result = save(&config);
        match previous_home {
            Some(home) => std::env::set_var("HOME", home),
            None => std::env::remove_var("HOME"),
        }
        result.unwrap();

        let path = temp.join(".evobuddy/credentials.json");
        assert_eq!(
            std::fs::metadata(&path).unwrap().permissions().mode() & 0o777,
            0o600
        );
        let stored: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(stored["CUSTOM_MODEL_API_KEY"], "k-router-secret");

        std::fs::remove_dir_all(&temp).unwrap();
    }

    #[test]
    fn router_save_propagates_credentials_write_failure() {
        let _guard = crate::agents::home_test_lock();
        let temp = std::env::temp_dir().join(format!(
            "eb-router-credential-fail-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let evobuddy = temp.join(".evobuddy");
        std::fs::create_dir_all(evobuddy.join("credentials.json")).unwrap();
        let previous_home = std::env::var_os("HOME");
        std::env::set_var("HOME", &temp);
        let mut config = RouterConfig::default();
        config.custom.api_key = "k-router-secret".into();
        let result = save(&config);
        let names: Vec<String> = std::fs::read_dir(&evobuddy)
            .unwrap()
            .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        match previous_home {
            Some(home) => std::env::set_var("HOME", home),
            None => std::env::remove_var("HOME"),
        }

        let error = result.unwrap_err();
        assert!(
            error.contains("replace") && error.contains("credentials.json"),
            "{error}"
        );
        assert!(
            names.iter().all(|name| !name.ends_with(".tmp")),
            "failed save leaked a temporary file: {names:?}"
        );
        assert!(evobuddy.join("credentials.json").is_dir());
        std::fs::remove_dir_all(&temp).unwrap();
    }

    #[test]
    fn route_ids_round_trip() {
        for route in [DefaultRoute::Acp, DefaultRoute::Dsh, DefaultRoute::Custom, DefaultRoute::Demo] {
            assert_eq!(DefaultRoute::parse(route.id()), route);
        }
    }

    /// The route menu is built from the manifest, so every selectable entry has
    /// to show up in it — and the labels must be the ones the entry reports.
    #[test]
    fn the_route_menu_lists_every_selectable_manifest_entry() {
        let _guard = crate::agents::home_test_lock();
        let rows = menu_rows();
        let selectable: Vec<&AgentEntry> = agents::all()
            .iter()
            .filter(|entry| entry.selectable())
            .collect();
        assert_eq!(rows.len(), selectable.len());
        for (position, agent) in selectable.iter().enumerate() {
            assert_eq!(rows[position].route, format!("acp:{}", agent.id()));
            assert_eq!(rows[position].label, format!("ACP · {}", agent.label()));
        }
        if let Some(lingma) = agents::find("lingma").filter(|entry| !entry.selectable()) {
            assert_eq!(lingma.id(), "lingma");
            assert!(rows.iter().all(|row| row.route != "acp:lingma"));
            assert!(acp_route_entry("acp:lingma").is_none());
        }
        assert!(acp_route_entry("acp:jcode").is_some());
        assert_eq!(menu_labels().len(), rows.len() + 3);
        for index in 0..menu_labels().len() {
            let route = route_for_menu(index).map(str::to_string);
            assert_eq!(menu_index(route.as_deref()), index, "menu index {index}");
        }
        assert_eq!(route_label(Some("acp:jcode")), "ACP · jcode");
        assert_eq!(route_label(Some("acp:pi")), "ACP · pi");
        assert_eq!(menu_index(Some("acp:gone")), 0);
    }

    struct HomeAgentReset {
        home: Option<std::ffi::OsString>,
        agent: Option<std::ffi::OsString>,
    }

    impl Drop for HomeAgentReset {
        fn drop(&mut self) {
            match &self.home {
                Some(home) => std::env::set_var("HOME", home),
                None => std::env::remove_var("HOME"),
            }
            match &self.agent {
                Some(agent) => std::env::set_var("EVOBUDDY_ACP_AGENT", agent),
                None => std::env::remove_var("EVOBUDDY_ACP_AGENT"),
            }
        }
    }

    #[cfg(unix)]
    #[test]
    fn custom_acp_slot_from_acp_json_selects_and_completes_a_fixture_turn() {
        use std::process::{Command, Stdio};

        if !Command::new("python3")
            .arg("--version")
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .map(|status| status.success())
            .unwrap_or(false)
        {
            eprintln!("skipping custom ACP integration test: python3 not available");
            return;
        }
        let _guard = crate::agents::home_test_lock();
        let temp = std::env::temp_dir().join(format!(
            "eb-router-custom-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let _ = std::fs::remove_dir_all(&temp);
        std::fs::create_dir_all(temp.join(".evobuddy")).unwrap();
        let _reset = HomeAgentReset {
            home: std::env::var_os("HOME"),
            agent: std::env::var_os("EVOBUDDY_ACP_AGENT"),
        };
        std::env::set_var("HOME", &temp);
        std::env::remove_var("EVOBUDDY_ACP_AGENT");

        let fixture = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../plugins/eb-plugin-acp-agent/tests/fixtures/fake_acp.py")
            .canonicalize()
            .expect("fake ACP fixture");
        let entry = crate::agents::save_custom(
            fixture.to_str().unwrap(),
            r#"["--custom"]"#,
            "Fixture Custom",
        )
        .unwrap();
        crate::agents::save(entry).unwrap();
        // Simulate a restart: selection comes from acp.json, not the env var.
        std::env::remove_var("EVOBUDDY_ACP_AGENT");

        let outcome = (|| -> Result<String, String> {
            let config = load();
            if config.default != DefaultRoute::Acp || config.acp != "custom" {
                return Err(format!(
                    "custom selection did not survive restart: {:?} {:?}",
                    config.default, config.acp
                ));
            }
            let entry = agents::find(&config.acp).ok_or("custom entry missing")?;
            if entry.label() != "Fixture Custom" {
                return Err(format!("unexpected label {}", entry.label()));
            }
            if entry.args() != ["--custom"] {
                return Err(format!("unexpected args {:?}", entry.args()));
            }
            if !entry.installed() {
                return Err("custom fixture command should be installed".into());
            }
            let rows = menu_rows();
            if !rows
                .iter()
                .any(|row| row.route == "acp:custom" && row.label == "ACP · Fixture Custom")
            {
                return Err("custom row missing from route menu".into());
            }
            if route_label(Some("acp:custom")) != "ACP · Fixture Custom"
                || menu_index(Some("acp:custom")) == 0
            {
                return Err("custom route label/index not wired".into());
            }
            let acp = AcpAgent::new(acp_config(entry));
            let (sink, stream) = AgentSink::channel();
            let _handle = acp.start("hello custom", sink);
            let mut deltas = String::new();
            loop {
                match stream.recv_timeout(std::time::Duration::from_secs(10)) {
                    Ok(eb_api::AgentEvent::Delta { text }) => deltas.push_str(&text),
                    Ok(eb_api::AgentEvent::Finished) => break,
                    Ok(eb_api::AgentEvent::Failed { message }) => {
                        return Err(format!("fixture turn failed: {message}"));
                    }
                    Ok(_) => {}
                    Err(error) => {
                        return Err(format!(
                            "fixture stream ended early: {error:?} (deltas {deltas:?})"
                        ));
                    }
                }
            }
            if !deltas.contains("Hello from ACP.") {
                return Err(format!("unexpected fixture answer {deltas:?}"));
            }
            Ok(deltas)
        })();
        let _ = std::fs::remove_dir_all(&temp);
        outcome.unwrap();
    }

    #[test]
    fn quiesce_all_without_live_agents_is_empty() {
        let router = AgentRouter::new(RouterConfig::default());
        assert!(router.quiesce_all().expect("idle router quiesce").is_empty());
    }
}

fn acp_route_entry(route: &str) -> Option<&'static AgentEntry> {
    route
        .strip_prefix("acp:")
        .and_then(agents::find)
        .filter(|entry| entry.selectable())
}


/// One ACP row of the route menu: route id plus label. Built once from the
/// manifest — keeping them in one table is what stops the composer's
/// index-based lookup and `route_label` from drifting apart when an entry is
/// added.
struct MenuRow {
    route: &'static str,
    label: &'static str,
}

fn menu_rows() -> &'static [MenuRow] {
    static ROWS: OnceLock<Mutex<Option<(usize, &'static [MenuRow])>>> = OnceLock::new();
    let entries = agents::all();
    // `all()` returns a stable leaked slice until the custom ACP config
    // changes; rebuilding on a pointer change lets Settings introduce a custom
    // slot without restarting the process.
    let key = entries.as_ptr() as usize;
    let cache = ROWS.get_or_init(|| Mutex::new(None));
    let mut cache = cache.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    if let Some((cached_key, rows)) = *cache {
        if cached_key == key {
            return rows;
        }
    }
    let rows: &'static [MenuRow] = Box::leak(
        entries
            .iter()
            .filter(|entry| entry.selectable())
            .map(|entry| MenuRow {
                route: leak(&format!("acp:{}", entry.id())),
                label: leak(&format!("ACP · {}", entry.label())),
            })
            .collect::<Vec<_>>()
            .into_boxed_slice(),
    );
    *cache = Some((key, rows));
    rows
}

/// `Contribs::menus` holds `&'static str`, so the labels outlive the table
/// they were built from. The manifest is read once per process, so this leaks a
/// handful of short strings exactly once.
fn leak(text: &str) -> &'static str {
    Box::leak(text.to_string().into_boxed_str())
}

/// Menu order shared by the composer selector and Settings labels.
pub fn menu_labels() -> Vec<&'static str> {
    let mut labels = vec!["Default"];
    labels.extend(menu_rows().iter().map(|row| row.label));
    labels.extend(["dsh", "Custom Model"]);
    labels
}

pub fn route_for_menu(index: usize) -> Option<&'static str> {
    let rows = menu_rows();
    match index {
        0 => None,
        i if i <= rows.len() => Some(rows[i - 1].route),
        i if i == rows.len() + 1 => Some("dsh"),
        i if i == rows.len() + 2 => Some("custom"),
        _ => None,
    }
}

pub fn menu_index(route: Option<&str>) -> usize {
    let route = match route {
        Some(route) => route,
        None => return 0,
    };
    let rows = menu_rows();
    rows.iter()
        .position(|row| row.route == route)
        .map_or_else(
            || match route {
                "dsh" => rows.len() + 1,
                "custom" => rows.len() + 2,
                _ => 0,
            },
            |position| position + 1,
        )
}

pub fn route_label(route: Option<&str>) -> String {
    match route {
        Some("dsh") => "dsh".into(),
        Some("custom") => {
            let custom = current().custom;
            if custom.name.trim().is_empty() {
                "Custom Model".into()
            } else {
                custom.name
            }
        }
        Some(route) => menu_rows()
            .iter()
            .find(|row| row.route == route)
            .map(|row| row.label.to_string())
            .unwrap_or_else(|| format!("Default · {}", label())),
        None => format!("Default · {}", label()),
    }
}


/// Resolve a task override to a concrete route string.
pub fn effective_route(override_route: Option<&str>) -> String {
    if let Some(route) = override_route {
        return route.to_string();
    }
    let config = current();
    match config.default {
        DefaultRoute::Acp => format!("acp:{}", config.acp),
        DefaultRoute::Dsh => "dsh".into(),
        DefaultRoute::Custom => "custom".into(),
        DefaultRoute::Demo => "demo".into(),
    }
}
