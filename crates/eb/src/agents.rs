//! The ACP agent manifest: which external agents EvoBuddy knows how to drive.
//!
//! The table lives in `data/agents.json` and is compiled in; `~/.evobuddy/agents.d/*.json`
//! adds or overrides entries without a host upgrade. Resolution is deliberately
//! dumb — an ordered candidate list, the first existing file wins — and nothing
//! here downloads or installs anything: an agent that is not on disk stays
//! uninstalled and the settings page says so.
//!
//! A bare command name on `PATH` is not proof of identity: any program with
//! that name counts. An entry may therefore declare the state directories its
//! agent keeps under `$HOME` (`home`), and [`AgentEntry::verified`] requires one
//! of them to exist. Paths are matched exactly — `~/.opencodereview` and
//! `~/.qodersec` are not `~/.opencode` or `~/.qoder`.
//!
//! `EVOBUDDY_ACP_AGENT` still overrides the selection for ad-hoc runs; the
//! persisted choice lives in `~/.evobuddy/acp.json`.
//!
//! An entry marked `experimental` is hidden from selection — Settings radios,
//! the composer route menu and route lookup — until `EVOBUDDY_ACP_EXPERIMENTAL=1`
//! opts in: its end-to-end prompt, permission, cancellation and disconnect
//! paths are not verified yet.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};

use eb_plugin_acp_agent::AcpConfig;
use serde::Deserialize;

const BUILTIN: &str = include_str!("../data/agents.json");
const EXPERIMENTAL_ENV: &str = "EVOBUDDY_ACP_EXPERIMENTAL";

/// Reserved manifest id for the `~/.evobuddy/acp.json` custom slot.
pub const CUSTOM_ID: &str = "custom";

/// The custom ACP command configured in `~/.evobuddy/acp.json`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CustomAcpConfig {
    pub command: String,
    pub args: Vec<String>,
    /// The argument text as the settings form shows it; a JSON array is
    /// rendered as JSON so [`AcpConfig::parse_args`] round-trips it exactly.
    pub args_text: String,
    pub name: String,
}

#[derive(Clone, Debug, Deserialize)]
pub struct AgentEntry {
    id: String,
    label: String,
    description: String,
    commands: Vec<String>,
    args: Vec<String>,
    #[serde(default)]
    env: BTreeMap<String, String>,
    #[serde(default)]
    requires: Vec<String>,
    /// State directories the agent keeps under `$HOME`, any one of which
    /// confirms that a same-named program on `PATH` really is this agent.
    #[serde(default)]
    home: Vec<String>,
    #[serde(default)]
    min_version: Option<String>,
    #[serde(default)]
    hint: Option<String>,
    /// Opt-in only until a signed-in end-to-end prompt, permission, cancel and
    /// disconnect run has been verified.
    #[serde(default)]
    experimental: bool,
    source: Source,
}

#[derive(Clone, Debug, Deserialize)]
pub struct Source {
    kind: String,
    #[serde(default)]
    id: Option<String>,
}

#[derive(Clone, Debug, Deserialize)]
struct Table {
    schema_version: u32,
    #[serde(default)]
    agents: Vec<AgentEntry>,
    #[serde(default)]
    candidates: Vec<AgentEntry>,
}

impl AgentEntry {
    pub fn id(&self) -> &str {
        &self.id
    }

    pub fn label(&self) -> &str {
        &self.label
    }

    pub fn description(&self) -> &str {
        &self.description
    }

    pub fn commands(&self) -> &[String] {
        &self.commands
    }

    pub fn args(&self) -> &[String] {
        &self.args
    }

    pub fn env(&self) -> &BTreeMap<String, String> {
        &self.env
    }

    pub fn requires(&self) -> &[String] {
        &self.requires
    }

    pub fn home(&self) -> &[String] {
        &self.home
    }

    /// The declared state directories that exist on this machine, in
    /// declaration order.
    pub fn home_found(&self) -> Vec<PathBuf> {
        self.home
            .iter()
            .map(|path| expand_tilde(path))
            .filter(|path| path.exists())
            .collect()
    }

    /// An entry that declares no state directory is not checked; one that does
    /// needs at least one of those paths to exist.
    pub fn home_ok(&self) -> bool {
        self.home.is_empty() || self.home.iter().any(|path| expand_tilde(path).exists())
    }

    /// Startable *and* confirmed to be this agent, and selectable — an
    /// experimental entry only becomes verified after explicit opt-in.
    pub fn verified(&self) -> bool {
        self.installed() && self.home_ok() && self.selectable()
    }

    pub fn experimental(&self) -> bool {
        self.experimental
    }

    pub fn selectable(&self) -> bool {
        self.selectable_with(experimental_enabled())
    }

    pub fn selectable_with(&self, experimental_opt_in: bool) -> bool {
        !self.experimental || experimental_opt_in
    }

    pub fn min_version(&self) -> Option<&str> {
        self.min_version.as_deref()
    }

    pub fn hint(&self) -> Option<&str> {
        self.hint.as_deref()
    }

    /// Where the entry came from, as the settings page shows it.
    pub fn source_label(&self) -> String {
        match &self.source.id {
            Some(id) => format!("{}:{id}", self.source.kind),
            None => self.source.kind.clone(),
        }
    }

    /// The program plus arguments to spawn, or `None` when nothing on this
    /// machine resolves. No fallback downloads anything.
    pub fn launch(&self) -> Option<(PathBuf, Vec<String>)> {
        let program = self.commands.iter().find_map(|candidate| resolve(candidate))?;
        Some((program, self.args.clone()))
    }

    pub fn installed(&self) -> bool {
        // A custom command is user-supplied: there is no manifest identity to
        // cross-check, so "installed" is just "this executable file exists".
        if self.id == CUSTOM_ID {
            return self.commands.iter().any(|candidate| resolve(candidate).is_some());
        }
        self.commands.iter().any(|candidate| resolve(candidate).is_some())
            && self.requires.iter().all(|name| resolve(name).is_some())
            && self.self_present()
    }

    pub fn self_backed(&self) -> bool {
        self.commands.iter().any(|command| command == "{self}")
    }

    /// `{self}` is this binary on every machine, so it cannot prove that an
    /// external agent is present. A self-backed entry with a declared state
    /// directory counts as present only when one of those directories exists.
    pub fn self_present(&self) -> bool {
        !self.self_backed() || self.home.is_empty() || self.home_ok()
    }

    /// The command line as the settings page shows it.
    pub fn command(&self) -> String {
        match self.launch() {
            Some((program, args)) => format!("{} {}", program.display(), args.join(" ")),
            None => format!("{} {}", self.commands.join(" | "), self.args.join(" ")),
        }
    }
}

/// One candidate: `{self}` is the running EvoBuddy binary (for entries whose
/// command is an internal mode such as `lingma-bridge`); an absolute or
/// separator-bearing path is taken as written; a bare name is looked up on
/// `PATH`. A bare name is never resolved against the working directory — that
/// is the task workspace, and a file dropped there must not shadow the real
/// agent.
fn resolve(candidate: &str) -> Option<PathBuf> {
    if candidate.is_empty() {
        return None;
    }
    if candidate == "{self}" {
        return resolve_self();
    }
    let path = expand_tilde(candidate);
    if path.is_absolute() || path.components().count() > 1 {
        return path.is_file().then_some(path);
    }
    let name = path.file_name()?;
    std::env::var_os("PATH").and_then(|paths| {
        std::env::split_paths(&paths)
            .map(|dir| dir.join(name))
            .find(|candidate| candidate.is_file())
    })
}

pub(crate) fn resolve_self() -> Option<PathBuf> {
    std::env::current_exe()
        .ok()
        .filter(|path| path.is_file())
}

pub(crate) fn expand_tilde(candidate: &str) -> PathBuf {
    if let Some(rest) = candidate.strip_prefix("~/") {
        if let Some(home) = std::env::var_os("HOME") {
            return PathBuf::from(home).join(rest);
        }
    }
    PathBuf::from(candidate)
}

/// The inverse of [`expand_tilde`], for the paths the settings page prints.
pub(crate) fn shorten_home(path: &Path) -> String {
    if let Some(home) = std::env::var_os("HOME") {
        if let Ok(rest) = path.strip_prefix(&home) {
            return format!("~/{}", rest.display());
        }
    }
    path.display().to_string()
}

fn builtin() -> &'static Table {
    static TABLE: OnceLock<Table> = OnceLock::new();
    TABLE.get_or_init(|| serde_json::from_str(BUILTIN).expect("data/agents.json must parse"))
}

/// The compiled-in table plus `~/.evobuddy/agents.d`, read once per process.
/// A user entry replaces a built-in one with the same id in place, so menu
/// positions stay stable; a new id is appended. A candidate whose ACP entry
/// point resolves *and* whose state directory is there is appended too: an
/// agent EvoBuddy can actually start is routable, and one it cannot stays a
/// scan hint.
fn merged() -> &'static [AgentEntry] {
    static MERGED: OnceLock<Vec<AgentEntry>> = OnceLock::new();
    MERGED
        .get_or_init(|| {
            let mut base = merge(builtin().agents.clone(), user_entries());
            for candidate in &builtin().candidates {
                if candidate.verified() && !base.iter().any(|known| known.id == candidate.id) {
                    base.push(candidate.clone());
                }
            }
            base
        })
        .as_slice()
}

fn merge(mut base: Vec<AgentEntry>, user: Vec<AgentEntry>) -> Vec<AgentEntry> {
    for entry in user {
        match base.iter_mut().find(|known| known.id == entry.id) {
            Some(slot) => *slot = entry,
            None => base.push(entry),
        }
    }
    base
}

fn user_dir() -> Option<PathBuf> {
    std::env::var_os("HOME").map(|home| PathBuf::from(home).join(".evobuddy/agents.d"))
}

fn user_entries() -> Vec<AgentEntry> {
    let Some(dir) = user_dir() else {
        return Vec::new();
    };
    let Ok(entries) = std::fs::read_dir(&dir) else {
        return Vec::new();
    };
    let mut found: Vec<AgentEntry> = Vec::new();
    for entry in entries.flatten() {
        let path = entry.path();
        if path.extension().and_then(|ext| ext.to_str()) != Some("json") {
            continue;
        }
        let Ok(text) = std::fs::read_to_string(&path) else {
            continue;
        };
        match parse_user_file(&text) {
            Ok(entries) => {
                for entry in entries {
                    if found.iter().any(|known| known.id == entry.id) {
                        eprintln!(
                            "[evobuddy] agent '{}' declared twice in {}; keeping the first",
                            entry.id,
                            path.display()
                        );
                        continue;
                    }
                    found.push(entry);
                }
            }
            Err(error) => eprintln!("[evobuddy] ignoring agent file {}: {error}", path.display()),
        }
    }
    found
}

/// One file is either a single entry or `{"schema_version": 1, "agents": [...]}`.
/// Unknown members are ignored; a malformed file is skipped, never fatal.
fn parse_user_file(text: &str) -> Result<Vec<AgentEntry>, String> {
    let value: serde_json::Value =
        serde_json::from_str(text).map_err(|error| format!("bad json: {error}"))?;
    if let Some(schema) = value.get("schema_version").and_then(serde_json::Value::as_u64) {
        if schema != 1 {
            return Err(format!("unsupported schema_version {schema}"));
        }
    }
    let entries: Vec<AgentEntry> = if value.get("agents").is_some() {
        serde_json::from_value::<Table>(value)
            .map_err(|error| format!("bad agents list: {error}"))?
            .agents
    } else {
        vec![
            serde_json::from_value::<AgentEntry>(value)
                .map_err(|error| format!("bad agent entry: {error}"))?,
        ]
    };
    for entry in &entries {
        if !valid_id(&entry.id) {
            return Err(format!("invalid agent id '{}'", entry.id));
        }
        if entry.commands.is_empty() {
            return Err(format!("agent '{}' declares no commands", entry.id));
        }
        // A relative state path would be resolved against the working
        // directory, which is the task workspace.
        for path in &entry.home {
            if !(path.starts_with("~/") || Path::new(path).is_absolute()) {
                return Err(format!(
                    "agent '{}' declares a home path that is neither absolute nor ~/-prefixed: {path}",
                    entry.id
                ));
            }
        }
    }
    Ok(entries)
}

fn valid_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 64
        && id
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
        && id.chars().next().is_some_and(|c| c.is_ascii_alphanumeric())
}

/// The routable agents, in menu order. A configured custom ACP slot is
/// appended (or replaces a user entry with the reserved id) at the end.
pub fn all() -> &'static [AgentEntry] {
    static ALL: OnceLock<Mutex<Option<(Option<usize>, &'static [AgentEntry])>>> = OnceLock::new();
    let custom = custom_entry();
    let key = custom.map(|entry| entry as *const AgentEntry as usize);
    let cache = ALL.get_or_init(|| Mutex::new(None));
    let mut cache = cache.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    if let Some((cached_key, entries)) = *cache {
        if cached_key == key {
            return entries;
        }
    }
    let entries: &'static [AgentEntry] = match custom {
        None => merged(),
        Some(custom) => {
            let mut entries = merged().to_vec();
            match entries.iter_mut().find(|entry| entry.id == CUSTOM_ID) {
                Some(slot) => *slot = custom.clone(),
                None => entries.push(custom.clone()),
            }
            Box::leak(entries.into_boxed_slice())
        }
    };
    *cache = Some((key, entries));
    entries
}

/// Manifest entries that cannot be routed yet: the candidates whose ACP entry
/// point does not resolve, or whose state directory is missing. A candidate
/// that passes both is promoted into [`all`], so no entry is ever listed twice.
pub fn candidates() -> &'static [AgentEntry] {
    static HINTS: OnceLock<Vec<AgentEntry>> = OnceLock::new();
    HINTS.get_or_init(|| {
        builtin()
            .candidates
            .iter()
            .filter(|candidate| {
                !merged().iter().any(|known| known.id == candidate.id)
                    && !(candidate.id == CUSTOM_ID && custom_entry().is_some())
            })
            .cloned()
            .collect()
    })
    .as_slice()
}

pub fn find(id: &str) -> Option<&'static AgentEntry> {
    if id == CUSTOM_ID {
        if let Some(custom) = custom_entry() {
            return Some(custom);
        }
    }
    all().iter().find(|entry| entry.id == id)
}

/// Any manifest entry, routable or scan-only. The probe uses this so a
/// candidate can be handshake-tested before it is promoted — a name clash is
/// exactly what the handshake is there to expose.
pub fn lookup(id: &str) -> Option<&'static AgentEntry> {
    find(id).or_else(|| candidates().iter().find(|entry| entry.id() == id))
}

pub fn default_entry() -> &'static AgentEntry {
    all()
        .first()
        .expect("the manifest declares at least one agent")
}

fn experimental_opt_in(value: Option<&str>) -> bool {
    value.is_some_and(|value| value == "1" || value.eq_ignore_ascii_case("true"))
}

pub fn experimental_enabled() -> bool {
    experimental_opt_in(std::env::var(EXPERIMENTAL_ENV).ok().as_deref())
}

fn config_path() -> PathBuf {
    std::env::var_os("HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("."))
        .join(".evobuddy/acp.json")
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum CustomFileState {
    Missing,
    Absent,
    Invalid(String),
    Configured(CustomAcpConfig),
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct CustomKey {
    path: PathBuf,
    state: CustomFileState,
}

#[derive(Default)]
struct CustomCache {
    key: Option<CustomKey>,
    entry: Option<&'static AgentEntry>,
}

fn custom_from_value(value: &serde_json::Value) -> Result<Option<CustomAcpConfig>, String> {
    let object = value
        .as_object()
        .ok_or_else(|| "acp.json must contain a JSON object".to_string())?;
    let block = if let Some(block) = object.get("custom") {
        block
    } else if object.contains_key("command") {
        // Also accept the flat shape so a hand-written acp.json works.
        value
    } else if object.get("agent").and_then(serde_json::Value::as_str) == Some(CUSTOM_ID) {
        return Err("custom ACP agent is selected but no command is configured".into());
    } else {
        return Ok(None);
    };
    let block = block
        .as_object()
        .ok_or_else(|| "custom ACP config must be an object".to_string())?;
    let command = block
        .get("command")
        .and_then(serde_json::Value::as_str)
        .map(str::trim)
        .filter(|command| !command.is_empty())
        .ok_or_else(|| "custom ACP config needs a non-empty command".to_string())?;
    let (args, args_text) = match block.get("args") {
        None | Some(serde_json::Value::Null) => (Vec::new(), String::new()),
        Some(serde_json::Value::String(raw)) => (AcpConfig::parse_args(raw), raw.trim().to_string()),
        Some(serde_json::Value::Array(items)) => {
            let mut args = Vec::with_capacity(items.len());
            for item in items {
                args.push(
                    item.as_str()
                        .ok_or_else(|| "custom ACP args must be strings".to_string())?
                        .to_string(),
                );
            }
            let text = serde_json::to_string(&args).map_err(|error| error.to_string())?;
            (args, text)
        }
        Some(_) => {
            return Err("custom ACP args must be a string or an array of strings".into());
        }
    };
    let name = match block.get("name") {
        None | Some(serde_json::Value::Null) => "Custom ACP agent".to_string(),
        Some(serde_json::Value::String(name)) if !name.trim().is_empty() => name.trim().to_string(),
        Some(serde_json::Value::String(_)) => "Custom ACP agent".to_string(),
        Some(_) => return Err("custom ACP name must be a string".into()),
    };
    Ok(Some(CustomAcpConfig {
        command: command.to_string(),
        args,
        args_text,
        name,
    }))
}

fn read_acp_value(path: &Path) -> Result<Option<serde_json::Value>, String> {
    match std::fs::read_to_string(path) {
        Ok(text) => serde_json::from_str::<serde_json::Value>(&text)
            .map(Some)
            .map_err(|error| format!("bad json: {error}")),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error.to_string()),
    }
}

fn read_custom_config() -> Result<Option<CustomAcpConfig>, String> {
    match read_acp_value(&config_path())? {
        Some(value) => custom_from_value(&value),
        None => Ok(None),
    }
}

/// The saved custom ACP configuration, read from `~/.evobuddy/acp.json`
/// without rewriting it. A malformed file is reported as an error and leaves
/// the saved configuration untouched.
pub fn custom_config() -> Result<Option<CustomAcpConfig>, String> {
    read_custom_config()
}

fn custom_entry_from(config: &CustomAcpConfig) -> AgentEntry {
    AgentEntry {
        id: CUSTOM_ID.into(),
        label: config.name.clone(),
        description: format!(
            "Custom ACP agent configured in {}",
            shorten_home(&config_path())
        ),
        commands: vec![config.command.clone()],
        args: config.args.clone(),
        env: BTreeMap::new(),
        requires: Vec::new(),
        home: Vec::new(),
        min_version: None,
        hint: None,
        experimental: false,
        source: Source {
            kind: "custom".into(),
            id: None,
        },
    }
}

fn custom_entry() -> Option<&'static AgentEntry> {
    static CUSTOM: OnceLock<Mutex<CustomCache>> = OnceLock::new();
    let path = config_path();
    let (state, config) = match read_acp_value(&path) {
        Ok(None) => (CustomFileState::Missing, None),
        Ok(Some(value)) => match custom_from_value(&value) {
            Ok(Some(config)) => (
                CustomFileState::Configured(config.clone()),
                Some(config),
            ),
            Ok(None) => (CustomFileState::Absent, None),
            Err(error) => (CustomFileState::Invalid(error), None),
        },
        Err(error) => (CustomFileState::Invalid(error), None),
    };
    let key = CustomKey { path, state };
    let cache = CUSTOM.get_or_init(|| Mutex::new(CustomCache::default()));
    let mut cache = cache.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    if cache.key.as_ref() != Some(&key) {
        cache.entry = config
            .as_ref()
            .map(|config| -> &'static AgentEntry { Box::leak(Box::new(custom_entry_from(config))) });
        cache.key = Some(key);
    }
    cache.entry
}

fn acp_object_for_write(path: &Path) -> Result<serde_json::Map<String, serde_json::Value>, String> {
    match std::fs::read_to_string(path) {
        Ok(text) => {
            let value: serde_json::Value = serde_json::from_str(&text).map_err(|error| {
                format!(
                    "{} is not valid JSON ({error}); refusing to overwrite it",
                    path.display()
                )
            })?;
            match value {
                serde_json::Value::Object(object) => Ok(object),
                _ => Err(format!(
                    "{} must contain a JSON object; refusing to overwrite it",
                    path.display()
                )),
            }
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            Ok(serde_json::Map::new())
        }
        Err(error) => Err(format!("{}: {error}", path.display())),
    }
}

fn write_acp_object(
    path: &Path,
    object: serde_json::Map<String, serde_json::Value>,
) -> Result<(), String> {
    let root = path
        .parent()
        .map(Path::to_path_buf)
        .unwrap_or_else(|| PathBuf::from("."));
    std::fs::create_dir_all(&root).map_err(|error| error.to_string())?;
    let value = serde_json::Value::Object(object);
    std::fs::write(
        path,
        serde_json::to_string_pretty(&value).unwrap_or_default(),
    )
    .map_err(|error| error.to_string())
}

/// Save the custom ACP slot into `~/.evobuddy/acp.json` without dropping the
/// selection or any other members. Returns the freshly built manifest entry;
/// the caller can then select it through [`save`].
pub fn save_custom(
    command: &str,
    args_text: &str,
    name: &str,
) -> Result<&'static AgentEntry, String> {
    let command = command.trim();
    if command.is_empty() {
        return Err("executable path is required".into());
    }
    let name = name.trim();
    let name = if name.is_empty() {
        "Custom ACP agent"
    } else {
        name
    };
    let path = config_path();
    let mut object = acp_object_for_write(&path)?;
    object.insert(
        "custom".into(),
        serde_json::json!({
            "command": command,
            "args": args_text.trim(),
            "name": name,
        }),
    );
    write_acp_object(&path, object)?;
    custom_entry().ok_or_else(|| "custom ACP config was not accepted".to_string())
}

pub fn selected() -> &'static AgentEntry {
    if let Ok(value) = std::env::var("EVOBUDDY_ACP_AGENT") {
        if let Some(entry) = find(&value).filter(|entry| entry.selectable()) {
            return entry;
        }
    }
    if let Ok(text) = std::fs::read_to_string(config_path()) {
        if let Ok(value) = serde_json::from_str::<serde_json::Value>(&text) {
            if let Some(entry) = value["agent"]
                .as_str()
                .and_then(find)
                .filter(|entry| entry.selectable())
            {
                return entry;
            }
        }
    }
    default_entry()
}

pub fn save(entry: &AgentEntry) -> Result<(), String> {
    if !entry.selectable() {
        return Err(format!(
            "{} is experimental; set EVOBUDDY_ACP_EXPERIMENTAL=1 to select it",
            entry.label()
        ));
    }
    let path = config_path();
    let mut object = acp_object_for_write(&path)?;
    object.insert(
        "agent".into(),
        serde_json::Value::String(entry.id().to_string()),
    );
    write_acp_object(&path, object)?;
    std::env::set_var("EVOBUDDY_ACP_AGENT", entry.id());
    Ok(())
}

/// Environment overrides for a spawned external agent. The AppImage puts its
/// own libraries first in `LD_LIBRARY_PATH`; a host-installed agent must not
/// inherit them. The launcher records the host value before prepending the
/// bundle.
pub fn external_env() -> Vec<(String, String)> {
    match std::env::var("EVOBUDDY_HOST_LD_LIBRARY_PATH") {
        Ok(value) => vec![("LD_LIBRARY_PATH".to_string(), value)],
        Err(_) => Vec::new(),
    }
}

/// Serializes tests that mutate `HOME` with tests that read the dynamic
/// manifest (`all`/`find`/`selected`), which reads `~/.evobuddy/acp.json`.
#[cfg(test)]
pub fn home_test_lock() -> std::sync::MutexGuard<'static, ()> {
    static LOCK: Mutex<()> = Mutex::new(());
    LOCK.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scratch(tag: &str) -> PathBuf {
        let root = std::env::temp_dir().join(format!("eb-agents-{}-{tag}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        root
    }

    fn entry(id: &str, commands: &[&str], requires: &[&str]) -> AgentEntry {
        entry_with_home(id, commands, requires, &[])
    }

    fn entry_with_home(
        id: &str,
        commands: &[&str],
        requires: &[&str],
        home: &[&str],
    ) -> AgentEntry {
        AgentEntry {
            id: id.into(),
            label: id.into(),
            description: String::new(),
            commands: commands.iter().map(|name| name.to_string()).collect(),
            args: vec!["acp".into()],
            env: BTreeMap::new(),
            requires: requires.iter().map(|name| name.to_string()).collect(),
            home: home.iter().map(|path| path.to_string()).collect(),
            min_version: None,
            hint: None,
            experimental: false,
            source: Source {
                kind: "user".into(),
                id: None,
            },
        }
    }

    #[test]
    fn the_builtin_table_parses_and_is_well_formed() {
        let table = builtin();
        assert_eq!(table.schema_version, 1);
        assert!(!table.agents.is_empty());
        for entry in &table.agents {
            assert!(valid_id(&entry.id), "bad id {}", entry.id);
            assert!(!entry.commands.is_empty(), "{} declares no commands", entry.id);
            assert!(
                matches!(entry.source.kind.as_str(), "builtin" | "registry" | "user"),
                "{} has an unknown source kind",
                entry.id
            );
            for path in &entry.home {
                assert!(
                    path.starts_with("~/") || Path::new(path).is_absolute(),
                    "{} declares a home path that is neither absolute nor ~/-prefixed: {path}",
                    entry.id
                );
            }
        }
        let ids: Vec<&str> = table.agents.iter().map(|entry| entry.id.as_str()).collect();
        let mut unique = ids.clone();
        unique.sort_unstable();
        unique.dedup();
        assert_eq!(ids.len(), unique.len(), "duplicate ids in the manifest");
    }

    #[test]
    fn the_four_historical_slots_keep_their_order_and_arguments() {
        let table = builtin();
        let ids: Vec<&str> = table.agents.iter().map(|entry| entry.id.as_str()).collect();
        assert_eq!(&ids[..4], ["opencode", "grok", "jcode", "pi"]);
        assert_eq!(table.agents[0].args, ["acp"]);
        assert_eq!(table.agents[1].args, ["agent", "stdio"]);
        assert_eq!(table.agents[2].args, ["acp"]);
        assert!(table.agents[3].args.is_empty());
        // pi speaks no ACP itself, so its slot is the adapter — and the adapter
        // is never fetched for the user.
        assert_eq!(table.agents[3].commands, ["pi-acp"]);
        assert_eq!(table.agents[3].requires, ["pi"]);
    }

    #[test]
    fn deepseek_harness_is_routable_with_its_acp_profile() {
        let entry = find("deepseek").expect("deepseek should be a routable entry");
        assert_eq!(entry.label(), "DeepSeek Harness");
        // The Desktop app bundles a `dsh` launcher; prefer it, then fall back to PATH.
        assert_eq!(
            entry.commands(),
            [
                "/Applications/DeepSeek Harness.app/Contents/Resources/runtime/cli/bin/dsh",
                "~/Applications/DeepSeek Harness.app/Contents/Resources/runtime/cli/bin/dsh",
                "dsh",
            ]
        );
        assert_eq!(entry.args(), ["--profile", "acp"]);
        assert_eq!(entry.home(), ["~/.dsh"]);
        assert_eq!(entry.source_label(), "builtin");
    }

    #[test]
    fn antigravity_cli_is_routable_with_its_acp_subcommand() {
        let entry = find("antigravity").expect("antigravity should be a routable entry");
        assert_eq!(entry.label(), "Google Antigravity");
        assert_eq!(entry.commands(), ["~/.local/bin/agy", "agy"]);
        assert_eq!(entry.args(), ["acp"]);
        assert_eq!(entry.home(), ["~/.gemini/antigravity-cli"]);
        assert_eq!(entry.source_label(), "registry:antigravity-acp");
    }

    #[test]
    fn lingma_is_experimental_until_explicitly_opted_in() {
        let lingma = find("lingma").expect("lingma should be a routable entry");
        assert!(lingma.experimental());
        assert!(!lingma.selectable_with(false));
        assert!(lingma.selectable_with(true));
        assert!(!find("opencode").unwrap().experimental());

        assert!(experimental_opt_in(Some("1")));
        assert!(experimental_opt_in(Some("true")));
        assert!(experimental_opt_in(Some("TRUE")));
        assert!(!experimental_opt_in(None));
        assert!(!experimental_opt_in(Some("0")));
        assert!(!experimental_opt_in(Some("yes")));
    }

    #[test]
    fn the_candidates_are_well_formed_and_never_shadow_an_agent() {
        let table = builtin();
        for entry in &table.candidates {
            assert!(valid_id(&entry.id), "bad id {}", entry.id);
            assert!(!entry.commands.is_empty(), "{} declares no commands", entry.id);
            assert!(
                matches!(entry.source.kind.as_str(), "builtin" | "registry" | "user"),
                "{} has an unknown source kind",
                entry.id
            );
            assert!(
                !table.agents.iter().any(|agent| agent.id == entry.id),
                "candidate {} is also a routable agent",
                entry.id
            );
        }
    }

    #[test]
    fn every_id_round_trips_through_find() {
        let _guard = home_test_lock();
        for entry in all() {
            assert_eq!(find(entry.id()).map(|found| found.id()), Some(entry.id()));
        }
        assert!(find("nope").is_none());
    }

    #[test]
    fn an_absolute_candidate_wins_and_a_missing_one_is_uninstalled() {
        let root = scratch("resolve");
        let program = root.join("fake-agent");
        std::fs::write(&program, "#!/bin/sh\n").unwrap();

        let present = entry("present", &[program.to_str().unwrap(), "definitely-not-on-path"], &[]);
        assert_eq!(present.launch().map(|(path, _)| path), Some(program.clone()));
        assert!(present.installed());

        let missing = entry("missing", &["definitely-not-on-path"], &[]);
        assert!(missing.launch().is_none());
        assert!(!missing.installed());
        // An uninstalled entry still shows what it looked for.
        assert_eq!(missing.command(), "definitely-not-on-path acp");
    }

    #[test]
    fn self_resolves_to_the_running_binary() {
        let current = std::env::current_exe().unwrap();
        assert_eq!(resolve("{self}"), Some(current));
        let bridged = entry("bridged", &["{self}"], &[]);
        assert!(bridged.self_backed());
        assert_eq!(bridged.launch().map(|(path, _)| path), resolve("{self}"));
        assert!(bridged.installed());
    }

    #[test]
    fn a_self_backed_entry_needs_its_state_directory_to_count_as_installed() {
        let root = scratch("self-home");
        let state = root.join("state");
        let bridged = entry_with_home("bridged", &["{self}"], &[], &[state.to_str().unwrap()]);
        assert!(bridged.self_backed());
        assert!(bridged.launch().is_some());
        assert!(!bridged.home_ok());
        assert!(!bridged.self_present());
        assert!(!bridged.installed());
        assert!(!bridged.verified());

        std::fs::create_dir_all(&state).unwrap();
        assert!(bridged.home_ok());
        assert!(bridged.self_present());
        assert!(bridged.installed());
        assert!(bridged.verified());
    }

    #[test]
    fn requires_gates_installed_even_when_the_program_resolves() {
        let root = scratch("requires");
        let program = root.join("adapter");
        std::fs::write(&program, "#!/bin/sh\n").unwrap();

        let gated = entry(
            "gated",
            &[program.to_str().unwrap()],
            &["definitely-not-on-path"],
        );
        assert!(gated.launch().is_some());
        assert!(!gated.installed());
    }

    #[test]
    fn a_missing_state_directory_blocks_verification_but_not_launching() {
        let root = scratch("home-missing");
        let program = root.join("fake-agent");
        std::fs::write(&program, "#!/bin/sh\n").unwrap();
        let state = root.join("state");

        let clash = entry_with_home(
            "clash",
            &[program.to_str().unwrap()],
            &[],
            &[state.to_str().unwrap()],
        );
        // The same-named program is there and would start — it is just not
        // known to be this agent.
        assert!(clash.launch().is_some());
        assert!(clash.installed());
        assert!(!clash.home_ok());
        assert!(!clash.verified());
        assert!(clash.home_found().is_empty());

        std::fs::create_dir_all(&state).unwrap();
        assert!(clash.home_ok());
        assert!(clash.verified());
        assert_eq!(clash.home_found(), [state]);
    }

    #[test]
    fn one_existing_state_directory_is_enough_and_none_declared_means_no_check() {
        let root = scratch("home-any");
        let program = root.join("fake-agent");
        std::fs::write(&program, "#!/bin/sh\n").unwrap();
        let present = root.join("present");
        std::fs::create_dir_all(&present).unwrap();

        let any = entry_with_home(
            "any",
            &[program.to_str().unwrap()],
            &[],
            &[root.join("absent").to_str().unwrap(), present.to_str().unwrap()],
        );
        assert_eq!(any.home_found(), [present.clone()]);
        assert!(any.verified());

        let unchecked = entry("unchecked", &[program.to_str().unwrap()], &[]);
        assert!(unchecked.home().is_empty());
        assert!(unchecked.home_ok());
        assert!(unchecked.verified());
    }

    #[test]
    fn a_user_file_may_not_declare_a_relative_home_path() {
        let relative = r#"{"schema_version":1,"id":"x","label":"x","description":"d",
            "commands":["x"],"args":[],"home":["relative/state"],"source":{"kind":"user"}}"#;
        assert!(parse_user_file(relative).is_err());

        let absolute = r#"{"schema_version":1,"id":"x","label":"x","description":"d",
            "commands":["x"],"args":[],"home":["~/state"],"source":{"kind":"user"}}"#;
        assert!(parse_user_file(absolute).is_ok());
    }

    #[test]
    fn a_user_entry_overrides_a_builtin_in_place_and_a_new_id_appends() {
        let base = vec![entry("opencode", &["opencode"], &[]), entry("grok", &["grok"], &[])];
        let user = vec![
            entry("grok", &["/opt/grok/bin/grok"], &[]),
            entry("fake-acp", &["/tmp/fake-acp-wrapper.sh"], &[]),
        ];
        let merged = merge(base, user);
        let ids: Vec<&str> = merged.iter().map(|entry| entry.id.as_str()).collect();
        assert_eq!(ids, ["opencode", "grok", "fake-acp"]);
        assert_eq!(merged[1].commands, ["/opt/grok/bin/grok"]);
    }

    #[test]
    fn a_user_file_may_be_one_entry_or_a_list_and_bad_ones_are_rejected() {
        let single = parse_user_file(
            r#"{"schema_version":1,"id":"fake-acp","label":"fake","description":"d",
                "commands":["/tmp/fake-acp-wrapper.sh"],"args":["acp"],"source":{"kind":"user"}}"#,
        )
        .unwrap();
        assert_eq!(single.len(), 1);
        assert_eq!(single[0].id, "fake-acp");

        let list = parse_user_file(
            r#"{"schema_version":1,"agents":[
                {"id":"a","label":"a","description":"d","commands":["a"],"args":[],"source":{"kind":"user"}},
                {"id":"b","label":"b","description":"d","commands":["b"],"args":[],"source":{"kind":"user"}}]}"#,
        )
        .unwrap();
        assert_eq!(list.len(), 2);

        assert!(parse_user_file("not json").is_err());
        assert!(parse_user_file(r#"{"schema_version":2,"id":"x","commands":["x"]}"#).is_err());
        assert!(parse_user_file(r#"{"id":"bad id!","commands":["x"]}"#).is_err());
        assert!(parse_user_file(r#"{"id":"x","commands":[]}"#).is_err());
        // Unknown members are ignored rather than fatal.
        assert!(parse_user_file(
            r#"{"id":"x","label":"x","description":"d","commands":["x"],"args":[],"source":{"kind":"user"},"future":1}"#
        )
        .is_ok());
    }
    struct EnvGuard {
        name: &'static str,
        value: Option<std::ffi::OsString>,
    }

    impl EnvGuard {
        fn remove(name: &'static str) -> Self {
            let guard = Self {
                name,
                value: std::env::var_os(name),
            };
            std::env::remove_var(name);
            guard
        }

        fn set(name: &'static str, value: &str) -> Self {
            let guard = Self {
                name,
                value: std::env::var_os(name),
            };
            std::env::set_var(name, value);
            guard
        }
    }

    impl Drop for EnvGuard {
        fn drop(&mut self) {
            match &self.value {
                Some(value) => std::env::set_var(self.name, value),
                None => std::env::remove_var(self.name),
            }
        }
    }

    #[test]
    fn custom_acp_config_parses_nested_and_flat_shapes() {
        let nested = serde_json::json!({
            "agent": "custom",
            "custom": { "command": " /bin/echo ", "args": "--x [1]", "name": " Mine " }
        });
        let config = custom_from_value(&nested).unwrap().unwrap();
        assert_eq!(config.command, "/bin/echo");
        assert_eq!(config.args, ["--x", "[1]"]);
        assert_eq!(config.args_text, "--x [1]");
        assert_eq!(config.name, "Mine");

        let array = serde_json::json!({
            "custom": { "command": "/bin/echo", "args": ["a b", "c"], "name": "" }
        });
        let config = custom_from_value(&array).unwrap().unwrap();
        assert_eq!(config.args, ["a b", "c"]);
        assert_eq!(
            AcpConfig::parse_args(&config.args_text),
            ["a b", "c"],
            "array args must round-trip through the form text"
        );
        assert_eq!(config.name, "Custom ACP agent");

        let flat = serde_json::json!({
            "agent": "custom",
            "command": "/bin/echo",
            "args": "one two",
            "name": "Flat"
        });
        let config = custom_from_value(&flat).unwrap().unwrap();
        assert_eq!(config.command, "/bin/echo");
        assert_eq!(config.args, ["one", "two"]);
        assert_eq!(config.name, "Flat");

        assert!(custom_from_value(&serde_json::json!({"agent": "custom"})).is_err());
        assert!(custom_from_value(&serde_json::json!({"custom": {"command": ""}})).is_err());
        assert!(custom_from_value(&serde_json::json!({"custom": {"command": "/x", "args": 5}})).is_err());
        assert!(custom_from_value(&serde_json::json!({"custom": {"command": "/x", "name": 5}})).is_err());
        assert!(custom_from_value(&serde_json::json!({"agent": "opencode"})).unwrap().is_none());
    }

    #[test]
    fn custom_config_writes_preserve_other_acp_json_members() {
        let _guard = home_test_lock();
        let _agent = EnvGuard::remove("EVOBUDDY_ACP_AGENT");
        let temp = scratch("custom-save");
        let root = temp.join(".evobuddy");
        std::fs::create_dir_all(&root).unwrap();
        let path = root.join("acp.json");
        std::fs::write(
            &path,
            r#"{"agent":"opencode","custom":{"command":"/old","args":"x","name":"Old"},"extra":{"keep":1}}"#,
        )
        .unwrap();
        let program = temp.join("fake-agent");
        std::fs::write(&program, "#!/bin/sh\n").unwrap();
        let _home = EnvGuard::set("HOME", temp.to_str().unwrap());

        let entry = save_custom(
            program.to_str().unwrap(),
            r#"["--stdio","-x"]"#,
            "My Agent",
        )
        .unwrap();
        assert_eq!(entry.id(), CUSTOM_ID);
        assert_eq!(entry.label(), "My Agent");
        assert_eq!(entry.args(), ["--stdio", "-x"]);
        assert_eq!(entry.source_label(), "custom");
        assert!(entry.installed());
        assert!(entry.verified());
        save(entry).unwrap();

        let stored: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(stored["agent"], "custom");
        assert_eq!(stored["custom"]["command"], program.to_str().unwrap());
        assert_eq!(stored["custom"]["args"], r#"["--stdio","-x"]"#);
        assert_eq!(stored["custom"]["name"], "My Agent");
        assert_eq!(stored["extra"]["keep"], 1);

        assert_eq!(selected().id(), "custom");
        assert_eq!(find("custom").unwrap().label(), "My Agent");
        assert!(all().iter().any(|entry| entry.id() == "custom"));

        // EVOBUDDY_ACP_AGENT keeps overriding the saved file.
        std::env::set_var("EVOBUDDY_ACP_AGENT", "opencode");
        assert_eq!(selected().id(), "opencode");
        std::env::remove_var("EVOBUDDY_ACP_AGENT");
        assert_eq!(selected().id(), "custom");

        drop(_home);
        let _ = std::fs::remove_dir_all(&temp);
    }

    #[test]
    fn custom_slot_is_installed_only_when_its_executable_file_exists() {
        let _guard = home_test_lock();
        let _agent = EnvGuard::remove("EVOBUDDY_ACP_AGENT");
        let temp = scratch("custom-installed");
        std::fs::create_dir_all(temp.join(".evobuddy")).unwrap();
        let _home = EnvGuard::set("HOME", temp.to_str().unwrap());
        let missing = temp.join("not-yet-there");
        let entry = save_custom(missing.to_str().unwrap(), "", "Missing").unwrap();
        assert!(entry.requires().is_empty());
        assert!(entry.home().is_empty());
        assert!(!entry.installed());
        assert!(!entry.verified());

        std::fs::write(&missing, "#!/bin/sh\n").unwrap();
        assert!(entry.installed());
        assert!(entry.verified());

        drop(_home);
        let _ = std::fs::remove_dir_all(&temp);
    }

    #[test]
    fn corrupt_custom_config_falls_back_without_clearing_acp_json() {
        let _guard = home_test_lock();
        let _agent = EnvGuard::remove("EVOBUDDY_ACP_AGENT");
        let temp = scratch("custom-corrupt");
        std::fs::create_dir_all(temp.join(".evobuddy")).unwrap();
        let path = temp.join(".evobuddy/acp.json");
        let _home = EnvGuard::set("HOME", temp.to_str().unwrap());

        for broken in [
            r#"{"agent":"custom","custom":{"command":123}}"#,
            r#"{"agent":"custom"}"#,
        ] {
            std::fs::write(&path, broken).unwrap();
            assert!(custom_config().is_err(), "{broken} should be rejected");
            assert_eq!(selected().id(), default_entry().id(), "{broken}");
            assert!(find("custom").is_none(), "{broken}");
            assert!(!all().iter().any(|entry| entry.id() == "custom"), "{broken}");
            // Selecting another slot updates "agent" but keeps the failed
            // custom block untouched instead of silently clearing it.
            save(default_entry()).unwrap();
            let stored: serde_json::Value =
                serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
            assert_eq!(stored["agent"], default_entry().id());
            if let Some(custom) = serde_json::from_str::<serde_json::Value>(broken)
                .unwrap()
                .get("custom")
                .cloned()
            {
                assert_eq!(stored["custom"], custom, "{broken}");
            }
            std::env::remove_var("EVOBUDDY_ACP_AGENT");
        }

        let unreadable = "not json at all";
        std::fs::write(&path, unreadable).unwrap();
        assert!(custom_config().is_err());
        assert_eq!(selected().id(), default_entry().id());
        assert!(find("custom").is_none());
        let save_error = save(default_entry()).unwrap_err();
        assert!(
            save_error.contains("refusing to overwrite"),
            "unexpected selection save error: {save_error}"
        );
        let custom_error = save_custom("/bin/sh", "", "Saved").unwrap_err();
        assert!(
            custom_error.contains("refusing to overwrite"),
            "unexpected custom save error: {custom_error}"
        );
        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            unreadable,
            "a failed write must leave acp.json exactly as it was"
        );

        std::fs::write(&path, r#"{"agent":"opencode"}"#).unwrap();
        assert!(custom_config().unwrap().is_none());
        assert!(find("custom").is_none());

        drop(_home);
        let _ = std::fs::remove_dir_all(&temp);
    }
}
