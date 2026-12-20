//! `plugin.json` manifest parsing, validation, and directory discovery.
//!
//! The manifest is the *only* contract an external plugin has with the host
//! besides the stdio NDJSON protocol. Everything here is data; nothing links
//! `eb-api` into the external binary.
//!
//! `engines.evobuddy` accepts a documented semver subset (syntax, comparison,
//! pre-release handling, invalid-input tier-2 fallback): see
//! `docs/design/contribution-registry-checklist.md` §3.1.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

use eb_api::contrib::{LayoutMode, WebAssetBundle, WorkbenchSpec};
use eb_api::registry::{manifest_keys_in, ManifestLayer};
use serde::de::{self, MapAccess, SeqAccess, Visitor};
use serde::Deserialize;
use serde_json::Value;

/// Effective execution tier: declared by the manifest or inferred from shape.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum ExecutionTier {
    Declarative,
    Backend,
}

impl ExecutionTier {
    pub fn as_str(self) -> &'static str {
        match self {
            ExecutionTier::Declarative => "declarative",
            ExecutionTier::Backend => "backend",
        }
    }

    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "declarative" => Some(ExecutionTier::Declarative),
            "backend" => Some(ExecutionTier::Backend),
            _ => None,
        }
    }
}

/// One validated external plugin install.
#[derive(Clone, Debug)]
pub struct Manifest {
    pub id: String,
    pub version: String,
    pub nav_glyph: String,
    pub nav_label: String,
    pub nav_badge: String,
    /// Sorted, deduplicated capability declaration from the manifest. Absent
    /// means the empty set; this is a declaration, never an authorization.
    pub capabilities: Vec<String>,
    /// Effective execution tier (declared, or inferred from the manifest shape).
    pub execution: ExecutionTier,
    pub workbench: Option<Workbench>,
    pub backend: Option<Backend>,
}

#[derive(Clone, Debug)]
pub struct Workbench {
    pub layout_mode: LayoutMode,
    pub allow_chat_drawer: bool,
    /// Canonical path of the declared `web_dir`, guaranteed inside `root`.
    pub web_root: PathBuf,
    pub entry_html: String,
}

#[derive(Clone, Debug)]
pub struct Backend {
    /// Canonical path of the executable, guaranteed inside `root`.
    pub command: PathBuf,
    pub args: Vec<String>,
    /// Only `"on_open"` exists today: the process is spawned lazily.
    pub activation: String,
}

/// A discovered plugin: its canonical root plus the validated manifest.
#[derive(Clone, Debug)]
pub struct Discovered {
    pub root: PathBuf,
    pub manifest: Manifest,
}

/// One manifest refused during discovery. The shared fields the Plugins page
/// renders: where it lives, the id it claimed (when readable), every unknown
/// key path in `$.layer.key` form, and what the author can do about it.
#[derive(Clone, Debug)]
pub struct RejectedManifest {
    pub root: PathBuf,
    pub id: Option<String>,
    pub unknown_keys: Vec<String>,
    pub suggested_action: String,
    pub reason: String,
}

/// Parse and validate one `plugin.json`. `root` is the plugin directory the
/// file was read from; `backend.command` and `workbench.web_dir` must
/// canonicalize to paths inside it — `..` and symlink escapes are refused.
///
/// The four manifest key layers are closed: every unknown key is collected in
/// one pass and rejects the whole manifest, while ordinary validation errors
/// are still reported alongside it rather than masked.
#[allow(dead_code)]
pub fn parse(root: &Path, text: &str) -> Result<Discovered, String> {
    parse_checked(root, text).map_err(|rejection| rejection.reason)
}

/// JSON with duplicate object members refused. Duplicate keys are a hostile
/// input: last-wins parsing would let a manifest hide one value behind another.
struct UniqueJson(Value);

impl<'de> Deserialize<'de> for UniqueJson {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        deserializer.deserialize_any(UniqueJsonVisitor)
    }
}

struct UniqueJsonVisitor;

impl<'de> Visitor<'de> for UniqueJsonVisitor {
    type Value = UniqueJson;

    fn expecting(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("a JSON value without duplicate object keys")
    }

    fn visit_bool<E>(self, value: bool) -> Result<Self::Value, E> {
        Ok(UniqueJson(Value::Bool(value)))
    }

    fn visit_i64<E>(self, value: i64) -> Result<Self::Value, E> {
        Ok(UniqueJson(Value::Number(value.into())))
    }

    fn visit_u64<E>(self, value: u64) -> Result<Self::Value, E> {
        Ok(UniqueJson(Value::Number(value.into())))
    }

    fn visit_f64<E>(self, value: f64) -> Result<Self::Value, E> {
        Ok(UniqueJson(
            serde_json::Number::from_f64(value)
                .map(Value::Number)
                .unwrap_or(Value::Null),
        ))
    }

    fn visit_str<E>(self, value: &str) -> Result<Self::Value, E>
    where
        E: de::Error,
    {
        Ok(UniqueJson(Value::String(value.to_string())))
    }

    fn visit_string<E>(self, value: String) -> Result<Self::Value, E> {
        Ok(UniqueJson(Value::String(value)))
    }

    fn visit_none<E>(self) -> Result<Self::Value, E> {
        Ok(UniqueJson(Value::Null))
    }

    fn visit_unit<E>(self) -> Result<Self::Value, E> {
        Ok(UniqueJson(Value::Null))
    }

    fn visit_seq<A>(self, mut seq: A) -> Result<Self::Value, A::Error>
    where
        A: SeqAccess<'de>,
    {
        let mut items = Vec::new();
        while let Some(item) = seq.next_element::<UniqueJson>()? {
            items.push(item.0);
        }
        Ok(UniqueJson(Value::Array(items)))
    }

    fn visit_map<A>(self, mut map: A) -> Result<Self::Value, A::Error>
    where
        A: MapAccess<'de>,
    {
        let mut object = serde_json::Map::new();
        while let Some(key) = map.next_key::<String>()? {
            if object.contains_key(&key) {
                return Err(de::Error::custom(format!("duplicate key '{key}'")));
            }
            let value = map.next_value::<UniqueJson>()?;
            object.insert(key, value.0);
        }
        Ok(UniqueJson(Value::Object(object)))
    }
}

fn parse_checked(root: &Path, text: &str) -> Result<Discovered, RejectedManifest> {
    let value: Value = serde_json::from_str::<UniqueJson>(text)
        .map(|value| value.0)
        .map_err(|error| reject(root, None, Vec::new(), format!("bad json: {error}"), None))?;
    let report_id = value
        .get("id")
        .and_then(Value::as_str)
        .filter(|id| !id.is_empty())
        .map(str::to_string);
    // Read the version-bound declaration before deciding on unknown keys: the
    // message tier depends on whether a valid lower bound was declared.
    let engines_decl = read_engines(&value);
    let unknown = collect_unknown_keys(&value);

    let mut errors: Vec<String> = Vec::new();

    match value.get("schema_version").and_then(Value::as_u64) {
        Some(1) => {}
        Some(schema) => errors.push(format!("unsupported schema_version {schema}")),
        None => errors.push("missing schema_version".to_string()),
    }

    let id = match value.get("id").and_then(Value::as_str) {
        Some(id) => {
            if !valid_id(id) {
                errors.push(format!("invalid plugin id '{id}'"));
            }
            if reserved_route(id) {
                errors.push(format!("plugin id '{id}' is a reserved route name"));
            }
            Some(id.to_string())
        }
        None => {
            errors.push("missing id".to_string());
            None
        }
    };
    let version = value
        .get("version")
        .and_then(Value::as_str)
        .unwrap_or("0.0.0")
        .to_string();

    let nav = value.get("nav").cloned().unwrap_or(Value::Null);
    let nav_str = |key: &str| {
        nav.get(key)
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string()
    };

    let workbench = match value.get("workbench") {
        Some(wb) if wb.is_object() => {
            let mut parsed = None;
            match wb.get("web_dir").and_then(Value::as_str) {
                None => errors.push("workbench.web_dir is required".to_string()),
                Some(web_dir) => match inside_root(root, web_dir, "workbench.web_dir") {
                    Err(error) => errors.push(error),
                    Ok(web_root) if !web_root.is_dir() => {
                        errors.push(format!("workbench.web_dir '{web_dir}' is not a directory"))
                    }
                    Ok(web_root) => {
                        let entry_html = wb
                            .get("entry_html")
                            .and_then(Value::as_str)
                            .unwrap_or("index.html")
                            .to_string();
                        if entry_html.contains('/')
                            || entry_html.contains('\\')
                            || entry_html.contains("..")
                        {
                            errors.push(format!("invalid entry_html '{entry_html}'"));
                        } else {
                            let layout_mode = match wb.get("layout_mode").and_then(Value::as_str) {
                                Some("split_right") => LayoutMode::SplitRight,
                                _ => LayoutMode::TakeoverMain,
                            };
                            parsed = Some(Workbench {
                                layout_mode,
                                allow_chat_drawer: wb
                                    .get("allow_chat_drawer")
                                    .and_then(Value::as_bool)
                                    .unwrap_or(false),
                                web_root,
                                entry_html,
                            });
                        }
                    }
                },
            }
            parsed
        }
        _ => None,
    };

    let backend = match value.get("backend") {
        Some(be) if be.is_object() => {
            let mut parsed = None;
            match be.get("command").and_then(Value::as_str) {
                None => errors.push("backend.command is required".to_string()),
                Some(command) => match inside_root(root, command, "backend.command") {
                    Err(error) => errors.push(error),
                    Ok(command_path) if !command_path.is_file() => {
                        errors.push(format!("backend.command '{command}' is not a file"))
                    }
                    Ok(command_path) => {
                        let args = be
                            .get("args")
                            .and_then(Value::as_array)
                            .map(|items| {
                                items
                                    .iter()
                                    .filter_map(Value::as_str)
                                    .map(str::to_string)
                                    .collect()
                            })
                            .unwrap_or_default();
                        let activation = be
                            .get("activation")
                            .and_then(Value::as_str)
                            .unwrap_or("on_open")
                            .to_string();
                        parsed = Some(Backend {
                            command: command_path,
                            args,
                            activation,
                        });
                    }
                },
            }
            parsed
        }
        _ => None,
    };

    let mut capabilities: Vec<String> = Vec::new();
    match value.get("capabilities") {
        None => {}
        Some(raw) => match raw.as_array() {
            None => errors.push("capabilities must be an array of strings".to_string()),
            Some(items) => {
                if items.len() > 64 {
                    errors.push(format!(
                        "capabilities declares {} items, exceeding the limit of 64",
                        items.len()
                    ));
                }
                let mut seen: BTreeSet<String> = BTreeSet::new();
                for (index, item) in items.iter().enumerate() {
                    match item.as_str() {
                        None => errors.push(format!("capabilities[{index}] must be a string")),
                        Some(name) => {
                            if !valid_capability(name) {
                                errors.push(format!(
                                    "invalid capability '{name}' (expected dot-separated lowercase identifier, 1-64 chars)"
                                ));
                            }
                            if !seen.insert(name.to_string()) {
                                errors.push(format!("duplicate capability '{name}'"));
                            } else if valid_capability(name) {
                                capabilities.push(name.to_string());
                            }
                        }
                    }
                }
                capabilities.sort();
            }
        },
    }

    let declared_execution = match value.get("execution") {
        None => None,
        Some(raw) => match raw.as_str() {
            Some(value) => match ExecutionTier::parse(value) {
                Some(tier) => Some(tier),
                None => {
                    errors.push(format!(
                        "invalid execution '{value}' (expected \"declarative\" or \"backend\")"
                    ));
                    None
                }
            },
            None => {
                errors.push(
                    "execution must be a string (\"declarative\" or \"backend\")".to_string(),
                );
                None
            }
        },
    };

    let workbench_declared = value.get("workbench").is_some_and(Value::is_object);
    let backend_declared = value.get("backend").is_some_and(Value::is_object);
    if !workbench_declared && !backend_declared {
        errors.push("manifest declares neither workbench nor backend".to_string());
    }
    let execution = match declared_execution {
        Some(ExecutionTier::Declarative) => {
            if backend_declared {
                errors.push(
                    "execution is \"declarative\" but manifest declares a backend".to_string(),
                );
            }
            ExecutionTier::Declarative
        }
        Some(ExecutionTier::Backend) => {
            if !backend_declared {
                errors.push(
                    "execution is \"backend\" but manifest declares no backend".to_string(),
                );
            }
            ExecutionTier::Backend
        }
        None if backend_declared => ExecutionTier::Backend,
        None => ExecutionTier::Declarative,
    };

    if !unknown.is_empty() || !errors.is_empty() {
        let tier = EngineTier::classify(&engines_decl);
        let mut parts = Vec::new();
        let suggested_action = if unknown.is_empty() {
            "修复清单校验错误后重新扫描".to_string()
        } else {
            parts.push(unknown_keys_message(&unknown, &tier));
            tier.suggested_action()
        };
        parts.extend(errors);
        return Err(reject(
            root,
            report_id,
            unknown.iter().map(|key| key.path.clone()).collect(),
            parts.join("; "),
            Some(suggested_action),
        ));
    }

    Ok(Discovered {
        root: root.to_path_buf(),
        manifest: Manifest {
            id: id.expect("validated id"),
            version,
            nav_glyph: nav_str("glyph"),
            nav_label: nav_str("label"),
            nav_badge: nav_str("badge"),
            capabilities,
            execution,
            workbench,
            backend,
        },
    })
}

fn reject(
    root: &Path,
    id: Option<String>,
    unknown_keys: Vec<String>,
    reason: String,
    suggested_action: Option<String>,
) -> RejectedManifest {
    RejectedManifest {
        root: root.to_path_buf(),
        id,
        unknown_keys,
        suggested_action: suggested_action
            .unwrap_or_else(|| "修复清单校验错误后重新扫描".to_string()),
        reason,
    }
}

/// One unknown manifest key, carrying both its path and leaf name so the
/// message can quote the key the author typed.
struct UnknownKey {
    key: String,
    path: String,
}

fn known_keys(layer: ManifestLayer) -> BTreeSet<&'static str> {
    manifest_keys_in(layer).map(|entry| entry.name).collect()
}

fn collect_unknown_keys(value: &Value) -> Vec<UnknownKey> {
    let mut unknown = Vec::new();
    let Some(root) = value.as_object() else {
        return unknown;
    };
    let root_known = known_keys(ManifestLayer::Root);
    for key in root.keys() {
        if !root_known.contains(key.as_str()) {
            unknown.push(UnknownKey {
                path: format!("$.{key}"),
                key: key.clone(),
            });
        }
    }
    for (field, layer) in [
        ("nav", ManifestLayer::Nav),
        ("workbench", ManifestLayer::Workbench),
        ("backend", ManifestLayer::Backend),
    ] {
        let Some(child) = root.get(field).and_then(Value::as_object) else {
            continue;
        };
        let known = known_keys(layer);
        for key in child.keys() {
            if !known.contains(key.as_str()) {
                unknown.push(UnknownKey {
                    path: format!("$.{field}.{key}"),
                    key: key.clone(),
                });
            }
        }
    }
    let engines_field = root
        .iter()
        .find_map(|(name, child)| (name == "engines").then_some(child));
    if let Some(engines) = engines_field.and_then(Value::as_object) {
        for key in engines.keys() {
            if key != "evobuddy" {
                unknown.push(UnknownKey {
                    path: format!("$.engines.{key}"),
                    key: key.clone(),
                });
            }
        }
    }
    unknown.sort_by(|left, right| left.path.cmp(&right.path));
    unknown
}

enum EnginesDecl {
    Absent,
    Invalid,
    Valid {
        raw: String,
        requirement: Requirement,
    },
}

fn read_engines(value: &Value) -> EnginesDecl {
    let Some(engines) = value.get("engines") else {
        return EnginesDecl::Absent;
    };
    if !engines.is_object() {
        return EnginesDecl::Invalid;
    }
    let Some(raw) = engines.get("evobuddy") else {
        return EnginesDecl::Absent;
    };
    let Some(raw) = raw.as_str() else {
        return EnginesDecl::Invalid;
    };
    match Requirement::parse(raw) {
        Some(requirement) => EnginesDecl::Valid {
            raw: raw.to_string(),
            requirement,
        },
        None => EnginesDecl::Invalid,
    }
}

enum EngineTier {
    PreciseLower {
        raw: String,
        lower: Version,
        host: Version,
    },
    Pointer,
    AlreadySatisfied {
        raw: String,
        host: Version,
    },
}

impl EngineTier {
    fn classify(decl: &EnginesDecl) -> Self {
        let host = host_version();
        let EnginesDecl::Valid { raw, requirement } = decl else {
            return EngineTier::Pointer;
        };
        match (requirement.lower_bound(), requirement.matches(host)) {
            (Some(lower), _) if host < lower => EngineTier::PreciseLower {
                raw: raw.clone(),
                lower,
                host,
            },
            // A declared lower bound at or below this host, or a range this
            // host already satisfies, means the unknown key is an author-side
            // registration mistake rather than a request to upgrade the host.
            (Some(_), _) | (None, true) => EngineTier::AlreadySatisfied {
                raw: raw.clone(),
                host,
            },
            _ => EngineTier::Pointer,
        }
    }

    fn suggested_action(&self) -> String {
        match self {
            EngineTier::PreciseLower { lower, .. } => {
                format!("移除未知键，或升级 EvoBuddy 至 ≥ {lower} 后重新扫描")
            }
            EngineTier::Pointer => {
                "查 EvoBuddy#76 登记表 / spec §1 字段表：移除未知键，或升级宿主到该键的 Since 版本后重新扫描"
                    .to_string()
            }
            EngineTier::AlreadySatisfied { .. } => {
                "作者侧错误：该键未在 EvoBuddy#76 登记表登记；请移除该键或完成登记后重新扫描"
                    .to_string()
            }
        }
    }
}

fn unknown_keys_message(unknown: &[UnknownKey], tier: &EngineTier) -> String {
    let listed: Vec<String> = unknown
        .iter()
        .map(|key| format!("unknown key \"{}\" at {}", key.key, key.path))
        .collect();
    let mut message = listed.join("; ");
    match tier {
        EngineTier::PreciseLower { raw, lower, host } => {
            message.push_str(&format!(
                "; this plugin declares engines.evobuddy \"{raw}\", this host is {host} — requires EvoBuddy ≥ {lower}"
            ));
        }
        EngineTier::Pointer => {
            message.push_str(
                "; not in the v1 manifest key set — this plugin may require a newer EvoBuddy (see EvoBuddy#76 registry / spec §1 field table; no version is inferred without a valid engines.evobuddy declaration)",
            );
        }
        EngineTier::AlreadySatisfied { raw, host } => {
            message.push_str(&format!(
                "; declared engines.evobuddy \"{raw}\" is already satisfied by this host {host} — the key is not registered in the v1 manifest key set; author error: register the key in the EvoBuddy#76 registry or check spec §1 field table"
            ));
        }
    }
    message
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
struct Version {
    major: u64,
    minor: u64,
    patch: u64,
    _pre: (),
}

impl Version {
    fn new(major: u64, minor: u64, patch: u64) -> Self {
        Self {
            major,
            minor,
            patch,
            _pre: (),
        }
    }
}

impl std::fmt::Display for Version {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}.{}.{}", self.major, self.minor, self.patch)
    }
}

fn host_version() -> Version {
    parse_version(env!("CARGO_PKG_VERSION")).expect("workspace version is semver")
}

fn parse_version(raw: &str) -> Option<Version> {
    let raw = raw.strip_prefix('v').unwrap_or(raw);
    let raw = raw.split('+').next()?;
    let (core, pre) = match raw.split_once('-') {
        Some((core, pre)) => (core, Some(pre)),
        None => (raw, None),
    };
    if let Some(pre) = pre {
        if pre.is_empty()
            || !pre.split('.').all(|part| {
                !part.is_empty()
                    && part
                        .bytes()
                        .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-')
            })
        {
            return None;
        }
    }
    let mut parts = core.split('.');
    let major = parse_component(parts.next()?)?;
    let minor = parse_component(parts.next()?)?;
    let patch = parse_component(parts.next()?)?;
    if parts.next().is_some() {
        return None;
    }
    Some(Version::new(major, minor, patch))
}

fn parse_component(part: &str) -> Option<u64> {
    if part.is_empty()
        || !part.bytes().all(|byte| byte.is_ascii_digit())
        || (part.len() > 1 && part.starts_with('0'))
    {
        return None;
    }
    part.parse().ok()
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Op {
    Ge,
    Gt,
    Le,
    Lt,
    Eq,
    Caret,
    Tilde,
}

#[derive(Clone, Copy, Debug)]
struct Comparator {
    op: Op,
    version: Version,
}

impl Comparator {
    fn matches(&self, host: Version) -> bool {
        match self.op {
            Op::Ge => host >= self.version,
            Op::Gt => host > self.version,
            Op::Le => host <= self.version,
            Op::Lt => host < self.version,
            Op::Eq => host == self.version,
            Op::Caret => {
                let upper = if self.version.major > 0 {
                    Version::new(self.version.major + 1, 0, 0)
                } else if self.version.minor > 0 {
                    Version::new(0, self.version.minor + 1, 0)
                } else {
                    Version::new(0, 0, self.version.patch + 1)
                };
                host >= self.version && host < upper
            }
            Op::Tilde => {
                let upper = Version::new(self.version.major, self.version.minor + 1, 0);
                host >= self.version && host < upper
            }
        }
    }

    fn lower_bound(&self) -> Option<Version> {
        match self.op {
            Op::Ge | Op::Eq | Op::Caret | Op::Tilde => Some(self.version),
            Op::Gt => Some(Version::new(
                self.version.major,
                self.version.minor,
                self.version.patch + 1,
            )),
            Op::Le | Op::Lt => None,
        }
    }
}

struct Requirement {
    sets: Vec<Vec<Comparator>>,
}

impl Requirement {
    fn parse(raw: &str) -> Option<Self> {
        let raw = raw.trim();
        if raw.is_empty() {
            return None;
        }
        let mut sets = Vec::new();
        for clause in raw.split("||") {
            let clause = clause.trim();
            if clause.is_empty() {
                return None;
            }
            if clause == "*" {
                sets.push(vec![Comparator {
                    op: Op::Ge,
                    version: Version::new(0, 0, 0),
                }]);
                continue;
            }
            let tokens: Vec<&str> = clause
                .split(|c: char| c.is_whitespace() || c == ',')
                .filter(|token| !token.is_empty())
                .collect();
            if tokens.is_empty() {
                return None;
            }
            let mut comparators = Vec::new();
            let mut index = 0;
            while index < tokens.len() {
                let token = tokens[index];
                index += 1;
                let operator = ["<=", ">=", "<", ">", "=", "^", "~"]
                    .into_iter()
                    .find(|operator| token.starts_with(operator));
                let (op, version_text) = if let Some(operator) = operator {
                    let rest = &token[operator.len()..];
                    if rest.is_empty() {
                        if index >= tokens.len() {
                            return None;
                        }
                        let next = tokens[index];
                        index += 1;
                        (operator, next)
                    } else {
                        (operator, rest)
                    }
                } else {
                    ("", token)
                };
                let version = parse_version(version_text)?;
                let op = match op {
                    ">=" => Op::Ge,
                    ">" => Op::Gt,
                    "<=" => Op::Le,
                    "<" => Op::Lt,
                    "=" | "" => Op::Eq,
                    "^" => Op::Caret,
                    "~" => Op::Tilde,
                    _ => return None,
                };
                comparators.push(Comparator { op, version });
            }
            sets.push(comparators);
        }
        Some(Self { sets })
    }

    fn matches(&self, host: Version) -> bool {
        self.sets
            .iter()
            .any(|set| set.iter().all(|comparator| comparator.matches(host)))
    }

    fn lower_bound(&self) -> Option<Version> {
        let mut best: Option<Version> = None;
        for set in &self.sets {
            let mut set_bound: Option<Version> = None;
            for comparator in set {
                let Some(lower) = comparator.lower_bound() else {
                    continue;
                };
                set_bound = Some(match set_bound {
                    Some(current) => current.max(lower),
                    None => lower,
                });
            }
            let Some(set_bound) = set_bound else {
                continue;
            };
            best = Some(match best {
                Some(current) => current.min(set_bound),
                None => set_bound,
            });
        }
        best
    }
}

/// Built-in nav rows dispatch by `unbuilt_route`, and the sidebar matches a
/// manifest id against that string to decide which row a plugin owns. An id
/// that names a built-in route would let a plugin claim — and hide — a
/// built-in row, so those ids are refused.
const RESERVED_ROUTES: [&str; 4] = ["Assistant", "Scheduled", "Library", "Plugins"];

fn reserved_route(id: &str) -> bool {
    RESERVED_ROUTES
        .iter()
        .any(|route| route.eq_ignore_ascii_case(id))
}

fn valid_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 64
        && id
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
        && id.chars().next().is_some_and(|c| c.is_ascii_alphanumeric())
}

/// Capability identifier grammar from Spec#2 §6.2:
/// `^[a-z][a-z0-9-]*(\.[a-z][a-z0-9-]*)+$`, 1-64 characters.
pub(crate) fn valid_capability(name: &str) -> bool {
    if name.is_empty() || name.len() > 64 {
        return false;
    }
    let mut segments = name.split('.');
    let mut count = 0;
    for segment in &mut segments {
        count += 1;
        let bytes = segment.as_bytes();
        if bytes.is_empty()
            || !bytes[0].is_ascii_lowercase()
            || !bytes
                .iter()
                .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || *byte == b'-')
        {
            return false;
        }
    }
    count >= 2
}

/// Resolve `rel` inside `root` and prove the canonical result stays inside
/// the canonical root. Rejects `..` outright, then canonicalizes so a
/// symlink cannot smuggle the path outside either.
fn inside_root(root: &Path, rel: &str, what: &str) -> Result<PathBuf, String> {
    if rel.is_empty() || Path::new(rel).is_absolute() {
        return Err(format!(
            "{what} must be a relative path inside the plugin root"
        ));
    }
    let candidate = root.join(rel);
    let root_canon = root
        .canonicalize()
        .map_err(|e| format!("plugin root cannot be canonicalized: {e}"))?;
    let canon = candidate
        .canonicalize()
        .map_err(|e| format!("{what} '{rel}' cannot be canonicalized: {e}"))?;
    if !canon.starts_with(&root_canon) {
        return Err(format!("{what} '{rel}' escapes the plugin root"));
    }
    Ok(canon)
}

/// Build the host-facing workbench declaration for a discovered plugin.
pub fn workbench_spec(discovered: &Discovered) -> Option<WorkbenchSpec> {
    let wb = discovered.manifest.workbench.as_ref()?;
    Some(WorkbenchSpec {
        id: discovered.manifest.id.clone(),
        nav_glyph: discovered.manifest.nav_glyph.clone(),
        nav_label: discovered.manifest.nav_label.clone(),
        nav_badge: discovered.manifest.nav_badge.clone(),
        layout_mode: wb.layout_mode,
        allow_chat_drawer: wb.allow_chat_drawer,
        assets: WebAssetBundle::Directory {
            root_dir: wb.web_root.clone(),
            entry_html: wb.entry_html.clone(),
        },
    })
}

/// The result of one discovery pass: accepted manifests plus the rejected
/// ones that must stay visible without entering the runtime registry.
#[derive(Clone, Debug, Default)]
pub(crate) struct Discovery {
    pub(crate) accepted: Vec<Discovered>,
    pub(crate) rejected: Vec<RejectedManifest>,
}

/// Scan the standard install dir plus (debug builds only) the developer
/// override dirs. Each entry of `EVOBUDDY_PLUGIN_DIRS` may be a plugin root
/// itself (contains `plugin.json`) or a container of plugin roots.
#[allow(dead_code)]
pub fn discover() -> Vec<Discovered> {
    discover_all().accepted
}

pub(crate) fn discover_all() -> Discovery {
    let mut roots: Vec<PathBuf> = Vec::new();
    if let Some(home) = std::env::var_os("HOME") {
        roots.push(PathBuf::from(home).join(".evobuddy").join("plugins"));
    }
    // Development mounts are a debug-only feature: in release builds an
    // env-var-controlled plugin directory would be a privilege-escalation
    // surface, so it is not honoured there at all.
    #[cfg(debug_assertions)]
    if let Some(dirs) = std::env::var_os("EVOBUDDY_PLUGIN_DIRS") {
        roots.extend(std::env::split_paths(&dirs));
    }
    scan_roots(&roots)
}

pub(crate) fn scan_roots(roots: &[PathBuf]) -> Discovery {
    let mut discovery = Discovery::default();
    let mut seen: std::collections::HashSet<String> = std::collections::HashSet::new();
    for base in roots {
        // A listed directory is either a plugin root itself or a container of
        // plugin roots, so consider both readings.
        let mut dirs: Vec<PathBuf> = Vec::new();
        if base.join("plugin.json").is_file() {
            dirs.push(base.clone());
        }
        if let Ok(entries) = std::fs::read_dir(base) {
            dirs.extend(entries.flatten().map(|e| e.path()));
        }
        for dir in dirs {
            if !dir.is_dir() {
                continue;
            }
            // A directory may itself be a plugin root.
            let candidates = if dir.join("plugin.json").is_file() {
                vec![dir.clone()]
            } else {
                match std::fs::read_dir(&dir) {
                    Ok(inner) => inner
                        .flatten()
                        .map(|e| e.path())
                        .filter(|p| p.is_dir() && p.join("plugin.json").is_file())
                        .collect(),
                    Err(_) => Vec::new(),
                }
            };
            for candidate in candidates {
                let manifest_path = candidate.join("plugin.json");
                let Ok(text) = std::fs::read_to_string(&manifest_path) else {
                    continue;
                };
                match parse_checked(&candidate, &text) {
                    Ok(discovered) => {
                        if seen.insert(discovered.manifest.id.clone()) {
                            discovery.accepted.push(discovered);
                        } else {
                            eprintln!(
                                "[evobuddy] ext plugin '{}' declared twice; keeping the first",
                                discovered.manifest.id
                            );
                        }
                    }
                    Err(rejection) => {
                        log_rejection(&rejection);
                        discovery.rejected.push(rejection);
                    }
                }
            }
        }
    }
    discovery
}

fn log_rejection(rejection: &RejectedManifest) {
    let line = serde_json::json!({
        "event": "plugin_manifest_rejected",
        "root": rejection.root.display().to_string(),
        "id": rejection.id,
        "unknown_keys": rejection.unknown_keys,
        "host_version": env!("CARGO_PKG_VERSION"),
        "suggested_action": rejection.suggested_action,
        "reason": rejection.reason,
    });
    eprintln!("{line}");
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A scratch plugin root under the temp dir; unique per call so parallel
    /// tests never collide. Left behind on purpose (temp dirs are reaped by
    /// the OS).
    fn scratch_root(tag: &str) -> PathBuf {
        let root =
            std::env::temp_dir().join(format!("eb-ext-loader-test-{}-{}", std::process::id(), tag));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join("web")).unwrap();
        std::fs::create_dir_all(root.join("backend")).unwrap();
        std::fs::write(root.join("web").join("index.html"), "ok").unwrap();
        std::fs::write(root.join("backend").join("plugin.sh"), "#!/bin/sh\n").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mut perms = std::fs::metadata(root.join("backend").join("plugin.sh"))
                .unwrap()
                .permissions();
            perms.set_mode(0o755);
            std::fs::set_permissions(root.join("backend").join("plugin.sh"), perms).unwrap();
        }
        root
    }

    const VALID: &str = r#"{
        "schema_version": 1,
        "id": "demo-plugin",
        "version": "1.2.3",
        "nav": {"glyph": "D", "label": "Demo", "badge": "2"},
        "workbench": {"web_dir": "web", "entry_html": "index.html"},
        "backend": {"command": "backend/plugin.sh", "args": ["--serve"], "activation": "on_open"}
    }"#;

    #[test]
    fn valid_manifest_parses() {
        let root = scratch_root("valid");
        let found = parse(&root, VALID).unwrap();
        assert_eq!(found.manifest.id, "demo-plugin");
        assert_eq!(found.manifest.version, "1.2.3");
        let wb = found.manifest.workbench.as_ref().unwrap();
        assert!(wb.web_root.is_dir());
        assert!(found.manifest.backend.as_ref().unwrap().command.is_file());
        let spec = workbench_spec(&found).unwrap();
        assert_eq!(spec.id, "demo-plugin");
        assert_eq!(spec.nav_label, "Demo");
    }

    #[test]
    fn mount_accepts_root_and_container() {
        let base = scratch_root("mount-styles");
        let container = base.join("packs");
        let root = container.join("demo-plugin");
        std::fs::create_dir_all(root.join("web")).unwrap();
        std::fs::create_dir_all(root.join("backend")).unwrap();
        std::fs::write(root.join("web").join("index.html"), "ok").unwrap();
        std::fs::write(root.join("backend").join("plugin.sh"), "#!/bin/sh\n").unwrap();
        std::fs::write(root.join("plugin.json"), VALID).unwrap();

        std::env::set_var("EVOBUDDY_PLUGIN_DIRS", &container);
        let via_container: Vec<String> = discover().into_iter().map(|d| d.manifest.id).collect();
        std::env::set_var("EVOBUDDY_PLUGIN_DIRS", &root);
        let via_root: Vec<String> = discover().into_iter().map(|d| d.manifest.id).collect();
        std::env::remove_var("EVOBUDDY_PLUGIN_DIRS");
        let claims = |ids: &[String]| ids.iter().any(|id| id == "demo-plugin");
        #[cfg(debug_assertions)]
        {
            assert!(
                claims(&via_container),
                "a container dir must yield its plugins"
            );
            assert!(
                claims(&via_root),
                "doc comment promises a plugin root may be listed directly"
            );
        }
        // The same variable is a privilege-escalation surface once the binary is
        // shipped, so the release build has to ignore it rather than half-read it.
        #[cfg(not(debug_assertions))]
        {
            assert!(
                !claims(&via_container) && !claims(&via_root),
                "release builds must not honour EVOBUDDY_PLUGIN_DIRS"
            );
        }
    }

    #[test]
    fn a_reserved_route_id_is_rejected() {
        let root = scratch_root("reserved");
        for route in ["Plugins", "plugins", "LIBRARY", "Assistant", "Scheduled"] {
            let manifest =
                VALID.replace("\"id\": \"demo-plugin\"", &format!("\"id\": \"{route}\""));
            let error = parse(&root, &manifest)
                .err()
                .unwrap_or_else(|| panic!("{route} claimed a built-in row"));
            assert!(error.contains("reserved route"), "{route}: {error}");
        }
        let manifest = VALID.replace("\"id\": \"demo-plugin\"", "\"id\": \"Plugins2\"");
        parse(&root, &manifest).expect("a route-like id is still usable");
    }

    #[test]
    fn dotdot_escape_is_rejected() {
        let root = scratch_root("escape");
        let outside = root.parent().unwrap().join("outside-target");
        std::fs::create_dir_all(&outside).unwrap();
        let manifest = VALID.replace("\"web_dir\": \"web\"", "\"web_dir\": \"../outside-target\"");
        let error = parse(&root, &manifest).unwrap_err();
        assert!(
            error.contains("escapes") || error.contains("outside"),
            "{error}"
        );
    }

    #[test]
    fn symlink_escape_is_rejected() {
        let root = scratch_root("symlink");
        let outside = std::env::temp_dir().join(format!("eb-ext-outside-{}", std::process::id()));
        std::fs::create_dir_all(&outside).unwrap();
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(&outside, root.join("web").join("link")).unwrap();
            let manifest = VALID.replace("\"web_dir\": \"web\"", "\"web_dir\": \"web/link\"");
            let error = parse(&root, &manifest).unwrap_err();
            assert!(error.contains("escapes"), "{error}");
        }
    }

    #[test]
    fn bad_inputs_are_rejected() {
        let root = scratch_root("bad");
        assert!(parse(&root, "not json").is_err());
        assert!(parse(&root, r#"{"schema_version": 2, "id": "x"}"#).is_err());
        assert!(parse(&root, r#"{"schema_version": 1, "id": "bad id!"}"#).is_err());
        assert!(parse(
            &root,
            r#"{"schema_version": 1, "id": "x", "workbench": {"web_dir": "web"}}"#
        )
        .is_ok()); // workbench-only is legal
        assert!(parse(&root, r#"{"schema_version": 1, "id": "x"}"#).is_err());
        // A nested entry_html path is refused even when the rest is valid.
        assert!(parse(
            &root,
            r#"{"schema_version": 1, "id": "x", "workbench": {"web_dir": "web", "entry_html": "a/b.html"}}"#
        )
        .is_err());
    }

    fn rejected(root: &Path, manifest: &str) -> RejectedManifest {
        parse_checked(root, manifest).expect_err("manifest must be rejected")
    }

    fn with_after_version(manifest: &str, extra: &str) -> String {
        manifest.replace(
            "\"version\": \"1.2.3\",",
            &format!("\"version\": \"1.2.3\", {extra}"),
        )
    }

    #[test]
    fn f1_unknown_root_key_rejects_and_reports_path() {
        let root = scratch_root("f1");
        let manifest = with_after_version(VALID, "\"future_key\": true,");
        let rejection = rejected(&root, &manifest);
        assert_eq!(rejection.root, root);
        assert_eq!(rejection.id.as_deref(), Some("demo-plugin"));
        assert_eq!(rejection.unknown_keys, vec!["$.future_key".to_string()]);
        assert!(
            rejection
                .reason
                .contains("unknown key \"future_key\" at $.future_key"),
            "{}",
            rejection.reason
        );
        assert!(parse(&root, &manifest).is_err());
    }

    #[test]
    fn f2_unknown_workbench_key_reports_workbench_path() {
        let root = scratch_root("f2");
        let manifest = VALID.replace(
            "\"web_dir\": \"web\",",
            "\"web_dir\": \"web\", \"future_wb\": true,",
        );
        let rejection = rejected(&root, &manifest);
        assert_eq!(
            rejection.unknown_keys,
            vec!["$.workbench.future_wb".to_string()]
        );
        assert!(
            rejection
                .reason
                .contains("unknown key \"future_wb\" at $.workbench.future_wb"),
            "{}",
            rejection.reason
        );
        assert!(!rejection.reason.contains("at $.future_wb"));
    }

    #[test]
    fn f3_multiple_unknown_keys_including_nav_case_variant_reported_at_once() {
        let root = scratch_root("f3");
        let manifest = with_after_version(
            VALID,
            "\"future_key\": true, \"Nav\": {\"glyph\": \"x\"},",
        )
        .replace(
            "\"web_dir\": \"web\",",
            "\"web_dir\": \"web\", \"unknown_wb_key\": true,",
        );
        let rejection = rejected(&root, &manifest);
        assert_eq!(
            rejection.unknown_keys,
            vec![
                "$.Nav".to_string(),
                "$.future_key".to_string(),
                "$.workbench.unknown_wb_key".to_string(),
            ]
        );
        for path in ["$.Nav", "$.future_key", "$.workbench.unknown_wb_key"] {
            assert!(
                rejection.reason.contains(&format!("at {path}")),
                "missing {path} in {}",
                rejection.reason
            );
        }
    }

    #[test]
    fn f4_tier1_valid_lower_bound_gives_precise_requires_message() {
        let root = scratch_root("f4-tier1");
        let host = env!("CARGO_PKG_VERSION");
        let manifest = with_after_version(
            VALID,
            "\"future_key\": true, \"engines\": {\"evobuddy\": \">=99.0.0\"},",
        );
        let rejection = rejected(&root, &manifest);
        assert!(
            rejection.reason.contains("requires EvoBuddy ≥ 99.0.0"),
            "{}",
            rejection.reason
        );
        assert!(
            rejection.reason.contains("\">=99.0.0\""),
            "{}",
            rejection.reason
        );
        assert!(rejection.reason.contains(host), "{}", rejection.reason);
        assert!(
            rejection.suggested_action.contains("≥ 99.0.0"),
            "{}",
            rejection.suggested_action
        );
        assert!(
            rejection.suggested_action.contains("升级"),
            "{}",
            rejection.suggested_action
        );
    }

    #[test]
    fn f4_tier2_missing_or_invalid_engines_gives_pointer_without_version() {
        let root = scratch_root("f4-tier2");
        for extra in [
            "\"future_key\": true,",
            "\"future_key\": true, \"engines\": \"oops\",",
            "\"future_key\": true, \"engines\": {\"evobuddy\": \"not a range\"},",
            "\"future_key\": true, \"engines\": {\"evobuddy\": 7},",
        ] {
            let manifest = with_after_version(VALID, extra);
            let rejection = rejected(&root, &manifest);
            assert_eq!(rejection.unknown_keys, vec!["$.future_key".to_string()]);
            assert!(
                rejection.reason.contains("EvoBuddy#76") && rejection.reason.contains("spec §1"),
                "{extra}: {}",
                rejection.reason
            );
            assert!(
                !rejection.reason.contains("requires EvoBuddy ≥"),
                "{extra}: {}",
                rejection.reason
            );
            assert!(
                !rejection.reason.contains("already satisfied"),
                "{extra}: {}",
                rejection.reason
            );
            assert!(
                rejection.suggested_action.contains("EvoBuddy#76")
                    && rejection.suggested_action.contains("spec §1"),
                "{extra}: {}",
                rejection.suggested_action
            );
        }
    }

    #[test]
    fn f4_tier3_satisfied_declaration_reports_author_error() {
        let root = scratch_root("f4-tier3");
        let host = env!("CARGO_PKG_VERSION");
        let manifest = with_after_version(
            VALID,
            "\"future_key\": true, \"engines\": {\"evobuddy\": \">=0.7.40\"},",
        );
        let rejection = rejected(&root, &manifest);
        assert!(
            rejection.reason.contains("already satisfied"),
            "{}",
            rejection.reason
        );
        assert!(rejection.reason.contains(host), "{}", rejection.reason);
        assert!(
            rejection.reason.contains("author error") && rejection.reason.contains("EvoBuddy#76"),
            "{}",
            rejection.reason
        );
        assert!(
            !rejection.reason.contains("requires EvoBuddy ≥"),
            "{}",
            rejection.reason
        );
        assert!(
            rejection.suggested_action.contains("作者侧错误")
                && rejection.suggested_action.contains("EvoBuddy#76"),
            "{}",
            rejection.suggested_action
        );
        assert!(
            !rejection.suggested_action.contains("升级 EvoBuddy"),
            "{}",
            rejection.suggested_action
        );

        let old_range = with_after_version(
            VALID,
            "\"future_key\": true, \"engines\": {\"evobuddy\": \"^0.6.0\"},",
        );
        let rejection = rejected(&root, &old_range);
        assert!(
            rejection.reason.contains("already satisfied"),
            "{}",
            rejection.reason
        );
        let upper_only = with_after_version(
            VALID,
            "\"future_key\": true, \"engines\": {\"evobuddy\": \"<=0.6.0\"},",
        );
        let rejection = rejected(&root, &upper_only);
        assert!(
            rejection.reason.contains("EvoBuddy#76"),
            "{}",
            rejection.reason
        );
        assert!(
            !rejection.reason.contains("requires EvoBuddy ≥"),
            "{}",
            rejection.reason
        );
    }

    #[test]
    fn engines_unknown_subkey_is_reported_as_a_path() {
        let root = scratch_root("engines-subkey");
        let manifest = with_after_version(
            VALID,
            "\"engines\": {\"evobuddy\": \">=0.7.40\", \"future\": true},",
        );
        let rejection = rejected(&root, &manifest);
        assert_eq!(rejection.unknown_keys, vec!["$.engines.future".to_string()]);
        assert!(
            rejection.reason.contains("at $.engines.future"),
            "{}",
            rejection.reason
        );
        assert!(
            rejection.reason.contains("already satisfied"),
            "{}",
            rejection.reason
        );

        let only_subkey = with_after_version(VALID, "\"engines\": {\"future\": true},");
        let rejection = rejected(&root, &only_subkey);
        assert_eq!(rejection.unknown_keys, vec!["$.engines.future".to_string()]);
        assert!(
            rejection.reason.contains("EvoBuddy#76"),
            "{}",
            rejection.reason
        );
        assert!(
            !rejection.reason.contains("requires EvoBuddy ≥"),
            "{}",
            rejection.reason
        );
    }

    #[test]
    fn f5_unknown_key_and_path_escape_are_both_reported() {
        let root = scratch_root("f5");
        let outside = root
            .parent()
            .unwrap()
            .join(format!("outside-f5-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&outside);
        std::fs::create_dir_all(&outside).unwrap();
        std::fs::write(outside.join("evil.sh"), "#!/bin/sh\n").unwrap();
        let rel = format!(
            "../{}/evil.sh",
            outside.file_name().unwrap().to_string_lossy()
        );
        let manifest = with_after_version(VALID, "\"future_key\": true,").replace(
            "\"command\": \"backend/plugin.sh\"",
            &format!("\"command\": \"{rel}\""),
        );
        let rejection = rejected(&root, &manifest);
        assert_eq!(rejection.unknown_keys, vec!["$.future_key".to_string()]);
        assert!(
            rejection
                .reason
                .contains("unknown key \"future_key\" at $.future_key"),
            "{}",
            rejection.reason
        );
        assert!(rejection.reason.contains("escapes"), "{}", rejection.reason);
    }

    #[test]
    fn unknown_key_and_bad_schema_version_are_both_reported() {
        let root = scratch_root("unknown-bad-schema");
        let manifest = with_after_version(VALID, "\"future_key\": true,")
            .replace("\"schema_version\": 1,", "\"schema_version\": 2,");
        let rejection = rejected(&root, &manifest);
        assert_eq!(rejection.unknown_keys, vec!["$.future_key".to_string()]);
        assert!(
            rejection.reason.contains("unsupported schema_version 2"),
            "{}",
            rejection.reason
        );
        assert!(
            rejection.reason.contains("at $.future_key"),
            "{}",
            rejection.reason
        );
    }

    #[test]
    fn duplicate_json_members_are_rejected() {
        let root = scratch_root("duplicate-key");
        let manifest = VALID.replace(
            "\"version\": \"1.2.3\",",
            "\"version\": \"1.2.3\", \"version\": \"9.9.9\",",
        );
        let rejection = rejected(&root, &manifest);
        assert!(
            rejection.reason.contains("bad json"),
            "{}",
            rejection.reason
        );
        assert!(
            rejection.reason.contains("duplicate key 'version'"),
            "{}",
            rejection.reason
        );
        assert!(rejection.unknown_keys.is_empty());
    }

    #[test]
    fn f6_rejected_manifest_does_not_compete_for_same_id() {
        let bad_root = scratch_root("f6-bad");
        let good_root = scratch_root("f6-good");
        let bad = with_after_version(VALID, "\"future_key\": true,")
            .replace("\"id\": \"demo-plugin\"", "\"id\": \"contested\"");
        let good = VALID.replace("\"id\": \"demo-plugin\"", "\"id\": \"contested\"");
        std::fs::write(bad_root.join("plugin.json"), &bad).unwrap();
        std::fs::write(good_root.join("plugin.json"), &good).unwrap();
        let discovery = scan_roots(&[bad_root.clone(), good_root.clone()]);
        assert_eq!(
            discovery.accepted.len(),
            1,
            "only the valid manifest registers"
        );
        assert_eq!(discovery.accepted[0].root, good_root);
        assert_eq!(discovery.accepted[0].manifest.id, "contested");
        assert_eq!(discovery.rejected.len(), 1);
        assert_eq!(discovery.rejected[0].root, bad_root);
        assert_eq!(discovery.rejected[0].id.as_deref(), Some("contested"));
        assert_eq!(
            discovery.rejected[0].unknown_keys,
            vec!["$.future_key".to_string()]
        );
        assert!(parse(&good_root, &good).is_ok());
        assert!(parse(&bad_root, &bad).is_err());
    }

    #[test]
    fn f7_rescan_revalidates_without_caching_rejected() {
        let root = scratch_root("f7");
        let bad = with_after_version(VALID, "\"future_key\": true,");
        std::fs::write(root.join("plugin.json"), &bad).unwrap();
        let first = scan_roots(&[root.clone()]);
        assert!(first.accepted.is_empty());
        assert_eq!(first.rejected.len(), 1);

        std::fs::write(root.join("plugin.json"), VALID).unwrap();
        let second = scan_roots(&[root.clone()]);
        assert_eq!(second.accepted.len(), 1);
        assert_eq!(second.accepted[0].manifest.id, "demo-plugin");
        assert!(second.rejected.is_empty());
    }

    #[test]
    fn f8_unknown_keys_in_nav_and_backend_report_layer_paths() {
        let root = scratch_root("f8");
        let manifest = VALID
            .replace(
                "\"nav\": {\"glyph\": \"D\",",
                "\"nav\": {\"glyph\": \"D\", \"future_nav\": true,",
            )
            .replace(
                "\"activation\": \"on_open\"",
                "\"activation\": \"on_open\", \"future_backend\": 1",
            );
        let rejection = rejected(&root, &manifest);
        assert_eq!(
            rejection.unknown_keys,
            vec![
                "$.backend.future_backend".to_string(),
                "$.nav.future_nav".to_string(),
            ]
        );
        assert!(
            rejection.reason.contains("at $.nav.future_nav"),
            "{}",
            rejection.reason
        );
        assert!(
            rejection.reason.contains("at $.backend.future_backend"),
            "{}",
            rejection.reason
        );
    }

    #[test]
    fn b1_baseline_fixtures_still_parse() {
        let fixtures = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures");
        let fixture_root = fixtures.join("ext-fixture");
        let fixture = parse(
            &fixture_root,
            &std::fs::read_to_string(fixture_root.join("plugin.json")).unwrap(),
        )
        .unwrap();
        assert_eq!(fixture.manifest.id, "fixture-plugin");
        assert_eq!(fixture.manifest.version, "0.1.0");
        assert_eq!(fixture.manifest.nav_label, "Fixture");
        assert_eq!(
            fixture.manifest.workbench.as_ref().unwrap().entry_html,
            "index.html"
        );
        assert_eq!(
            fixture.manifest.backend.as_ref().unwrap().activation,
            "on_open"
        );

        let degraded_root = fixtures.join("ext-degraded");
        let degraded = parse(
            &degraded_root,
            &std::fs::read_to_string(degraded_root.join("plugin.json")).unwrap(),
        )
        .unwrap();
        assert_eq!(degraded.manifest.id, "degraded-plugin");
        assert!(degraded.manifest.workbench.is_some());
        assert!(degraded.manifest.backend.is_some());
    }

    #[test]
    fn b2_workbench_only_and_backend_only_manifests_are_accepted() {
        let root = scratch_root("b2");
        let wb_only = parse(
            &root,
            r#"{"schema_version": 1, "id": "wb-only", "workbench": {"web_dir": "web"}}"#,
        )
        .unwrap();
        assert!(wb_only.manifest.workbench.is_some());
        assert!(wb_only.manifest.backend.is_none());
        let be_only = parse(
            &root,
            r#"{"schema_version": 1, "id": "be-only", "backend": {"command": "backend/plugin.sh"}}"#,
        )
        .unwrap();
        assert!(be_only.manifest.workbench.is_none());
        assert!(be_only.manifest.backend.is_some());
    }

    #[test]
    fn b3_minimal_manifest_defaults_are_unchanged() {
        let root = scratch_root("b3");
        let minimal = parse(
            &root,
            r#"{"schema_version": 1, "id": "minimal-backend", "backend": {"command": "backend/plugin.sh"}}"#,
        )
        .unwrap();
        assert_eq!(minimal.manifest.version, "0.0.0");
        assert_eq!(minimal.manifest.nav_glyph, "");
        assert_eq!(minimal.manifest.nav_label, "");
        assert_eq!(minimal.manifest.nav_badge, "");
        assert!(minimal.manifest.workbench.is_none());
        let backend = minimal.manifest.backend.as_ref().unwrap();
        assert!(backend.args.is_empty());
        assert_eq!(backend.activation, "on_open");

        let wb_min = parse(
            &root,
            r#"{"schema_version": 1, "id": "minimal-workbench", "workbench": {"web_dir": "web"}}"#,
        )
        .unwrap();
        let wb = wb_min.manifest.workbench.as_ref().unwrap();
        assert_eq!(wb.entry_html, "index.html");
        assert_eq!(wb.layout_mode, LayoutMode::TakeoverMain);
        assert!(!wb.allow_chat_drawer);
    }

    #[test]
    fn b4_unknown_layout_mode_still_falls_back_to_takeover_main() {
        let root = scratch_root("b4");
        let parsed = parse(
            &root,
            r#"{"schema_version": 1, "id": "wb-lenient", "workbench": {"web_dir": "web", "layout_mode": "unknown_mode"}}"#,
        )
        .unwrap();
        assert_eq!(
            parsed.manifest.workbench.unwrap().layout_mode,
            LayoutMode::TakeoverMain
        );
    }

    #[test]
    fn b5_uppercase_nav_is_rejected_not_ignored() {
        let root = scratch_root("b5");
        let manifest = VALID.replace("\"nav\":", "\"NAV\":");
        let rejection = rejected(&root, &manifest);
        assert_eq!(rejection.unknown_keys, vec!["$.NAV".to_string()]);
        assert!(
            rejection.reason.contains("at $.NAV"),
            "{}",
            rejection.reason
        );
    }

    #[test]
    fn semver_requirement_parsing_handles_ranges_and_lower_bounds() {
        let host = host_version();
        for range in [
            ">=0.7.40",
            ">= 0.7.40",
            "^0.7.40",
            "~0.7.40",
            "*",
            ">=0.7.40 <0.8.0",
        ] {
            let requirement = Requirement::parse(range).unwrap_or_else(|| panic!("{range}"));
            assert!(requirement.matches(host), "{range}");
        }
        assert!(!Requirement::parse(">=99.0.0").unwrap().matches(host));
        assert_eq!(
            Requirement::parse(">99.0.0").unwrap().lower_bound(),
            Some(Version::new(99, 0, 1))
        );
        assert_eq!(
            Requirement::parse(">=0.8.0 || >=0.9.0")
                .unwrap()
                .lower_bound(),
            Some(Version::new(0, 8, 0))
        );
        assert_eq!(
            Requirement::parse(">=0.8.0 || <0.6.0")
                .unwrap()
                .lower_bound(),
            Some(Version::new(0, 8, 0))
        );
        assert!(Requirement::parse("<=0.6.0")
            .unwrap()
            .lower_bound()
            .is_none());
        for bad in [
            "",
            " ",
            "not-a-range",
            ">=0.7",
            ">=01.2.3",
            ">=0.7.0 ||",
            "^",
            ">=0.7.0 <",
        ] {
            assert!(Requirement::parse(bad).is_none(), "accepted {bad}");
        }
    }

    #[test]
    fn documented_semver_subset_matches_parser() {
        // Version syntax documented in checklist §3.1.
        for good in [
            "1.2.3",
            "v1.2.3",
            "1.2.3-alpha",
            "1.2.3-rc.1",
            "1.2.3-01",
            "1.2.3-a-b",
            "1.2.3+build.5",
            "1.2.3-rc.1+build",
            "1.2.3+bad!",
        ] {
            assert_eq!(
                parse_version(good).map(|v| (v.major, v.minor, v.patch)),
                Some((1, 2, 3)),
                "version {good}"
            );
        }
        for bad in [
            "vv1.2.3",
            "1.2",
            "1.2.3.4",
            "01.2.3",
            "1.02.3",
            "1.2.03",
            "1.2.x",
            "1.2.3-",
            "1.2.3-a..b",
            "1.2.3-a_b",
            "1.2.3-α",
            "1.2.18446744073709551616",
            "+1.2.3",
        ] {
            assert!(parse_version(bad).is_none(), "accepted version {bad}");
        }

        // Pre-release and build metadata are ignored in ordering.
        assert_eq!(parse_version("1.2.3-alpha"), parse_version("1.2.3"));
        assert_eq!(parse_version("1.2.3+build"), parse_version("1.2.3"));
        let host = Version::new(0, 7, 42);
        assert!(Requirement::parse(">=0.7.42-beta").unwrap().matches(host));
        assert!(Requirement::parse("<=0.7.42-alpha").unwrap().matches(host));
        assert!(Requirement::parse("=0.7.42+meta").unwrap().matches(host));
        assert!(Requirement::parse("=0.7.42-rc.1").unwrap().matches(host));
        assert!(!Requirement::parse(">0.7.42-alpha").unwrap().matches(host));

        // Operators and ranges documented in §3.1.
        for good in [
            ">=0.7.40",
            ">= 0.7.40",
            " <=0.7.42 ",
            "=0.7.42",
            "0.7.42",
            "^0.7.40",
            "~0.7.40",
            "*",
            ">=0.7.0 <0.8.0",
            ">=0.7.0, <0.8.0",
            ">=0.7.0,<0.8.0",
            ">=0.8.0 || >=0.7.42",
            ">=0.7.0,",
        ] {
            let requirement = Requirement::parse(good).unwrap_or_else(|| panic!("{good}"));
            assert!(requirement.matches(host), "{good}");
        }
        for bad in [
            "<0.7.42",
            ">0.7.42",
            "^0.8.0",
            "~0.6.0",
            ">=0.7.43",
            ">=0.8.0 || <0.7.0",
        ] {
            let requirement = Requirement::parse(bad).unwrap_or_else(|| panic!("{bad}"));
            assert!(!requirement.matches(host), "{bad}");
        }

        // Caret rules for major > 0, 0.minor > 0, and 0.0.patch.
        assert!(Requirement::parse("^1.2.3").unwrap().matches(Version::new(1, 9, 0)));
        assert!(!Requirement::parse("^1.2.3").unwrap().matches(Version::new(2, 0, 0)));
        assert!(Requirement::parse("^0.7.40").unwrap().matches(Version::new(0, 7, 99)));
        assert!(!Requirement::parse("^0.7.40").unwrap().matches(Version::new(0, 8, 0)));
        assert!(Requirement::parse("^0.0.3").unwrap().matches(Version::new(0, 0, 3)));
        assert!(!Requirement::parse("^0.0.3").unwrap().matches(Version::new(0, 0, 4)));
        // Tilde locks major.minor.
        assert!(Requirement::parse("~0.7.0").unwrap().matches(host));
        assert!(!Requirement::parse("~0.7.42").unwrap().matches(Version::new(0, 8, 0)));
        // Star covers every valid host including 0.0.0.
        assert!(Requirement::parse("*").unwrap().matches(Version::new(0, 0, 0)));

        for bad in [
            "",
            " ",
            "not-a-range",
            ">=0.7",
            ">=01.2.3",
            ">=0.7.0 ||",
            "|| >=0.7.0",
            "|",
            ">=0.7.0 ||  ",
            "^",
            ">=0.7.0 <",
            "> = 0.7.0",
            "!=1.2.3",
            "1.2.3 - 2.0.0",
            "^1.2",
            "~1",
            "* >=1.0.0",
            ">=1.0.0 *",
            ",",
            ", ,",
        ] {
            assert!(Requirement::parse(bad).is_none(), "accepted range {bad}");
        }

        // Lower bounds documented for the tier classifier.
        assert_eq!(
            Requirement::parse(">99.0.0").unwrap().lower_bound(),
            Some(Version::new(99, 0, 1))
        );
        assert_eq!(
            Requirement::parse(">=0.8.0 || <0.6.0")
                .unwrap()
                .lower_bound(),
            Some(Version::new(0, 8, 0))
        );
        assert!(Requirement::parse("<=0.6.0")
            .unwrap()
            .lower_bound()
            .is_none());
        assert_eq!(
            Requirement::parse("*").unwrap().lower_bound(),
            Some(Version::new(0, 0, 0))
        );

        // Tier classification follows the documented lower-bound rule.
        let range = Requirement::parse(">=0.7.40 <0.7.41").unwrap();
        let tier = EngineTier::classify(&EnginesDecl::Valid {
            raw: ">=0.7.40 <0.7.41".to_string(),
            requirement: range,
        });
        assert!(matches!(tier, EngineTier::AlreadySatisfied { .. }));
        assert!(matches!(
            EngineTier::classify(&EnginesDecl::Invalid),
            EngineTier::Pointer
        ));

        // `engines` is not an independent manifest acceptance gate.
        let root = scratch_root("semver-doc-no-unknown");
        let manifest = with_after_version(
            VALID,
            "\"engines\": {\"evobuddy\": \"not a range\"},",
        );
        assert!(parse(&root, &manifest).is_ok());

        // The documented section exists in the checklist.
        let doc_path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../../../docs/design/contribution-registry-checklist.md");
        let doc = std::fs::read_to_string(&doc_path)
            .unwrap_or_else(|error| panic!("read {}: {error}", doc_path.display()));
        assert!(
            doc.contains("### 3.1 `engines.evobuddy` 支持的语法子集（#86）"),
            "checklist section missing"
        );
        for needle in ["pre-release", "档 2", "`^V`", "`~V`", "`*`", "lower_bound"] {
            assert!(doc.contains(needle), "checklist missing {needle}");
        }
    }
    fn capability_manifest(extra: &str) -> String {
        format!(
            r#"{{
                "schema_version": 1,
                "id": "cap-plugin",
                "version": "1.0.0",
                "workbench": {{"web_dir": "web"}},
                "backend": {{"command": "backend/run.sh"}}
                {extra}
            }}"#
        )
    }

    #[test]
    fn capabilities_are_sorted_validated_and_unknown_names_are_retained() {
        let root = scratch_root("caps");
        std::fs::create_dir_all(root.join("web")).unwrap();
        std::fs::create_dir_all(root.join("backend")).unwrap();
        std::fs::write(root.join("backend/run.sh"), "#!/bin/sh\n").unwrap();
        let parsed = parse(
            &root,
            &capability_manifest(r#", "capabilities": ["zzz.unknown", "schedule.write", "a-b.c-d"]"#),
        )
        .unwrap();
        assert_eq!(
            parsed.manifest.capabilities,
            vec!["a-b.c-d", "schedule.write", "zzz.unknown"]
        );
        assert_eq!(parsed.manifest.execution, ExecutionTier::Backend);

        let no_caps = capability_manifest("");
        let parsed = parse(&root, &no_caps).unwrap();
        assert!(parsed.manifest.capabilities.is_empty());

        let too_many: Vec<String> = (0..65).map(|i| format!("c{i}.x")).collect();
        let over = capability_manifest(&format!(
            r#", "capabilities": {}"#,
            serde_json::to_string(&too_many).unwrap()
        ));
        let error = parse(&root, &over).unwrap_err();
        assert!(error.contains("exceeding the limit of 64"), "{error}");
    }

    #[test]
    fn invalid_capabilities_reject_the_whole_manifest() {
        let root = scratch_root("bad-caps");
        std::fs::create_dir_all(root.join("web")).unwrap();
        std::fs::create_dir_all(root.join("backend")).unwrap();
        std::fs::write(root.join("backend/run.sh"), "#!/bin/sh\n").unwrap();
        for bad in [
            r#"["one"]"#,
            r#"["Upper.case"]"#,
            r#"["a..b"]"#,
            r#"["a.b."]"#,
            r#"["a. b"]"#,
            r#"["schedule.write", "schedule.write"]"#,
            r#""schedule.write""#,
            r#"[1]"#,
            &format!(r#"["a.{}"]"#, "b".repeat(64)),
        ] {
            let error = parse(&root, &capability_manifest(&format!(r#", "capabilities": {bad}"#)))
                .unwrap_err();
            assert!(
                error.contains("capability") || error.contains("capabilities"),
                "bad capabilities {bad} produced unrelated error: {error}"
            );
        }
        let non_string = capability_manifest(r#", "capabilities": [1]"#);
        assert!(parse(&root, &non_string).unwrap_err().contains("capabilities[0]"));
    }

    #[test]
    fn execution_is_inferred_and_checked_against_manifest_shape() {
        let root = scratch_root("exec");
        std::fs::create_dir_all(root.join("web")).unwrap();
        std::fs::create_dir_all(root.join("backend")).unwrap();
        std::fs::write(root.join("backend/run.sh"), "#!/bin/sh\n").unwrap();
        // Omitted execution with backend infers backend.
        assert_eq!(
            parse(&root, &capability_manifest("")).unwrap().manifest.execution,
            ExecutionTier::Backend
        );
        // Omitted execution without backend infers declarative.
        let web_only = format!(
            r#"{{"schema_version":1,"id":"decl","version":"1.0.0","workbench":{{"web_dir":"web"}}}}"#
        );
        assert_eq!(
            parse(&root, &web_only).unwrap().manifest.execution,
            ExecutionTier::Declarative
        );
        // Explicit consistent declarations parse.
        assert_eq!(
            parse(&root, &capability_manifest(r#", "execution": "backend""#))
                .unwrap()
                .manifest
                .execution,
            ExecutionTier::Backend
        );
        let web_decl = format!(
            r#"{{"schema_version":1,"id":"decl","version":"1.0.0","workbench":{{"web_dir":"web"}},"execution":"declarative"}}"#
        );
        assert_eq!(
            parse(&root, &web_decl).unwrap().manifest.execution,
            ExecutionTier::Declarative
        );
        // Inconsistent/unknown declarations reject the manifest.
        let error = parse(&root, &capability_manifest(r#", "execution": "declarative""#)).unwrap_err();
        assert!(error.contains("declares a backend"), "{error}");
        let web_backend = format!(
            r#"{{"schema_version":1,"id":"decl","version":"1.0.0","workbench":{{"web_dir":"web"}},"execution":"backend"}}"#
        );
        assert!(parse(&root, &web_backend).unwrap_err().contains("no backend"));
        let unknown = parse(&root, &capability_manifest(r#", "execution": "native""#)).unwrap_err();
        assert!(unknown.contains("invalid execution 'native'"), "{unknown}");
        let non_string = parse(&root, &capability_manifest(r#", "execution": 1"#)).unwrap_err();
        assert!(non_string.contains("execution must be a string"), "{non_string}");
    }

}
