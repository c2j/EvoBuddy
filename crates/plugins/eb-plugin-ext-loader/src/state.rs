//! Persisted plugin management state: which discovered plugins the user has
//! switched off.
//!
//! Only the *disabled* set is stored. A plugin that stops appearing in the file
//! (because the file was deleted or hand-edited down) simply becomes enabled
//! again, so a corrupt or missing state file degrades to "everything enabled"
//! rather than hiding the user's plugins.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

use serde_json::{json, Value};

const STATE_FILE: &str = "plugin-state.json";
const SCHEMA_VERSION: u64 = 1;

/// `~/.evobuddy/plugin-state.json`. Same root as the plugin data directories
/// ([`crate::runtime`] uses for spooling) so one `HOME` moves both.
pub fn default_state_path() -> PathBuf {
    plugin_home().join(STATE_FILE)
}

fn plugin_home() -> PathBuf {
    let home = std::env::var_os("HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("."));
    home.join(".evobuddy")
}

/// Read the disabled set. `Err` explains why the file could not be used; the
/// caller keeps an empty set in that case and can show the reason.
pub fn load(path: &Path) -> Result<BTreeSet<String>, String> {
    let raw = match std::fs::read_to_string(path) {
        Ok(raw) => raw,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return Ok(BTreeSet::new())
        }
        Err(error) => return Err(format!("{} read failed: {error}", path.display())),
    };
    let value: Value =
        serde_json::from_str(&raw).map_err(|error| format!("state file is not JSON: {error}"))?;
    if value.get("schema_version").and_then(Value::as_u64) != Some(SCHEMA_VERSION) {
        return Err("state file schema_version is not 1".to_string());
    }
    let items = value
        .get("disabled")
        .and_then(Value::as_array)
        .ok_or("state file has no 'disabled' array")?;
    Ok(items
        .iter()
        .filter_map(Value::as_str)
        .filter(|id| !id.is_empty())
        .map(str::to_string)
        .collect())
}

/// Write the disabled set, replacing the file atomically: a half-written state
/// file would be read back as corrupt on the next start.
pub fn save(path: &Path, disabled: &BTreeSet<String>) -> Result<(), String> {
    let payload = json!({
        "schema_version": SCHEMA_VERSION,
        "disabled": disabled.iter().collect::<Vec<_>>(),
    });
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).map_err(|error| format!("mkdir failed: {error}"))?;
    }
    let tmp = path.with_extension("json.tmp");
    std::fs::write(&tmp, format!("{payload}\n")).map_err(|error| format!("write failed: {error}"))?;
    std::fs::rename(&tmp, path).map_err(|error| format!("rename failed: {error}"))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scratch(tag: &str) -> PathBuf {
        let base = std::env::temp_dir().join(format!(
            "eb-plugin-state-{}-{tag}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.subsec_nanos())
                .unwrap_or(0)
        ));
        std::fs::create_dir_all(&base).unwrap();
        base
    }

    fn set(ids: &[&str]) -> BTreeSet<String> {
        ids.iter().map(|id| id.to_string()).collect()
    }

    #[test]
    fn a_missing_file_means_everything_is_enabled() {
        let path = scratch("missing").join(STATE_FILE);
        assert!(load(&path).unwrap().is_empty());
    }

    #[test]
    fn a_written_set_round_trips_sorted_and_unique() {
        let base = scratch("round-trip");
        let path = base.join(STATE_FILE);
        save(&path, &set(&["b-plugin", "a-plugin", "b-plugin"])).unwrap();
        let read = load(&path).unwrap();
        assert_eq!(read.iter().cloned().collect::<Vec<_>>(), vec!["a-plugin", "b-plugin"]);
    }

    #[test]
    fn a_corrupt_file_is_reported_not_silently_adopted() {
        let base = scratch("corrupt");
        let path = base.join(STATE_FILE);
        for content in [
            "not json at all",
            r#"{"disabled":["a"]}"#,
            r#"{"schema_version":1,"disabled":"a"}"#,
            r#"{"schema_version":2,"disabled":["a"]}"#,
        ] {
            std::fs::write(&path, content).unwrap();
            assert!(load(&path).is_err(), "accepted {content}");
        }
    }

    #[test]
    fn a_saved_file_leaves_no_temporary_behind() {
        let base = scratch("atomic");
        let path = base.join(STATE_FILE);
        save(&path, &set(&["a"])).unwrap();
        save(&path, &set(&["a", "b"])).unwrap();
        let leftovers: Vec<String> = std::fs::read_dir(&base)
            .unwrap()
            .flatten()
            .map(|entry| entry.file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(leftovers, vec![STATE_FILE.to_string()]);
        std::fs::remove_dir_all(&base).unwrap();
    }
}
