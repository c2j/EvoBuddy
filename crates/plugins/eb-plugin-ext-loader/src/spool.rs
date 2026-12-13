//! File references for payloads too large to inline in an NDJSON frame.
//!
//! Any frame member may be replaced by `{"$eb_file": {"path", "bytes"}}`.
//! The writer spills the real JSON into `<data_dir>/spool/` and the reader
//! inlines it back after checking that the path stays inside *its own* spool
//! dir, that the file is a regular file, that its length matches the declared
//! `bytes` (a half-written file is rejected rather than parsed) and that it
//! stays under [`MAX_SPOOL_BYTES`]. Frames therefore stay far below
//! [`crate::runtime::MAX_FRAME`] however large the payload is.
//!
//! A reference is read once: the file is deleted after a successful read.
//! Anything left behind — an undelivered spill, a payload that never got
//! claimed, a crashed session — is collected by [`sweep`].

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, SystemTime};

use serde_json::{json, Map, Value};

/// Serialized payloads above this travel as a file reference.
pub const INLINE_LIMIT: usize = 1024 * 1024;
/// Hard cap on one spooled payload, checked before it is read into memory.
pub const MAX_SPOOL_BYTES: u64 = 64 * 1024 * 1024;
/// A spool file older than this is treated as abandoned and swept.
pub const SPOOL_TTL: Duration = Duration::from_secs(10 * 60);

/// The one member key that marks a reference object.
pub const REF_KEY: &str = "$eb_file";

pub fn spool_dir(data_dir: &Path) -> PathBuf {
    data_dir.join("spool")
}

pub fn ensure(dir: &Path) -> Result<(), String> {
    std::fs::create_dir_all(dir)
        .map_err(|error| format!("cannot create spool dir {}: {error}", dir.display()))
}

/// Inline `value` when it is small, otherwise spill it and return the
/// reference that stands in for it.
pub fn maybe_spill(dir: &Path, value: Value) -> Result<Value, String> {
    let text = serde_json::to_string(&value)
        .map_err(|error| format!("cannot serialize payload: {error}"))?;
    if text.len() <= INLINE_LIMIT {
        return Ok(value);
    }
    ensure(dir)?;
    let path = dir.join(unique_name());
    std::fs::write(&path, text.as_bytes())
        .map_err(|error| format!("cannot write spool file {}: {error}", path.display()))?;
    Ok(json!({ REF_KEY: { "path": path, "bytes": text.len() } }))
}

/// Replace every reference inside `value` with the referenced JSON.
pub fn resolve(dir: &Path, value: Value) -> Result<Value, String> {
    resolve_with(dir, value, MAX_SPOOL_BYTES)
}

/// [`resolve`] with an explicit size cap, so the limit is testable without
/// writing a payload that large.
pub fn resolve_with(dir: &Path, value: Value, max_bytes: u64) -> Result<Value, String> {
    match value {
        Value::Object(members) => {
            if members.contains_key(REF_KEY) {
                return read_reference(dir, &members, max_bytes);
            }
            let mut resolved = Map::new();
            for (key, member) in members {
                resolved.insert(key, resolve_with(dir, member, max_bytes)?);
            }
            Ok(Value::Object(resolved))
        }
        Value::Array(items) => items
            .into_iter()
            .map(|item| resolve_with(dir, item, max_bytes))
            .collect::<Result<Vec<_>, _>>()
            .map(Value::Array),
        other => Ok(other),
    }
}

/// Whether a reference appears anywhere inside `value`. A caller that may not
/// resolve references — a handshake without `file.ref` — can refuse the frame
/// up front instead of silently carrying a pointer nobody will open.
pub fn has_reference(value: &Value) -> bool {
    match value {
        Value::Object(members) => {
            members.contains_key(REF_KEY) || members.values().any(has_reference)
        }
        Value::Array(items) => items.iter().any(has_reference),
        _ => false,
    }
}

fn read_reference(dir: &Path, members: &Map<String, Value>, max_bytes: u64) -> Result<Value, String> {
    if members.len() != 1 {
        return Err(format!("malformed {REF_KEY} reference: unexpected extra members"));
    }
    let body = members
        .get(REF_KEY)
        .and_then(Value::as_object)
        .ok_or_else(|| format!("malformed {REF_KEY} reference: expected an object"))?;
    let path = body
        .get("path")
        .and_then(Value::as_str)
        .ok_or_else(|| format!("malformed {REF_KEY} reference: missing path"))?;
    let bytes = body
        .get("bytes")
        .and_then(Value::as_u64)
        .ok_or_else(|| format!("malformed {REF_KEY} reference: missing bytes"))?;
    let root = dir
        .canonicalize()
        .map_err(|error| format!("spool dir {} is unusable: {error}", dir.display()))?;
    // canonicalize resolves symlinks, so a link pointing out of the spool is
    // caught by the containment check rather than followed.
    let full = Path::new(path)
        .canonicalize()
        .map_err(|error| format!("cannot resolve {REF_KEY} path {path}: {error}"))?;
    if !full.starts_with(&root) {
        return Err(format!("{REF_KEY} path {path} is outside the spool dir"));
    }
    let meta = std::fs::metadata(&full)
        .map_err(|error| format!("cannot stat {REF_KEY} path {path}: {error}"))?;
    if !meta.is_file() {
        return Err(format!("{REF_KEY} path {path} is not a regular file"));
    }
    if meta.len() != bytes {
        return Err(format!(
            "{REF_KEY} path {path} is {} bytes, the frame declared {bytes}",
            meta.len()
        ));
    }
    if meta.len() > max_bytes {
        return Err(format!(
            "{REF_KEY} payload {path} is {} bytes, the limit is {max_bytes}",
            meta.len()
        ));
    }
    let text = std::fs::read_to_string(&full)
        .map_err(|error| format!("cannot read {REF_KEY} path {path}: {error}"))?;
    let value: Value = serde_json::from_str(&text)
        .map_err(|error| format!("{REF_KEY} payload {path} is not JSON: {error}"))?;
    std::fs::remove_file(&full)
        .map_err(|error| format!("cannot remove spool file {path}: {error}"))?;
    Ok(value)
}

/// Drop the files behind every reference inside `value`. Best effort: an
/// undelivered spill is swept once it ages out.
pub fn discard(dir: &Path, value: &Value) {
    let members = match value {
        Value::Object(members) => members,
        Value::Array(items) => {
            for item in items {
                discard(dir, item);
            }
            return;
        }
        _ => return,
    };
    if members.contains_key(REF_KEY) {
        let Some(path) = members
            .get(REF_KEY)
            .and_then(Value::as_object)
            .and_then(|body| body.get("path"))
            .and_then(Value::as_str)
        else {
            return;
        };
        let (Ok(root), Ok(full)) = (dir.canonicalize(), Path::new(path).canonicalize()) else {
            return;
        };
        if full.starts_with(&root) {
            let _ = std::fs::remove_file(full);
        }
        return;
    }
    for member in members.values() {
        discard(dir, member);
    }
}

/// Remove every spool file older than `ttl`.
pub fn sweep(dir: &Path, ttl: Duration) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    let now = SystemTime::now();
    for entry in entries.flatten() {
        let Ok(meta) = entry.metadata() else {
            continue;
        };
        if !meta.is_file() {
            continue;
        }
        let age = meta
            .modified()
            .ok()
            .and_then(|modified| now.duration_since(modified).ok())
            .unwrap_or_default();
        if age >= ttl {
            let _ = std::fs::remove_file(entry.path());
        }
    }
}

fn unique_name() -> String {
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let nanos = SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .map(|elapsed| elapsed.as_nanos())
        .unwrap_or_default();
    let count = COUNTER.fetch_add(1, Ordering::Relaxed);
    format!("{:x}-{:x}-{:x}.json", std::process::id(), nanos, count)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicUsize;

    fn temp_dir(label: &str) -> PathBuf {
        static COUNTER: AtomicUsize = AtomicUsize::new(0);
        let dir = std::env::temp_dir().join(format!(
            "eb-spool-{label}-{}-{}",
            std::process::id(),
            COUNTER.fetch_add(1, Ordering::SeqCst)
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir.canonicalize().unwrap()
    }

    fn big_string(len: usize) -> Value {
        json!({ "blob": "a".repeat(len) })
    }

    #[test]
    fn small_payloads_stay_inline() {
        let dir = temp_dir("inline");
        let value = json!({ "cmd": "ping" });
        let spilled = maybe_spill(&dir, value.clone()).unwrap();
        assert_eq!(spilled, value);
        assert!(std::fs::read_dir(&dir).unwrap().next().is_none());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn large_payload_round_trips_and_the_file_is_claimed() {
        let dir = temp_dir("round-trip");
        let value = big_string(INLINE_LIMIT + 1024);
        let reference = maybe_spill(&dir, value.clone()).unwrap();
        let path = reference[REF_KEY]["path"].as_str().unwrap().to_string();
        assert!(Path::new(&path).is_file());
        let resolved = resolve(&dir, reference).unwrap();
        assert_eq!(resolved, value);
        // Read-once: the reader owns the file after inlining it.
        assert!(!Path::new(&path).exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn references_nested_in_a_frame_are_resolved() {
        let dir = temp_dir("nested");
        let payload = big_string(INLINE_LIMIT + 16);
        let reference = maybe_spill(&dir, payload.clone()).unwrap();
        let frame = json!({
            "jsonrpc": "2.0",
            "id": 7,
            "result": { "inner": [reference, "kept"] }
        });
        let resolved = resolve(&dir, frame).unwrap();
        assert_eq!(resolved["result"]["inner"][0], payload);
        assert_eq!(resolved["result"]["inner"][1], json!("kept"));
        assert_eq!(resolved["id"], json!(7));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_reference_is_detected_without_resolving_it() {
        let nested = json!({ "result": [json!({ REF_KEY: { "path": "/x", "bytes": 1 } })] });
        assert!(has_reference(&nested));
        assert!(!has_reference(&json!({ "result": { "path": "/x" } })));
        assert!(!has_reference(&json!(["plain", 42])));
    }

    #[test]
    fn a_path_outside_the_spool_is_rejected() {
        let dir = temp_dir("outside");
        let outside = temp_dir("outside-target");
        let victim = outside.join("secret.json");
        std::fs::write(&victim, "{\"leaked\":true}").unwrap();
        let reference = json!({ REF_KEY: { "path": victim, "bytes": 15 } });
        let error = resolve(&dir, reference).unwrap_err();
        assert!(error.contains("outside the spool dir"), "{error}");
        assert!(victim.is_file(), "a rejected reference must not consume the file");
        let _ = std::fs::remove_dir_all(&dir);
        let _ = std::fs::remove_dir_all(&outside);
    }

    #[cfg(unix)]
    #[test]
    fn a_symlink_out_of_the_spool_is_rejected() {
        let dir = temp_dir("symlink");
        let outside = temp_dir("symlink-target");
        let victim = outside.join("secret.json");
        std::fs::write(&victim, "{\"leaked\":true}").unwrap();
        let link = dir.join("link.json");
        std::os::unix::fs::symlink(&victim, &link).unwrap();
        let reference = json!({ REF_KEY: { "path": link, "bytes": 15 } });
        let error = resolve(&dir, reference).unwrap_err();
        assert!(error.contains("outside the spool dir"), "{error}");
        let _ = std::fs::remove_dir_all(&dir);
        let _ = std::fs::remove_dir_all(&outside);
    }

    #[test]
    fn a_half_written_file_is_rejected_and_left_for_the_writer() {
        let dir = temp_dir("half-written");
        let path = dir.join("inflight.json");
        std::fs::write(&path, "{\"partial\"").unwrap();
        // The writer is still appending: the declared length is ahead of disk.
        let reference = json!({ REF_KEY: { "path": path, "bytes": 4096 } });
        let error = resolve(&dir, reference).unwrap_err();
        assert!(error.contains("declared 4096"), "{error}");
        assert!(path.is_file(), "a concurrent writer's file must survive");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_payload_over_the_cap_is_rejected_without_reading_it() {
        let dir = temp_dir("oversized");
        let path = dir.join("huge.json");
        let text = format!("{{\"blob\":\"{}\"}}", "a".repeat(4096));
        std::fs::write(&path, &text).unwrap();
        let reference = json!({ REF_KEY: { "path": path, "bytes": text.len() } });
        let error = resolve_with(&dir, reference, 1024).unwrap_err();
        assert!(error.contains("the limit is 1024"), "{error}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn malformed_references_are_rejected() {
        let dir = temp_dir("malformed");
        for reference in [
            json!({ REF_KEY: "not-an-object" }),
            json!({ REF_KEY: { "bytes": 3 } }),
            json!({ REF_KEY: { "path": "/tmp/x" } }),
            json!({ REF_KEY: { "path": "/tmp/x", "bytes": 3 }, "extra": 1 }),
        ] {
            let error = resolve(&dir, reference).unwrap_err();
            assert!(error.contains("malformed"), "{error}");
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn sweep_drops_expired_files_and_keeps_fresh_ones() {
        let dir = temp_dir("sweep");
        let stale = dir.join("stale.json");
        let fresh = dir.join("fresh.json");
        std::fs::write(&stale, "{}").unwrap();
        std::fs::write(&fresh, "{}").unwrap();
        let expired = SystemTime::now() - SPOOL_TTL - Duration::from_secs(60);
        std::fs::File::options()
            .write(true)
            .open(&stale)
            .unwrap()
            .set_modified(expired)
            .unwrap();
        sweep(&dir, SPOOL_TTL);
        assert!(!stale.exists(), "an expired spool file must be swept");
        assert!(fresh.is_file(), "a fresh spool file must survive");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn concurrent_spills_stay_independent() {
        let dir = temp_dir("concurrent");
        let threads: Vec<_> = (0..8)
            .map(|index| {
                let dir = dir.clone();
                std::thread::spawn(move || {
                    let value = json!({ "index": index, "blob": "a".repeat(INLINE_LIMIT + index) });
                    let reference = maybe_spill(&dir, value.clone()).unwrap();
                    let resolved = resolve(&dir, reference).unwrap();
                    assert_eq!(resolved, value);
                })
            })
            .collect();
        for thread in threads {
            thread.join().unwrap();
        }
        assert!(
            std::fs::read_dir(&dir).unwrap().next().is_none(),
            "every claimed reference must leave the spool empty"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn discard_removes_only_a_spill_inside_the_spool() {
        let dir = temp_dir("discard");
        let outside = temp_dir("discard-target");
        let victim = outside.join("keep.json");
        std::fs::write(&victim, "{}").unwrap();
        let spilled = maybe_spill(&dir, big_string(INLINE_LIMIT + 8)).unwrap();
        discard(&dir, &spilled);
        assert!(std::fs::read_dir(&dir).unwrap().next().is_none());
        discard(&dir, &json!({ REF_KEY: { "path": victim, "bytes": 2 } }));
        assert!(victim.is_file(), "discard must not reach outside the spool");
        let _ = std::fs::remove_dir_all(&dir);
        let _ = std::fs::remove_dir_all(&outside);
    }
}
