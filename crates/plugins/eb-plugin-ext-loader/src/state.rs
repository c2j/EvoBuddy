//! Persisted plugin management state: the disabled set, approval records bound
//! to plugin fingerprints, and the last controlled-interface rejection per
//! plugin.
//!
//! `schema_version: 1` stays unchanged; `approvals` and `last_rejections` are
//! additive fields. A state file written before phase 2 simply has neither,
//! which reads as empty maps. An approval record missing `content_hash` is
//! preserved with `content_hash: None` and later evaluates as `unavailable`
//! rather than being trusted.

use std::collections::{BTreeMap, BTreeSet};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use serde_json::{json, Value};

const STATE_FILE: &str = "plugin-state.json";
const SCHEMA_VERSION: u64 = 1;

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct PersistedState {
    pub disabled: BTreeSet<String>,
    pub approvals: BTreeMap<String, ApprovalRecord>,
    pub last_rejections: BTreeMap<String, RejectionRecord>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ApprovalRecord {
    pub capabilities: Vec<String>,
    pub execution: String,
    /// `None` is an old or damaged record: it cannot authorize a controlled
    /// call and evaluates as `unavailable`.
    pub content_hash: Option<String>,
    pub approved_at: String,
    /// Persisted user decision: "approved" or "revoked".
    pub state: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RejectionRecord {
    pub interface: String,
    pub service: Option<String>,
    pub method: Option<String>,
    pub capability: String,
    pub reason: String,
    pub code: i64,
    pub at: String,
}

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

/// Read the persisted state. `Err` explains why the file could not be used;
/// the caller keeps an empty state (fail closed for approvals) and shows the
/// reason.
pub fn load(path: &Path) -> Result<PersistedState, String> {
    let raw = match std::fs::read_to_string(path) {
        Ok(raw) => raw,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return Ok(PersistedState::default())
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
    let disabled = items
        .iter()
        .filter_map(Value::as_str)
        .filter(|id| !id.is_empty())
        .map(str::to_string)
        .collect();

    let mut approvals = BTreeMap::new();
    if let Some(raw_approvals) = value.get("approvals") {
        let object = raw_approvals
            .as_object()
            .ok_or("state file 'approvals' is not an object")?;
        for (id, raw_record) in object {
            if id.is_empty() {
                continue;
            }
            let record = raw_record
                .as_object()
                .ok_or_else(|| format!("approval record for '{id}' is not an object"))?;
            let capabilities = record
                .get("capabilities")
                .and_then(Value::as_array)
                .map(|items| {
                    items
                        .iter()
                        .filter_map(Value::as_str)
                        .map(str::to_string)
                        .collect::<Vec<_>>()
                })
                .unwrap_or_default();
            let execution = record
                .get("execution")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            // Missing, null or empty content_hash is an old/unusable record.
            let content_hash = record
                .get("content_hash")
                .and_then(Value::as_str)
                .filter(|hash| !hash.is_empty())
                .map(str::to_string);
            let approved_at = record
                .get("approved_at")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            let state = record
                .get("state")
                .and_then(Value::as_str)
                .unwrap_or("invalid")
                .to_string();
            approvals.insert(
                id.clone(),
                ApprovalRecord {
                    capabilities,
                    execution,
                    content_hash,
                    approved_at,
                    state,
                },
            );
        }
    }

    let mut last_rejections = BTreeMap::new();
    if let Some(raw_rejections) = value.get("last_rejections") {
        let object = raw_rejections
            .as_object()
            .ok_or("state file 'last_rejections' is not an object")?;
        for (id, raw_record) in object {
            if id.is_empty() {
                continue;
            }
            let record = raw_record
                .as_object()
                .ok_or_else(|| format!("rejection record for '{id}' is not an object"))?;
            last_rejections.insert(
                id.clone(),
                RejectionRecord {
                    interface: record
                        .get("interface")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_string(),
                    service: record
                        .get("service")
                        .and_then(Value::as_str)
                        .map(str::to_string),
                    method: record
                        .get("method")
                        .and_then(Value::as_str)
                        .map(str::to_string),
                    capability: record
                        .get("capability")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_string(),
                    reason: record
                        .get("reason")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_string(),
                    code: record.get("code").and_then(Value::as_i64).unwrap_or(-32000),
                    at: record
                        .get("at")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_string(),
                },
            );
        }
    }

    Ok(PersistedState {
        disabled,
        approvals,
        last_rejections,
    })
}

/// Write the full state atomically through a private random directory
/// (0700) and a create-new 0600 file, then rename and remove the directory.
/// Callers only invoke this when the snapshot actually changed.
pub fn save(path: &Path, state: &PersistedState) -> Result<(), String> {
    let disabled: Vec<&String> = state.disabled.iter().collect();
    let approvals: serde_json::Map<String, Value> = state
        .approvals
        .iter()
        .map(|(id, record)| {
            (
                id.clone(),
                json!({
                    "capabilities": record.capabilities,
                    "execution": record.execution,
                    "content_hash": record.content_hash,
                    "approved_at": record.approved_at,
                    "state": record.state,
                }),
            )
        })
        .collect();
    let last_rejections: serde_json::Map<String, Value> = state
        .last_rejections
        .iter()
        .map(|(id, record)| {
            (
                id.clone(),
                json!({
                    "interface": record.interface,
                    "service": record.service,
                    "method": record.method,
                    "capability": record.capability,
                    "reason": record.reason,
                    "code": record.code,
                    "at": record.at,
                }),
            )
        })
        .collect();
    let payload = json!({
        "schema_version": SCHEMA_VERSION,
        "disabled": disabled,
        "approvals": approvals,
        "last_rejections": last_rejections,
    });
    let encoded = format!("{payload}\n");
    let parent = path
        .parent()
        .ok_or_else(|| format!("state path has no parent: {}", path.display()))?;
    std::fs::create_dir_all(parent).map_err(|error| format!("mkdir failed: {error}"))?;
    let tmp_dir = parent.join(format!(".plugin-state.tmp-{}", random_hex()));
    create_private_dir(&tmp_dir)
        .map_err(|error| format!("create {}: {error}", tmp_dir.display()))?;
    let tmp_file = tmp_dir.join("state.json");
    let result = (|| -> Result<(), String> {
        let mut file = open_private_new(&tmp_file)
            .map_err(|error| format!("create {}: {error}", tmp_file.display()))?;
        file.write_all(encoded.as_bytes())
            .and_then(|()| file.sync_all())
            .map_err(|error| format!("write {}: {error}", tmp_file.display()))?;
        drop(file);
        std::fs::rename(&tmp_file, path)
            .map_err(|error| format!("rename failed: {error}"))?;
        Ok(())
    })();
    let _ = std::fs::remove_dir_all(&tmp_dir);
    result
}

static TMP_COUNTER: AtomicU64 = AtomicU64::new(0);

fn random_hex() -> String {
    let counter = TMP_COUNTER.fetch_add(1, Ordering::Relaxed);
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|elapsed| elapsed.as_nanos() as u64)
        .unwrap_or(0);
    let pid = std::process::id() as u64;
    let mut x = nanos ^ pid.rotate_left(17) ^ counter.wrapping_mul(0x9E37_79B9_7F4A_7C15);
    x ^= x >> 30;
    x = x.wrapping_mul(0xBF58_476D_1CE4_E5B9);
    x ^= x >> 27;
    format!("{x:016x}{counter:08x}")
}

fn create_private_dir(dir: &Path) -> std::io::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        std::fs::DirBuilder::new().mode(0o700).create(dir)
    }
    #[cfg(not(unix))]
    {
        std::fs::create_dir(dir)
    }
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

#[cfg(test)]
mod tests {
    use super::*;

    fn scratch(tag: &str) -> PathBuf {
        let base = std::env::temp_dir().join(format!(
            "eb-plugin-state-{}-{tag}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));
        std::fs::create_dir_all(&base).unwrap();
        base
    }

    fn set(ids: &[&str]) -> BTreeSet<String> {
        ids.iter().map(|id| id.to_string()).collect()
    }

    fn approval(id: &str, state: &str) -> (String, ApprovalRecord) {
        (
            id.to_string(),
            ApprovalRecord {
                capabilities: vec!["schedule.write".to_string()],
                execution: "backend".to_string(),
                content_hash: Some("sha256:abc".to_string()),
                approved_at: "2026-12-20T00:00:00Z".to_string(),
                state: state.to_string(),
            },
        )
    }

    #[test]
    fn a_missing_file_means_everything_is_enabled() {
        let path = scratch("missing").join(STATE_FILE);
        assert!(load(&path).unwrap().disabled.is_empty());
        assert!(load(&path).unwrap().approvals.is_empty());
        assert!(load(&path).unwrap().last_rejections.is_empty());
    }

    #[test]
    fn a_written_set_round_trips_sorted_and_unique() {
        let base = scratch("round-trip");
        let path = base.join(STATE_FILE);
        let state = PersistedState {
            disabled: set(&["b-plugin", "a-plugin", "b-plugin"]),
            ..PersistedState::default()
        };
        save(&path, &state).unwrap();
        let read = load(&path).unwrap();
        assert_eq!(read.disabled.iter().cloned().collect::<Vec<_>>(), vec!["a-plugin", "b-plugin"]);
    }

    #[test]
    fn approvals_and_rejections_round_trip() {
        let base = scratch("approval-round-trip");
        let path = base.join(STATE_FILE);
        let mut state = PersistedState::default();
        state.disabled.insert("off".to_string());
        state.approvals.insert("demo".to_string(), approval("demo", "approved").1);
        state.approvals.insert("revoked".to_string(), approval("revoked", "revoked").1);
        state.last_rejections.insert(
            "demo".to_string(),
            RejectionRecord {
                interface: "host.invoke".to_string(),
                service: Some("schedule".to_string()),
                method: Some("list".to_string()),
                capability: "schedule.write".to_string(),
                reason: "not_approved".to_string(),
                code: -32000,
                at: "2026-12-20T00:00:01Z".to_string(),
            },
        );
        save(&path, &state).unwrap();
        let read = load(&path).unwrap();
        assert_eq!(read, state);
    }

    #[test]
    fn an_old_state_file_without_new_fields_loads_empty_maps() {
        let base = scratch("old-shape");
        let path = base.join(STATE_FILE);
        std::fs::write(&path, r#"{"schema_version":1,"disabled":["a"]}"#).unwrap();
        let read = load(&path).unwrap();
        assert_eq!(read.disabled, set(&["a"]));
        assert!(read.approvals.is_empty());
        assert!(read.last_rejections.is_empty());
    }

    #[test]
    fn an_old_approval_without_content_hash_is_preserved_as_unavailable() {
        let base = scratch("old-approval");
        let path = base.join(STATE_FILE);
        std::fs::write(
            &path,
            r#"{"schema_version":1,"disabled":[],"approvals":{"demo":{"capabilities":["schedule.write"],"execution":"backend","approved_at":"yesterday","state":"approved"}}}"#,
        )
        .unwrap();
        let read = load(&path).unwrap();
        let record = &read.approvals["demo"];
        assert_eq!(record.content_hash, None);
        assert_eq!(record.state, "approved");
        assert_eq!(record.capabilities, vec!["schedule.write".to_string()]);
        assert_eq!(record.execution, "backend");
        assert_eq!(record.approved_at, "yesterday");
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
            r#"{"schema_version":1,"disabled":[],"approvals":[]}"#,
            r#"{"schema_version":1,"disabled":[],"last_rejections":"x"}"#,
            r#"{"schema_version":1,"disabled":[],"approvals":{"a":"x"}}"#,
        ] {
            std::fs::write(&path, content).unwrap();
            assert!(load(&path).is_err(), "accepted {content}");
        }
    }

    #[test]
    fn a_saved_file_leaves_no_temporary_behind() {
        let base = scratch("atomic");
        let path = base.join(STATE_FILE);
        save(
            &path,
            &PersistedState {
                disabled: set(&["a"]),
                ..PersistedState::default()
            },
        )
        .unwrap();
        save(
            &path,
            &PersistedState {
                disabled: set(&["a", "b"]),
                ..PersistedState::default()
            },
        )
        .unwrap();
        let leftovers: Vec<String> = std::fs::read_dir(&base)
            .unwrap()
            .flatten()
            .map(|entry| entry.file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(leftovers, vec![STATE_FILE.to_string()]);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600, "state file must be private to the user");
        }
        std::fs::remove_dir_all(&base).unwrap();
    }
}
