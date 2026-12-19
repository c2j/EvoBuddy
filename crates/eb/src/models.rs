//! Native model settings for the dsh path.
//!
//! The dsh Web client ships `@deepseek-ai/dsh-client-ui-settings-models`, a
//! React client plugin that talks to dsh's settings/credentials remotes. EvoBuddy
//! is a GTK host, so it cannot mount that plugin directly. This module keeps the
//! same concept native: a provider list with model ids and write-only API keys,
//! persisted under `~/.evobuddy` and applied to the dsh bridge's AIMUX_* env.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Mutex;
use std::time::{Duration, SystemTime};

#[derive(Clone, Debug)]
pub struct Provider {
    pub id: String,
    pub models: Vec<String>,
    pub custom: bool,
}

#[derive(Clone, Debug)]
pub struct ModelConfig {
    pub provider: String,
    pub model: String,
    pub providers: Vec<Provider>,
    /// Transient value entered in the editor. Never written into models.json.
    pub api_key: String,
}

fn home() -> PathBuf {
    std::env::var_os("HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("."))
}

fn config_path() -> PathBuf {
    home().join(".evobuddy/models.json")
}

fn credentials_path() -> PathBuf {
    home().join(".evobuddy/credentials.json")
}

fn dsh_credentials_path() -> PathBuf {
    home().join(".dsh/.credentials.yaml")
}

/// Reads the stored credentials map. A missing or corrupt file behaves as an
/// empty map so read callers keep tolerating a truncated file.
pub(crate) fn stored_credentials() -> serde_json::Value {
    read_credentials_at(&credentials_path())
}

fn read_credentials_at(path: &Path) -> serde_json::Value {
    serde_json::from_str::<serde_json::Value>(
        &std::fs::read_to_string(path).unwrap_or_else(|_| "{}".into()),
    )
    .unwrap_or_else(|_| serde_json::json!({}))
}

/// The single writer for `~/.evobuddy/credentials.json`: serialized
/// read-modify-write into a private temporary file in the same directory,
/// permission tightening that fails loudly, then atomic rename and directory
/// sync. Stale temporary files left by an interrupted cleanup are swept on the
/// next write. Cross-process writers are not serialized: this is a
/// single-instance desktop app, and pre-existing multi-instance RMW remains a
/// documented limitation tracked in EvoBuddy#83 item 5.
pub(crate) fn update_credentials(
    update: impl FnOnce(&mut serde_json::Value),
) -> Result<(), String> {
    update_credentials_at(&credentials_path(), update, &tighten_private)
}

const STALE_TMP_AGE: Duration = Duration::from_secs(60 * 60);

struct WriteHooks<'a> {
    tighten: &'a dyn Fn(&Path) -> std::io::Result<()>,
    rename: &'a dyn Fn(&Path, &Path) -> std::io::Result<()>,
    remove: &'a dyn Fn(&Path) -> std::io::Result<()>,
    sync_dir: &'a dyn Fn(&Path) -> std::io::Result<()>,
}

fn update_credentials_at(
    path: &Path,
    update: impl FnOnce(&mut serde_json::Value),
    tighten_file: &dyn Fn(&Path) -> std::io::Result<()>,
) -> Result<(), String> {
    let rename = |from: &Path, to: &Path| std::fs::rename(from, to);
    let remove = |tmp: &Path| std::fs::remove_file(tmp);
    let sync_dir = |dir: &Path| sync_credentials_dir(dir);
    update_credentials_with_hooks(
        path,
        update,
        &WriteHooks {
            tighten: tighten_file,
            rename: &rename,
            remove: &remove,
            sync_dir: &sync_dir,
        },
    )
}

fn update_credentials_with_hooks(
    path: &Path,
    update: impl FnOnce(&mut serde_json::Value),
    hooks: &WriteHooks<'_>,
) -> Result<(), String> {
    static LOCK: Mutex<()> = Mutex::new(());
    let _guard = LOCK.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    let dir = path
        .parent()
        .ok_or_else(|| format!("credentials path has no parent: {}", path.display()))?;
    create_private_dir(dir).map_err(|error| format!("prepare {}: {error}", dir.display()))?;
    sweep_stale_temps(path);

    let mut credentials = read_credentials_at(path);
    update(&mut credentials);
    let encoded = serde_json::to_vec_pretty(&credentials).map_err(|error| error.to_string())?;

    let (tmp, mut file) = create_private_tmp(path)
        .map_err(|error| format!("create temporary credentials file in {}: {error}", dir.display()))?;
    let written = {
        use std::io::Write;
        file.write_all(&encoded).and_then(|()| file.sync_all())
    };
    drop(file);
    let result = (|| {
        if let Err(error) = written {
            return Err(format!("write {}: {error}", tmp.display()));
        }
        if let Err(error) = (hooks.tighten)(&tmp) {
            return Err(format!(
                "set private permissions on credentials file failed: {error}"
            ));
        }
        if let Err(error) = (hooks.rename)(&tmp, path) {
            return Err(format!("replace {}: {error}", path.display()));
        }
        if let Err(error) = (hooks.sync_dir)(dir) {
            return Err(format!(
                "replaced {} but syncing directory {} failed: {error}",
                path.display(),
                dir.display()
            ));
        }
        Ok(())
    })();
    match result {
        Ok(()) => Ok(()),
        Err(error) => match cleanup_tmp(&tmp, hooks.remove) {
            Ok(()) => Err(error),
            Err(cleanup_error) => Err(format!("{error}; {cleanup_error}")),
        },
    }
}

fn cleanup_tmp(
    tmp: &Path,
    remove: &dyn Fn(&Path) -> std::io::Result<()>,
) -> Result<(), String> {
    match remove(tmp) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(format!(
            "cleanup of temporary credentials file {} failed: {error}",
            tmp.display()
        )),
    }
}

/// Remove temporary files abandoned by a writer that could not delete them
/// (for example after a crash or a rename failure with a failing unlink). Only
/// regular files matching this target's private temp naming pattern and older
/// than [`STALE_TMP_AGE`] are touched, so a concurrent writer's live temp file
/// is left alone. Best-effort: a sweep failure never blocks a credential write.
fn sweep_stale_temps(target: &Path) {
    let Some(dir) = target.parent() else {
        return;
    };
    let Some(name) = target.file_name().and_then(|name| name.to_str()) else {
        return;
    };
    let prefix = format!(".{name}.");
    let Some(cutoff) = SystemTime::now().checked_sub(STALE_TMP_AGE) else {
        return;
    };
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let file_name = entry.file_name();
        let Some(file_name) = file_name.to_str() else {
            continue;
        };
        if !file_name.starts_with(&prefix) || !file_name.ends_with(".tmp") {
            continue;
        }
        let Ok(file_type) = entry.file_type() else {
            continue;
        };
        if !file_type.is_file() {
            continue;
        }
        let Ok(metadata) = entry.metadata() else {
            continue;
        };
        let Ok(modified) = metadata.modified() else {
            continue;
        };
        if modified < cutoff {
            let _ = std::fs::remove_file(entry.path());
        }
    }
}

fn sync_credentials_dir(dir: &Path) -> std::io::Result<()> {
    #[cfg(unix)]
    {
        std::fs::File::open(dir)?.sync_all()
    }
    #[cfg(not(unix))]
    {
        let _ = dir;
        Ok(())
    }
}

/// Tightens `~/.evobuddy` to 0700 on every credential write, including an
/// existing directory (EvoBuddy#83 item 3 kept this deliberately: the
/// directory holds API keys and plugin state, so leaving it group/world
/// accessible would weaken the 0600 file guarantee).
fn create_private_dir(dir: &Path) -> std::io::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
        std::fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(dir)?;
        std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700))?;
    }
    #[cfg(not(unix))]
    {
        std::fs::create_dir_all(dir)?;
    }
    Ok(())
}

static TMP_COUNTER: AtomicU64 = AtomicU64::new(0);

fn create_private_tmp(target: &Path) -> std::io::Result<(PathBuf, std::fs::File)> {
    let name = target
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("credentials.json");
    for _ in 0..16 {
        let candidate = target.with_file_name(format!(
            ".{name}.{:016x}.tmp",
            tmp_suffix()
        ));
        match open_private_new(&candidate) {
            Ok(file) => return Ok((candidate, file)),
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(error) => return Err(error),
        }
    }
    Err(std::io::Error::new(
        std::io::ErrorKind::AlreadyExists,
        "could not create a unique temporary credentials file",
    ))
}

#[cfg(unix)]
fn open_private_new(path: &Path) -> std::io::Result<std::fs::File> {
    use std::os::unix::fs::OpenOptionsExt;
    std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(path)
}

#[cfg(not(unix))]
fn open_private_new(path: &Path) -> std::io::Result<std::fs::File> {
    std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(path)
}

#[cfg(unix)]
fn tighten_private(path: &Path) -> std::io::Result<()> {
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))
}

#[cfg(not(unix))]
fn tighten_private(_path: &Path) -> std::io::Result<()> {
    Ok(())
}

fn tmp_suffix() -> u64 {
    let counter = TMP_COUNTER.fetch_add(1, Ordering::Relaxed);
    let entropy = random_u64().unwrap_or_else(fallback_entropy);
    let mut x = entropy ^ counter.wrapping_mul(0x9E37_79B9_7F4A_7C15);
    x = (x ^ (x >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    x = (x ^ (x >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
    x ^ (x >> 31)
}

#[cfg(unix)]
fn random_u64() -> Option<u64> {
    use std::io::Read;
    let mut bytes = [0u8; 8];
    std::fs::File::open("/dev/urandom")
        .ok()?
        .read_exact(&mut bytes)
        .ok()?;
    Some(u64::from_le_bytes(bytes))
}

#[cfg(not(unix))]
fn random_u64() -> Option<u64> {
    None
}

fn fallback_entropy() -> u64 {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|elapsed| elapsed.as_nanos())
        .unwrap_or(0);
    let probe = 0u8;
    let stack = std::hint::black_box(&probe) as *const u8 as u64;
    (nanos as u64)
        ^ ((nanos >> 64) as u64).rotate_left(29)
        ^ stack.wrapping_mul(0x9E37_79B9_7F4A_7C15)
}

fn env_name(provider: &str) -> String {
    let mut name: String = provider
        .chars()
        .map(|ch| if ch.is_ascii_alphanumeric() { ch.to_ascii_uppercase() } else { '_' })
        .collect();
    if name.is_empty() {
        name = "CUSTOM".into();
    }
    format!("{name}_API_KEY")
}

fn env_aliases(provider: &str) -> Vec<String> {
    let primary = env_name(provider);
    let mut names = vec![primary.clone()];
    if provider == "zai-coding-cn" {
        names.push("ZAI_API_KEY".into());
    }
    names
}

fn default_providers() -> Vec<Provider> {
    vec![
        Provider {
            id: "deepseek".into(),
            models: vec!["deepseek-chat".into(), "deepseek-reasoner".into()],
            custom: false,
        },
        Provider {
            id: "zai-coding-cn".into(),
            models: vec!["glm-4.6".into()],
            custom: false,
        },
        Provider {
            id: "aihubmix".into(),
            models: vec!["deepseek-v4.1-flash".into()],
            custom: true,
        },
    ]
}

impl Default for ModelConfig {
    fn default() -> Self {
        Self {
            provider: std::env::var("AIMUX_PROVIDER").unwrap_or_else(|_| "aihubmix".into()),
            model: std::env::var("AIMUX_MODEL").unwrap_or_else(|_| "deepseek-v4.1-flash".into()),
            providers: default_providers(),
            api_key: String::new(),
        }
    }
}

pub fn load() -> ModelConfig {
    let mut config = ModelConfig::default();
    if let Ok(text) = std::fs::read_to_string(config_path()) {
        if let Ok(value) = serde_json::from_str::<serde_json::Value>(&text) {
            if let Some(provider) = value["active_provider"].as_str() {
                config.provider = provider.into();
            } else if let Some(provider) = value["provider"].as_str() {
                config.provider = provider.into();
            }
            if let Some(model) = value["active_model"].as_str() {
                config.model = model.into();
            } else if let Some(model) = value["model"].as_str() {
                config.model = model.into();
            }
            if let Some(providers) = value["providers"].as_array() {
                let loaded: Vec<Provider> = providers
                    .iter()
                    .filter_map(|row| {
                        let id = row["id"].as_str()?.to_string();
                        let mut models: Vec<String> = row["models"]
                            .as_array()
                            .map(|models| {
                                models
                                    .iter()
                                    .filter_map(|m| m.as_str().map(str::to_string))
                                    .collect()
                            })
                            .unwrap_or_default();
                        if models.is_empty() {
                            models.push(config.model.clone());
                        }
                        Some(Provider {
                            id,
                            models,
                            custom: row["custom"].as_bool().unwrap_or(false),
                        })
                    })
                    .collect();
                if !loaded.is_empty() {
                    config.providers = loaded;
                }
            }
        }
    }
    config.api_key = api_key(&config.provider);
    config
}

pub fn api_key(provider: &str) -> String {
    if let Ok(text) = std::fs::read_to_string(credentials_path()) {
        if let Ok(value) = serde_json::from_str::<serde_json::Value>(&text) {
            for name in env_aliases(provider) {
                if let Some(key) = value[&name].as_str() {
                    if !key.trim().is_empty() {
                        return key.into();
                    }
                }
            }
        }
    }
    for name in env_aliases(provider) {
        if let Ok(key) = std::env::var(&name) {
            if !key.trim().is_empty() {
                return key;
            }
        }
    }
    // Reuse the dsh credential file when EvoBuddy has none of its own.
    if let Ok(text) = std::fs::read_to_string(dsh_credentials_path()) {
        let name = env_name(provider);
        let mapped = if provider == "zai-coding-cn" { "ZAI_CODING_CN_API_KEY:" } else { "" };
        for line in text.lines() {
            let line = line.trim();
            if (line.starts_with(&name) || (!mapped.is_empty() && line.starts_with(mapped)))
                && line.contains(':')
            {
                let value = line.split_once(':').map(|(_, v)| v).unwrap_or("").trim();
                let value = value.trim_matches('"').trim_matches('\'');
                if !value.is_empty() {
                    return value.into();
                }
            }
        }
    }
    String::new()
}

pub fn has_key(provider: &str) -> bool {
    !api_key(provider).is_empty()
}

pub fn save(config: &ModelConfig) -> Result<(), String> {
    if config.provider.trim().is_empty() || config.model.trim().is_empty() {
        return Err("provider and model are required".into());
    }
    let root = home().join(".evobuddy");
    std::fs::create_dir_all(&root).map_err(|error| error.to_string())?;
    let providers: Vec<serde_json::Value> = config
        .providers
        .iter()
        .map(|provider| {
            serde_json::json!({
                "id": provider.id,
                "models": provider.models,
                "custom": provider.custom,
            })
        })
        .collect();
    let value = serde_json::json!({
        "active_provider": config.provider.trim(),
        "active_model": config.model.trim(),
        "providers": providers,
    });
    std::fs::write(
        config_path(),
        serde_json::to_string_pretty(&value).unwrap_or_default(),
    )
    .map_err(|error| error.to_string())?;
    if !config.api_key.trim().is_empty() {
        set_api_key(&config.provider, &config.api_key)?;
    }
    apply_env(&load());
    Ok(())
}

pub fn set_api_key(provider: &str, key: &str) -> Result<(), String> {
    update_credentials(|credentials| {
        credentials[env_name(provider)] = serde_json::json!(key.trim());
    })
}

pub fn delete_provider(config: &mut ModelConfig, provider: &str) -> Result<(), String> {
    config.providers.retain(|row| row.id != provider);
    if config.providers.is_empty() {
        return Err("at least one provider is required".into());
    }
    if config.provider == provider {
        config.provider = config.providers[0].id.clone();
        config.model = config.providers[0]
            .models
            .first()
            .cloned()
            .unwrap_or_default();
    }
    update_credentials(|credentials| {
        credentials[env_name(provider)] = serde_json::Value::Null;
    })?;
    save(config)
}

/// Mirror the saved config into the environment read by the live dsh bridge.
/// A running bridge keeps the env it was spawned with, so callers stop it when
/// they need the new model to take effect immediately.
pub fn apply_env(config: &ModelConfig) {
    std::env::set_var("AIMUX_PROVIDER", config.provider.trim());
    std::env::set_var("AIMUX_MODEL", config.model.trim());
    for name in env_aliases(&config.provider) {
        let key = api_key(&config.provider);
        if !key.is_empty() {
            std::env::set_var(name, key);
        }
    }
    if !config.api_key.trim().is_empty() {
        std::env::set_var(env_name(&config.provider), config.api_key.trim());
    }
}

/// Model labels for the composer menu: Auto plus the configured model.
pub fn menu_labels() -> Vec<&'static str> {
    let config = load();
    vec!["Auto", Box::leak(config.model.into_boxed_str())]
}

pub fn select(_index: usize) {}

pub fn active_label() -> String {
    let config = load();
    format!("{} · {}", config.provider, config.model)
}

pub fn config_path_display() -> String {
    config_path().display().to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    static TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);

    fn temp_root(tag: &str) -> PathBuf {
        let root = std::env::temp_dir().join(format!(
            "eb-credentials-{tag}-{}-{}",
            TEMP_COUNTER.fetch_add(1, Ordering::Relaxed),
            tmp_suffix()
        ));
        std::fs::create_dir_all(&root).unwrap();
        root
    }

    #[test]
    fn empty_provider_or_model_is_rejected() {
        let mut config = ModelConfig::default();
        config.provider.clear();
        assert!(save(&config).is_err());
        let config = ModelConfig {
            provider: "aihubmix".into(),
            model: String::new(),
            ..ModelConfig::default()
        };
        assert!(save(&config).is_err());
    }

    #[test]
    fn provider_specific_key_names_are_stable() {
        assert_eq!(env_name("aihubmix"), "AIHUBMIX_API_KEY");
        assert_eq!(env_name("my-relay"), "MY_RELAY_API_KEY");
        assert!(env_aliases("zai-coding-cn").contains(&"ZAI_API_KEY".into()));
    }

    #[cfg(unix)]
    #[test]
    fn credentials_write_is_private_and_leaves_no_temp_file() {
        use std::os::unix::fs::PermissionsExt;

        let root = temp_root("private");
        let dir = root.join(".evobuddy");
        let path = dir.join("credentials.json");
        let mode = |target: &Path| std::fs::metadata(target).unwrap().permissions().mode() & 0o777;

        update_credentials_at(&path, |credentials| {
            credentials["A"] = serde_json::json!("one");
        }, &tighten_private)
        .unwrap();
        assert_eq!(mode(&path), 0o600);
        assert_eq!(mode(&dir), 0o700);

        update_credentials_at(&path, |credentials| {
            credentials["B"] = serde_json::json!("two");
        }, &tighten_private)
        .unwrap();
        assert_eq!(mode(&path), 0o600);
        let stored = read_credentials_at(&path);
        assert_eq!(stored["A"], "one");
        assert_eq!(stored["B"], "two");

        let names: Vec<String> = std::fs::read_dir(&dir)
            .unwrap()
            .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(names, vec!["credentials.json".to_string()]);

        std::fs::remove_dir_all(&root).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn permission_tightening_failure_returns_error_without_wide_or_partial_file() {
        use std::os::unix::fs::PermissionsExt;

        let root = temp_root("chmod-fail");
        let dir = root.join(".evobuddy");
        let path = dir.join("credentials.json");
        update_credentials_at(&path, |credentials| {
            credentials["A"] = serde_json::json!("old");
        }, &tighten_private)
        .unwrap();

        let injected = |tmp: &Path| -> std::io::Result<()> {
            let mode = std::fs::metadata(tmp)?.permissions().mode() & 0o777;
            assert_eq!(mode, 0o600, "temporary credentials file must start private");
            Err(std::io::Error::new(
                std::io::ErrorKind::PermissionDenied,
                "injected permission tightening failure",
            ))
        };

        let error = update_credentials_at(&path, |credentials| {
            credentials["A"] = serde_json::json!("new");
        }, &injected)
        .unwrap_err();
        assert!(error.contains("injected permission tightening failure"), "{error}");

        let stored = read_credentials_at(&path);
        assert_eq!(stored["A"], "old", "failed write must not replace the target");
        assert_eq!(
            std::fs::metadata(&path).unwrap().permissions().mode() & 0o777,
            0o600
        );

        let fresh = dir.join("fresh.json");
        let error = update_credentials_at(&fresh, |credentials| {
            credentials["A"] = serde_json::json!("new");
        }, &injected)
        .unwrap_err();
        assert!(error.contains("injected permission tightening failure"), "{error}");
        assert!(!fresh.exists(), "failed write must not create the target");

        let names: Vec<String> = std::fs::read_dir(&dir)
            .unwrap()
            .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(names, vec!["credentials.json".to_string()]);

        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn missing_or_truncated_credentials_read_as_empty_and_rewrite_cleanly() {
        let root = temp_root("corrupt");
        let dir = root.join(".evobuddy");
        let path = dir.join("credentials.json");

        std::fs::create_dir_all(&dir).unwrap();
        assert_eq!(read_credentials_at(&path), serde_json::json!({}));
        std::fs::write(&path, r#"{"A":"truncated"#).unwrap();
        assert_eq!(read_credentials_at(&path), serde_json::json!({}));

        update_credentials_at(&path, |credentials| {
            credentials["B"] = serde_json::json!("fresh");
        }, &tighten_private)
        .unwrap();
        assert_eq!(read_credentials_at(&path), serde_json::json!({"B": "fresh"}));

        std::fs::remove_dir_all(&root).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn rename_failure_removes_temp_and_preserves_existing_credentials() {
        use std::os::unix::fs::PermissionsExt;

        let root = temp_root("rename-fail");
        let dir = root.join(".evobuddy");
        let path = dir.join("credentials.json");
        update_credentials_at(&path, |credentials| {
            credentials["A"] = serde_json::json!("old");
        }, &tighten_private)
        .unwrap();

        let tighten = |tmp: &Path| tighten_private(tmp);
        let rename = |_from: &Path, _to: &Path| -> std::io::Result<()> {
            Err(std::io::Error::new(
                std::io::ErrorKind::Other,
                "injected rename failure",
            ))
        };
        let remove = |tmp: &Path| std::fs::remove_file(tmp);
        let sync_dir = |dir: &Path| sync_credentials_dir(dir);
        let hooks = WriteHooks {
            tighten: &tighten,
            rename: &rename,
            remove: &remove,
            sync_dir: &sync_dir,
        };

        let error = update_credentials_with_hooks(&path, |credentials| {
            credentials["A"] = serde_json::json!("new");
        }, &hooks)
        .unwrap_err();
        assert!(error.contains("injected rename failure"), "{error}");
        assert_eq!(read_credentials_at(&path)["A"], "old");
        assert_eq!(
            std::fs::metadata(&path).unwrap().permissions().mode() & 0o777,
            0o600
        );

        let fresh = dir.join("fresh.json");
        let error = update_credentials_with_hooks(&fresh, |credentials| {
            credentials["A"] = serde_json::json!("new");
        }, &hooks)
        .unwrap_err();
        assert!(error.contains("injected rename failure"), "{error}");
        assert!(!fresh.exists(), "rename failure must not create the target");

        let names: Vec<String> = std::fs::read_dir(&dir)
            .unwrap()
            .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(names, vec!["credentials.json".to_string()]);

        std::fs::remove_dir_all(&root).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn temporary_file_cleanup_failure_is_reported_with_path() {
        use std::os::unix::fs::PermissionsExt;

        let root = temp_root("cleanup-fail");
        let dir = root.join(".evobuddy");
        let path = dir.join("credentials.json");
        update_credentials_at(&path, |credentials| {
            credentials["A"] = serde_json::json!("old");
        }, &tighten_private)
        .unwrap();

        let tighten = |tmp: &Path| tighten_private(tmp);
        let rename = |_from: &Path, _to: &Path| -> std::io::Result<()> {
            Err(std::io::Error::new(
                std::io::ErrorKind::Other,
                "injected rename failure",
            ))
        };
        let remove = |_tmp: &Path| -> std::io::Result<()> {
            Err(std::io::Error::new(
                std::io::ErrorKind::PermissionDenied,
                "injected cleanup failure",
            ))
        };
        let sync_dir = |dir: &Path| sync_credentials_dir(dir);
        let hooks = WriteHooks {
            tighten: &tighten,
            rename: &rename,
            remove: &remove,
            sync_dir: &sync_dir,
        };

        let error = update_credentials_with_hooks(&path, |credentials| {
            credentials["A"] = serde_json::json!("new");
        }, &hooks)
        .unwrap_err();
        assert!(error.contains("injected rename failure"), "{error}");
        assert!(error.contains("injected cleanup failure"), "{error}");

        let leaked: Vec<PathBuf> = std::fs::read_dir(&dir)
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .filter(|entry| entry.file_name().and_then(|name| name.to_str()) != Some("credentials.json"))
            .collect();
        assert_eq!(leaked.len(), 1, "{leaked:?}");
        assert_eq!(
            std::fs::metadata(&leaked[0]).unwrap().permissions().mode() & 0o777,
            0o600
        );
        assert!(
            error.contains(&leaked[0].display().to_string()),
            "cleanup error must name the leaked temp file: {error}"
        );

        std::fs::remove_file(&leaked[0]).unwrap();
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn stale_temporary_files_are_swept_but_fresh_ones_are_kept() {
        let root = temp_root("sweep");
        let dir = root.join(".evobuddy");
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("credentials.json");
        let stale = dir.join(".credentials.json.0000000000000001.tmp");
        let fresh = dir.join(".credentials.json.0000000000000002.tmp");
        std::fs::write(&stale, b"stale").unwrap();
        std::fs::write(&fresh, b"fresh").unwrap();
        let old = SystemTime::now()
            .checked_sub(Duration::from_secs(2 * 60 * 60))
            .unwrap();
        std::fs::OpenOptions::new()
            .write(true)
            .open(&stale)
            .unwrap()
            .set_modified(old)
            .unwrap();

        update_credentials_at(&path, |credentials| {
            credentials["A"] = serde_json::json!("x");
        }, &tighten_private)
        .unwrap();

        assert!(!stale.exists(), "stale temp file must be swept");
        assert!(fresh.exists(), "fresh temp file may belong to a live writer");

        std::fs::remove_dir_all(&root).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn existing_data_dir_is_tightened_to_private_on_write() {
        use std::os::unix::fs::PermissionsExt;

        let root = temp_root("existing-dir");
        let dir = root.join(".evobuddy");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o755)).unwrap();
        let path = dir.join("credentials.json");

        update_credentials_at(&path, |credentials| {
            credentials["A"] = serde_json::json!("x");
        }, &tighten_private)
        .unwrap();

        assert_eq!(
            std::fs::metadata(&dir).unwrap().permissions().mode() & 0o777,
            0o700
        );
        assert_eq!(
            std::fs::metadata(&path).unwrap().permissions().mode() & 0o777,
            0o600
        );

        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn data_dir_prepare_failure_is_propagated() {
        let root = temp_root("prepare-fail");
        let blocker = root.join(".evobuddy");
        std::fs::write(&blocker, b"not a directory").unwrap();
        let path = blocker.join("credentials.json");

        let error = update_credentials_at(&path, |credentials| {
            credentials["A"] = serde_json::json!("x");
        }, &tighten_private)
        .unwrap_err();
        assert!(error.contains("prepare"), "{error}");
        assert!(std::fs::metadata(&blocker).unwrap().is_file());

        std::fs::remove_dir_all(&root).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn directory_sync_failure_after_rename_is_reported() {
        let root = temp_root("sync-fail");
        let dir = root.join(".evobuddy");
        let path = dir.join("credentials.json");
        update_credentials_at(&path, |credentials| {
            credentials["A"] = serde_json::json!("old");
        }, &tighten_private)
        .unwrap();

        let tighten = |tmp: &Path| tighten_private(tmp);
        let rename = |from: &Path, to: &Path| std::fs::rename(from, to);
        let remove = |tmp: &Path| std::fs::remove_file(tmp);
        let sync_dir = |_dir: &Path| -> std::io::Result<()> {
            Err(std::io::Error::new(
                std::io::ErrorKind::Other,
                "injected directory sync failure",
            ))
        };
        let hooks = WriteHooks {
            tighten: &tighten,
            rename: &rename,
            remove: &remove,
            sync_dir: &sync_dir,
        };

        let error = update_credentials_with_hooks(&path, |credentials| {
            credentials["A"] = serde_json::json!("new");
        }, &hooks)
        .unwrap_err();
        assert!(error.contains("injected directory sync failure"), "{error}");
        assert_eq!(read_credentials_at(&path)["A"], "new");

        let names: Vec<String> = std::fs::read_dir(&dir)
            .unwrap()
            .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(names, vec!["credentials.json".to_string()]);

        std::fs::remove_dir_all(&root).unwrap();
    }
}
