//! `plugin.json` manifest parsing, validation, and directory discovery.
//!
//! The manifest is the *only* contract an external plugin has with the host
//! besides the stdio NDJSON protocol. Everything here is data; nothing links
//! `eb-api` into the external binary.

use std::path::{Path, PathBuf};

use eb_api::contrib::{LayoutMode, WebAssetBundle, WorkbenchSpec};
use serde_json::Value;

/// One validated external plugin install.
#[derive(Clone, Debug)]
pub struct Manifest {
    pub id: String,
    pub version: String,
    pub nav_glyph: String,
    pub nav_label: String,
    pub nav_badge: String,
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

/// Parse and validate one `plugin.json`. `root` is the plugin directory the
/// file was read from; `backend.command` and `workbench.web_dir` must
/// canonicalize to paths inside it — `..` and symlink escapes are refused.
pub fn parse(root: &Path, text: &str) -> Result<Discovered, String> {
    let value: Value = serde_json::from_str(text).map_err(|e| format!("bad json: {e}"))?;
    let schema = value
        .get("schema_version")
        .and_then(Value::as_u64)
        .ok_or("missing schema_version")?;
    if schema != 1 {
        return Err(format!("unsupported schema_version {schema}"));
    }
    let id = value
        .get("id")
        .and_then(Value::as_str)
        .ok_or("missing id")?
        .to_string();
    if !valid_id(&id) {
        return Err(format!("invalid plugin id '{id}'"));
    }
    if reserved_route(&id) {
        return Err(format!("plugin id '{id}' is a reserved route name"));
    }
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
            let web_dir = wb
                .get("web_dir")
                .and_then(Value::as_str)
                .ok_or("workbench.web_dir is required")?;
            let web_root = inside_root(root, web_dir, "workbench.web_dir")?;
            if !web_root.is_dir() {
                return Err(format!("workbench.web_dir '{web_dir}' is not a directory"));
            }
            let entry_html = wb
                .get("entry_html")
                .and_then(Value::as_str)
                .unwrap_or("index.html")
                .to_string();
            if entry_html.contains('/') || entry_html.contains('\\') || entry_html.contains("..") {
                return Err(format!("invalid entry_html '{entry_html}'"));
            }
            let layout_mode = match wb.get("layout_mode").and_then(Value::as_str) {
                Some("split_right") => LayoutMode::SplitRight,
                _ => LayoutMode::TakeoverMain,
            };
            Some(Workbench {
                layout_mode,
                allow_chat_drawer: wb
                    .get("allow_chat_drawer")
                    .and_then(Value::as_bool)
                    .unwrap_or(false),
                web_root,
                entry_html,
            })
        }
        _ => None,
    };

    let backend = match value.get("backend") {
        Some(be) if be.is_object() => {
            let command = be
                .get("command")
                .and_then(Value::as_str)
                .ok_or("backend.command is required")?;
            let command_path = inside_root(root, command, "backend.command")?;
            if !command_path.is_file() {
                return Err(format!("backend.command '{command}' is not a file"));
            }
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
            Some(Backend {
                command: command_path,
                args,
                activation,
            })
        }
        _ => None,
    };

    if workbench.is_none() && backend.is_none() {
        return Err("manifest declares neither workbench nor backend".to_string());
    }

    Ok(Discovered {
        root: root.to_path_buf(),
        manifest: Manifest {
            id,
            version,
            nav_glyph: nav_str("glyph"),
            nav_label: nav_str("label"),
            nav_badge: nav_str("badge"),
            workbench,
            backend,
        },
    })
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

/// Resolve `rel` inside `root` and prove the canonical result stays inside
/// the canonical root. Rejects `..` outright, then canonicalizes so a
/// symlink cannot smuggle the path outside either.
fn inside_root(root: &Path, rel: &str, what: &str) -> Result<PathBuf, String> {
    if rel.is_empty() || Path::new(rel).is_absolute() {
        return Err(format!("{what} must be a relative path inside the plugin root"));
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

/// Scan the standard install dir plus (debug builds only) the developer
/// override dirs. Each entry of `EVOBUDDY_PLUGIN_DIRS` may be a plugin root
/// itself (contains `plugin.json`) or a container of plugin roots.
pub fn discover() -> Vec<Discovered> {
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

    let mut found: Vec<Discovered> = Vec::new();
    let mut seen: std::collections::HashSet<String> = std::collections::HashSet::new();
    for base in roots {
        // A listed directory is either a plugin root itself or a container of
        // plugin roots, so consider both readings.
        let mut dirs: Vec<PathBuf> = Vec::new();
        if base.join("plugin.json").is_file() {
            dirs.push(base.clone());
        }
        if let Ok(entries) = std::fs::read_dir(&base) {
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
                match parse(&candidate, &text) {
                    Ok(discovered) => {
                        if seen.insert(discovered.manifest.id.clone()) {
                            found.push(discovered);
                        } else {
                            eprintln!(
                                "[evobuddy] ext plugin '{}' declared twice; keeping the first",
                                discovered.manifest.id
                            );
                        }
                    }
                    Err(error) => {
                        eprintln!(
                            "[evobuddy] ignoring plugin at {}: {error}",
                            manifest_path.display()
                        );
                    }
                }
            }
        }
    }
    found
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A scratch plugin root under the temp dir; unique per call so parallel
    /// tests never collide. Left behind on purpose (temp dirs are reaped by
    /// the OS).
    fn scratch_root(tag: &str) -> PathBuf {
        let root = std::env::temp_dir().join(format!(
            "eb-ext-loader-test-{}-{}",
            std::process::id(),
            tag
        ));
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
        let via_container: Vec<String> = discover()
            .into_iter()
            .map(|d| d.manifest.id)
            .collect();
        std::env::set_var("EVOBUDDY_PLUGIN_DIRS", &root);
        let via_root: Vec<String> = discover()
            .into_iter()
            .map(|d| d.manifest.id)
            .collect();
        std::env::remove_var("EVOBUDDY_PLUGIN_DIRS");
        let claims = |ids: &[String]| ids.iter().any(|id| id == "demo-plugin");
        #[cfg(debug_assertions)]
        {
            assert!(claims(&via_container), "a container dir must yield its plugins");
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
            let manifest = VALID.replace("\"id\": \"demo-plugin\"", &format!("\"id\": \"{route}\""));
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
        assert!(error.contains("escapes") || error.contains("outside"), "{error}");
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
}
