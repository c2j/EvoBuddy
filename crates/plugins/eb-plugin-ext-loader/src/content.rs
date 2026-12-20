//! Content-integrity hash for phase-2 approvals.
//!
//! Coverage (Spec#2 §6.6):
//! - `plugin.json` raw bytes;
//! - the whole `workbench.web_dir` tree recursively (directories, file types,
//!   normalized relative paths and file contents, dotfiles included);
//! - the `backend.command` file's raw bytes when the manifest declares a backend.
//!
//! Excluded by design (disclosed gap): interpreters, imported modules, data
//! files and plugin-root files outside `web_dir`.
//!
//! Hashing is streaming (constant memory) with explicit file-count and total
//! byte limits. Every covered file is opened `O_NOFOLLOW` and pinned by
//! `(dev, ino, btime)` before and after its read; any failure is reported as
//! "integrity unavailable" and never yields a partial digest.

use std::collections::HashSet;
use std::ffi::OsStr;
use std::fs::File;
use std::io::Read;
use std::path::{Path, PathBuf};

use sha2::{Digest, Sha256};
use unicode_normalization::UnicodeNormalization;

use crate::manifest::{Discovered, ExecutionTier};

/// Suggested bounds from Spec#2 §6.6.1. Exceeding either makes the content
/// integrity unavailable instead of truncating a hash.
pub const MAX_COVERED_FILES: usize = 10_000;
pub const MAX_COVERED_BYTES: u64 = 1024 * 1024 * 1024;
const STREAM_BUFFER: usize = 64 * 1024;

#[derive(Clone, Copy, Debug)]
pub(crate) struct IntegrityLimits {
    pub max_files: usize,
    pub max_total_bytes: u64,
}

impl Default for IntegrityLimits {
    fn default() -> Self {
        Self {
            max_files: MAX_COVERED_FILES,
            max_total_bytes: MAX_COVERED_BYTES,
        }
    }
}

/// `sha256:<hex>` of the manifest, web tree and backend command as seen now.
pub fn hash_plugin(discovered: &Discovered) -> Result<String, String> {
    hash_plugin_with_limits(discovered, IntegrityLimits::default())
}

pub(crate) fn hash_plugin_with_limits(
    discovered: &Discovered,
    limits: IntegrityLimits,
) -> Result<String, String> {
    let manifest = &discovered.manifest;
    let mut ctx = HashContext {
        hasher: Sha256::new(),
        limits,
        files: 0,
        entries: 0,
        total_bytes: 0,
    };
    ctx.hasher.update(b"evobuddy-plugin-content-v1\0");

    ctx.hasher.update(b"manifest\0");
    let manifest_path = discovered.root.join("plugin.json");
    let manifest_label = path_label(&encode_component_bytes(b"plugin.json"))?;
    ctx.hash_file(&manifest_path, &manifest_label, None)?;

    ctx.hasher.update(b"web\0");
    match manifest.workbench.as_ref() {
        Some(workbench) => ctx.hash_tree(&workbench.web_root)?,
        None => ctx.hasher.update(b"none\0"),
    }

    ctx.hasher.update(b"backend\0");
    match manifest.backend.as_ref() {
        Some(backend) if manifest.execution == ExecutionTier::Backend => {
            let label = path_label(&encode_component_bytes(b"command"))?;
            ctx.hash_file(&backend.command, &label, None)?;
        }
        _ => ctx.hasher.update(b"none\0"),
    }

    let digest = ctx.hasher.finalize();
    let mut out = String::with_capacity(7 + digest.len() * 2);
    out.push_str("sha256:");
    for byte in digest {
        use std::fmt::Write as _;
        let _ = write!(&mut out, "{byte:02x}");
    }
    Ok(out)
}

struct HashContext {
    hasher: Sha256,
    limits: IntegrityLimits,
    files: usize,
    entries: usize,
    total_bytes: u64,
}

impl HashContext {
    /// Encode a normalized path key unambiguously into the digest.
    fn hash_key(&mut self, key: &[u8]) {
        self.hasher.update((key.len() as u64).to_be_bytes());
        self.hasher.update(key);
    }

    fn reserve_file(&mut self, size: u64) -> Result<(), String> {
        if self.files >= self.limits.max_files {
            return Err(format!(
                "covered file count exceeds the limit of {}",
                self.limits.max_files
            ));
        }
        self.files += 1;
        let total = self
            .total_bytes
            .checked_add(size)
            .ok_or_else(|| "covered byte count overflow".to_string())?;
        if total > self.limits.max_total_bytes {
            return Err(format!(
                "covered byte total exceeds the limit of {} bytes",
                self.limits.max_total_bytes
            ));
        }
        self.total_bytes = total;
        Ok(())
    }

    fn reserve_entry(&mut self) -> Result<(), String> {
        let max_entries = self.limits.max_files.saturating_mul(2).saturating_add(2);
        if self.entries >= max_entries {
            return Err(format!(
                "covered tree entry count exceeds the limit of {max_entries}"
            ));
        }
        self.entries += 1;
        Ok(())
    }

    fn hash_file(
        &mut self,
        path: &Path,
        label: &[u8],
        expected: Option<&FileObjectId>,
    ) -> Result<(), String> {
        let mut file = open_nofollow(path)
            .map_err(|error| format!("cannot open {}: {error}", path.display()))?;
        let opened = file
            .metadata()
            .map_err(|error| format!("cannot stat {}: {error}", path.display()))?;
        if !opened.is_file() {
            return Err(format!("{} is not a regular file", path.display()));
        }
        reject_hardlink(&opened, path)?;
        let before = identity_of_fd(&file, &opened);
        if let Some(expected) = expected {
            if !same_object(&before, expected) {
                return Err(format!("{} was replaced before reading", path.display()));
            }
        }
        let declared_len = opened.len();
        self.reserve_file(declared_len)?;

        self.hasher.update(b"F");
        self.hash_key(label);
        self.hasher.update(declared_len.to_be_bytes());

        let mut buffer = vec![0u8; STREAM_BUFFER];
        let mut read_total: u64 = 0;
        loop {
            let read = file
                .read(&mut buffer)
                .map_err(|error| format!("cannot read {}: {error}", path.display()))?;
            if read == 0 {
                break;
            }
            read_total = read_total
                .checked_add(read as u64)
                .ok_or_else(|| "covered byte count overflow".to_string())?;
            if read_total > declared_len {
                return Err(format!("{} grew while hashing", path.display()));
            }
            self.hasher.update(&buffer[..read]);
        }
        if read_total != declared_len {
            return Err(format!("{} changed size while hashing", path.display()));
        }
        let after_meta = file
            .metadata()
            .map_err(|error| format!("cannot restat {}: {error}", path.display()))?;
        let after = identity_of_fd(&file, &after_meta);
        if !same_object(&before, &after) || after_meta.len() != declared_len {
            return Err(format!("{} changed identity while hashing", path.display()));
        }
        Ok(())
    }

    fn hash_tree(&mut self, root: &Path) -> Result<(), String> {
        let root_id = validate_directory(root, None)?;
        let mut entries: Vec<TreeEntry> = Vec::new();
        let mut seen_keys: HashSet<Vec<u8>> = HashSet::new();
        let mut seen_folded: HashSet<Vec<u8>> = HashSet::new();
        let mut pending: Vec<(PathBuf, Vec<u8>, Vec<u8>, FileObjectId)> =
            vec![(root.to_path_buf(), Vec::new(), Vec::new(), root_id)];

        while let Some((dir, key_prefix, fold_prefix, expected)) = pending.pop() {
            let current = validate_directory(&dir, Some(&expected))?;
            let _ = current;
            let read_dir = std::fs::read_dir(&dir)
                .map_err(|error| format!("cannot read directory {}: {error}", dir.display()))?;
            for item in read_dir {
                let item = item.map_err(|error| {
                    format!("cannot read entry in {}: {error}", dir.display())
                })?;
                let raw_name = item.file_name();
                let path = item.path();
                let (component, folded) = normalize_component(&raw_name)?;
                let mut key = key_prefix.clone();
                key.extend_from_slice(&component);
                let mut fold = fold_prefix.clone();
                fold.extend_from_slice(&folded);
                if !seen_keys.insert(key.clone()) {
                    return Err(format!(
                        "duplicate normalized path in covered tree: {}",
                        path.display()
                    ));
                }
                if !seen_folded.insert(fold.clone()) {
                    return Err(format!(
                        "duplicate case/NFC-aliased path in covered tree: {}",
                        path.display()
                    ));
                }
                let meta = std::fs::symlink_metadata(&path)
                    .map_err(|error| format!("cannot stat {}: {error}", path.display()))?;
                let file_type = meta.file_type();
                if file_type.is_symlink() {
                    return Err(format!("symlink is not allowed in covered tree: {}", path.display()));
                }
                if file_type.is_dir() {
                    self.reserve_entry()?;
                    let id = identity_of_path(&path, &meta);
                    entries.push(TreeEntry {
                        key: key.clone(),
                        kind: TreeKind::Directory,
                        path: path.clone(),
                        expected: id,
                    });
                    pending.push((path, key, fold, id));
                } else if file_type.is_file() {
                    self.reserve_entry()?;
                    let id = identity_of_path(&path, &meta);
                    entries.push(TreeEntry {
                        key,
                        kind: TreeKind::File,
                        path,
                        expected: id,
                    });
                } else {
                    return Err(format!(
                        "special file is not allowed in covered tree: {}",
                        path.display()
                    ));
                }
            }
            // Re-check the directory object after enumerating it.
            validate_directory(&dir, Some(&expected))?;
        }

        entries.sort_by(|left, right| left.key.cmp(&right.key));
        self.hasher.update((entries.len() as u64).to_be_bytes());
        for entry in entries {
            match entry.kind {
                TreeKind::Directory => {
                    self.hasher.update(b"D");
                    self.hash_key(&entry.key);
                }
                TreeKind::File => {
                    self.hash_file(&entry.path, &entry.key, Some(&entry.expected))?;
                }
            }
        }
        Ok(())
    }
}

struct TreeEntry {
    key: Vec<u8>,
    kind: TreeKind,
    path: PathBuf,
    expected: FileObjectId,
}

#[derive(Clone, Copy)]
enum TreeKind {
    Directory,
    File,
}

fn validate_directory(path: &Path, expected: Option<&FileObjectId>) -> Result<FileObjectId, String> {
    let meta = std::fs::symlink_metadata(path)
        .map_err(|error| format!("cannot stat directory {}: {error}", path.display()))?;
    if meta.file_type().is_symlink() || !meta.is_dir() {
        return Err(format!(
            "covered tree directory is missing or a symlink: {}",
            path.display()
        ));
    }
    let canonical = std::fs::canonicalize(path)
        .map_err(|error| format!("cannot canonicalize {}: {error}", path.display()))?;
    if canonical != path {
        // The discovered web_root is canonical; a different spelling means a
        // component was swapped for a link after discovery.
        return Err(format!(
            "covered tree directory changed spelling: {} vs {}",
            path.display(),
            canonical.display()
        ));
    }
    let id = identity_of_path(path, &meta);
    if let Some(expected) = expected {
        if !same_object(&id, expected) {
            return Err(format!("directory identity changed: {}", path.display()));
        }
    }
    Ok(id)
}

fn reject_hardlink(meta: &std::fs::Metadata, path: &Path) -> Result<(), String> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        if meta.nlink() > 1 {
            return Err(format!(
                "hard-linked file is not allowed in covered set: {}",
                path.display()
            ));
        }
    }
    #[cfg(not(unix))]
    let _ = (meta, path);
    Ok(())
}

/// Encode one path component into a collision-free key. Components are
/// length-prefixed; a POSIX backslash stays a literal byte inside its
/// component and is never rewritten into a separator.
fn encode_component_bytes(bytes: &[u8]) -> Vec<u8> {
    // Tag 0x01: NFC UTF-8; 0x02: raw non-UTF-8 bytes.
    let mut out = Vec::with_capacity(5 + bytes.len());
    out.push(0x01);
    out.extend_from_slice(&(bytes.len() as u32).to_be_bytes());
    out.extend_from_slice(bytes);
    out
}

fn normalize_component(raw: &OsStr) -> Result<(Vec<u8>, Vec<u8>), String> {
    let bytes = os_str_bytes(raw)?;
    match std::str::from_utf8(&bytes) {
        Ok(text) => {
            let normalized: String = text.nfc().collect();
            if windows_unsafe_component(&normalized) {
                return Err(format!(
                    "path component '{normalized}' is not portable (Windows reserved name/trailing dot or space)"
                ));
            }
            let folded = normalized.to_lowercase();
            let key = encode_tagged(0x01, normalized.as_bytes());
            let fold_key = encode_tagged(0x03, folded.as_bytes());
            Ok((key, fold_key))
        }
        Err(_) => {
            // A non-UTF-8 POSIX name is legal and must not be rewritten. Keep
            // the raw bytes; ASCII case-folding is only for collision checks.
            let folded: Vec<u8> = bytes.iter().map(u8::to_ascii_lowercase).collect();
            let key = encode_tagged(0x02, &bytes);
            let fold_key = encode_tagged(0x04, &folded);
            Ok((key, fold_key))
        }
    }
}

fn encode_tagged(tag: u8, bytes: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(5 + bytes.len());
    out.push(tag);
    out.extend_from_slice(&(bytes.len() as u32).to_be_bytes());
    out.extend_from_slice(bytes);
    out
}

fn windows_unsafe_component(component: &str) -> bool {
    if component.ends_with('.') || component.ends_with(' ') {
        return true;
    }
    let stem = component.split('.').next().unwrap_or("");
    let upper = stem.to_ascii_uppercase();
    if matches!(upper.as_str(), "CON" | "PRN" | "AUX" | "NUL") {
        return true;
    }
    let bytes = upper.as_bytes();
    bytes.len() == 4
        && (upper.starts_with("COM") || upper.starts_with("LPT"))
        && (b'1'..=b'9').contains(&bytes[3])
}

fn path_label(key_component: &[u8]) -> Result<Vec<u8>, String> {
    // Manifest/backend labels use the same single-component encoding as tree
    // paths so sections cannot collide with each other.
    if key_component.len() < 5 {
        return Err("internal label encoding failed".to_string());
    }
    Ok(key_component.to_vec())
}

#[cfg(unix)]
fn os_str_bytes(raw: &OsStr) -> Result<Vec<u8>, String> {
    use std::os::unix::ffi::OsStrExt;
    Ok(raw.as_bytes().to_vec())
}

#[cfg(not(unix))]
fn os_str_bytes(raw: &OsStr) -> Result<Vec<u8>, String> {
    raw.to_str()
        .map(|text| text.as_bytes().to_vec())
        .ok_or_else(|| "path name cannot be represented as UTF-8".to_string())
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct FileObjectId {
    dev: u64,
    ino: u64,
    btime: u64,
}

/// Object identity is `(dev, ino, btime)`; `btime == 0` is weak identity and
/// falls back to `(dev, ino)`. mtime/size are never used as identity evidence.
fn same_object(left: &FileObjectId, right: &FileObjectId) -> bool {
    left.dev == right.dev
        && left.ino == right.ino
        && (left.btime == right.btime || left.btime == 0 || right.btime == 0)
}

#[cfg(unix)]
fn open_nofollow(path: &Path) -> std::io::Result<File> {
    use std::os::unix::fs::OpenOptionsExt;
    let mut options = std::fs::OpenOptions::new();
    options.read(true);
    options.custom_flags(open_flags());
    options.open(path)
}

#[cfg(not(unix))]
fn open_nofollow(path: &Path) -> std::io::Result<File> {
    let meta = std::fs::symlink_metadata(path)?;
    if meta.file_type().is_symlink() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::Other,
            "symlink not allowed",
        ));
    }
    File::open(path)
}

#[cfg(all(unix, any(target_os = "linux", target_os = "android")))]
fn open_flags() -> i32 {
    // O_NONBLOCK | O_NOFOLLOW
    0o4000 | 0o400000
}

#[cfg(all(
    unix,
    any(
        target_os = "macos",
        target_os = "ios",
        target_os = "freebsd",
        target_os = "netbsd",
        target_os = "openbsd",
        target_os = "dragonfly"
    )
))]
fn open_flags() -> i32 {
    // O_NONBLOCK | O_NOFOLLOW
    0x0004 | 0x0100
}

#[cfg(all(
    unix,
    not(any(
        target_os = "linux",
        target_os = "android",
        target_os = "macos",
        target_os = "ios",
        target_os = "freebsd",
        target_os = "netbsd",
        target_os = "openbsd",
        target_os = "dragonfly"
    ))
))]
fn open_flags() -> i32 {
    0
}

#[cfg(unix)]
fn identity_of_path(path: &Path, meta: &std::fs::Metadata) -> FileObjectId {
    use std::os::unix::fs::MetadataExt;
    FileObjectId {
        dev: meta.dev(),
        ino: meta.ino(),
        btime: btime_of_path(path, meta),
    }
}

#[cfg(not(unix))]
fn identity_of_path(_path: &Path, meta: &std::fs::Metadata) -> FileObjectId {
    FileObjectId {
        dev: 0,
        ino: 0,
        btime: 0,
    }
    .with_len_hint(meta)
}

#[cfg(not(unix))]
impl FileObjectId {
    fn with_len_hint(self, _meta: &std::fs::Metadata) -> Self {
        self
    }
}

fn identity_of_fd(file: &File, meta: &std::fs::Metadata) -> FileObjectId {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        FileObjectId {
            dev: meta.dev(),
            ino: meta.ino(),
            btime: btime_of_fd(file, meta),
        }
    }
    #[cfg(not(unix))]
    {
        let _ = (file, meta);
        FileObjectId {
            dev: 0,
            ino: 0,
            btime: 0,
        }
    }
}

#[cfg(all(target_os = "linux", any(target_env = "gnu", target_env = "musl")))]
fn btime_of_path(path: &Path, _meta: &std::fs::Metadata) -> u64 {
    use std::os::unix::ffi::OsStrExt;
    let Ok(c_path) = std::ffi::CString::new(path.as_os_str().as_bytes()) else {
        return 0;
    };
    unsafe {
        let mut stx: libc::statx = std::mem::zeroed();
        let rc = libc::statx(
            libc::AT_FDCWD,
            c_path.as_ptr(),
            0,
            libc::STATX_BASIC_STATS | libc::STATX_BTIME,
            &mut stx,
        );
        if rc != 0 || stx.stx_mask & libc::STATX_BTIME == 0 {
            return 0;
        }
        stx.stx_btime.tv_sec as u64 * 1_000_000_000 + stx.stx_btime.tv_nsec as u64
    }
}

#[cfg(all(target_os = "linux", any(target_env = "gnu", target_env = "musl")))]
fn btime_of_fd(file: &File, _meta: &std::fs::Metadata) -> u64 {
    use std::os::unix::io::AsRawFd;
    let empty = b"\0";
    unsafe {
        let mut stx: libc::statx = std::mem::zeroed();
        let rc = libc::statx(
            file.as_raw_fd(),
            empty.as_ptr() as *const libc::c_char,
            libc::AT_EMPTY_PATH,
            libc::STATX_BTIME,
            &mut stx,
        );
        if rc != 0 || stx.stx_mask & libc::STATX_BTIME == 0 {
            return 0;
        }
        stx.stx_btime.tv_sec as u64 * 1_000_000_000 + stx.stx_btime.tv_nsec as u64
    }
}

#[cfg(target_vendor = "apple")]
fn btime_of_path(_path: &Path, meta: &std::fs::Metadata) -> u64 {
    use std::os::macos::fs::MetadataExt;
    (meta.st_birthtime() as u64) * 1_000_000_000 + meta.st_birthtime_nsec() as u64
}

#[cfg(target_vendor = "apple")]
fn btime_of_fd(_file: &File, meta: &std::fs::Metadata) -> u64 {
    btime_of_path(Path::new(""), meta)
}

#[cfg(all(
    unix,
    not(all(target_os = "linux", any(target_env = "gnu", target_env = "musl"))),
    not(target_vendor = "apple")
))]
fn btime_of_path(_path: &Path, _meta: &std::fs::Metadata) -> u64 {
    0
}

#[cfg(all(
    unix,
    not(all(target_os = "linux", any(target_env = "gnu", target_env = "musl"))),
    not(target_vendor = "apple")
))]
fn btime_of_fd(_file: &File, _meta: &std::fs::Metadata) -> u64 {
    0
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::manifest;

    fn scratch(tag: &str) -> PathBuf {
        let base = std::env::temp_dir().join(format!(
            "eb-content-{}-{tag}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(&base).unwrap();
        base
    }

    fn write_plugin(base: &Path, manifest_text: &str) -> manifest::Discovered {
        let root = base.join("plugin");
        std::fs::create_dir_all(root.join("web")).unwrap();
        std::fs::create_dir_all(root.join("backend")).unwrap();
        std::fs::write(root.join("web").join("index.html"), "<h1>ok</h1>").unwrap();
        std::fs::write(root.join("backend").join("run.sh"), "#!/bin/sh\necho ok\n").unwrap();
        std::fs::write(root.join("plugin.json"), manifest_text).unwrap();
        manifest::parse(&root, manifest_text).unwrap()
    }

    const MANIFEST: &str = r#"{
        "schema_version": 1,
        "id": "content-plugin",
        "version": "1.0.0",
        "capabilities": ["schedule.write"],
        "execution": "backend",
        "workbench": {"web_dir": "web"},
        "backend": {"command": "backend/run.sh"}
    }"#;

    #[test]
    fn hash_is_stable_and_changes_when_any_covered_bytes_change() {
        let base = scratch("stable");
        let discovered = write_plugin(&base, MANIFEST);
        let first = hash_plugin(&discovered).unwrap();
        assert!(first.starts_with("sha256:"));
        assert_eq!(first.len(), 7 + 64);
        assert_eq!(first, hash_plugin(&discovered).unwrap());

        // dotfile inside web_dir is covered
        std::fs::write(discovered.manifest.workbench.as_ref().unwrap().web_root.join(".env"), "x").unwrap();
        let with_dotfile = hash_plugin(&discovered).unwrap();
        assert_ne!(first, with_dotfile);

        // backend command bytes are covered
        std::fs::write(discovered.manifest.backend.as_ref().unwrap().command.clone(), "#!/bin/sh\necho changed\n").unwrap();
        let with_backend = hash_plugin(&discovered).unwrap();
        assert_ne!(with_dotfile, with_backend);

        // plugin.json raw bytes are covered (whitespace/order counts too)
        let reordered = MANIFEST.replace(
            "\"capabilities\": [\"schedule.write\"],",
            "\"capabilities\":  [\"schedule.write\"],",
        );
        std::fs::write(discovered.root.join("plugin.json"), &reordered).unwrap();
        assert_ne!(with_backend, hash_plugin(&discovered).unwrap());
    }

    #[test]
    fn hash_of_same_tree_at_different_absolute_roots_is_identical() {
        let one = write_plugin(&scratch("root-one"), MANIFEST);
        let two = write_plugin(&scratch("root-two"), MANIFEST);
        assert_eq!(hash_plugin(&one).unwrap(), hash_plugin(&two).unwrap());
    }

    #[test]
    fn symlink_in_web_tree_is_unavailable() {
        let base = scratch("symlink");
        let discovered = write_plugin(&base, MANIFEST);
        let root = discovered.manifest.workbench.as_ref().unwrap().web_root.clone();
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink("/etc/hosts", root.join("leak")).unwrap();
            let error = hash_plugin(&discovered).unwrap_err();
            assert!(error.contains("symlink"), "{error}");
        }
    }

    #[cfg(unix)]
    #[test]
    fn special_file_in_web_tree_is_unavailable() {
        let base = scratch("fifo");
        let discovered = write_plugin(&base, MANIFEST);
        let root = discovered.manifest.workbench.as_ref().unwrap().web_root.clone();
        let fifo = root.join("pipe");
        let status = std::process::Command::new("mkfifo")
            .arg(&fifo)
            .status()
            .expect("mkfifo");
        assert!(status.success());
        let error = hash_plugin(&discovered).unwrap_err();
        assert!(error.contains("special file"), "{error}");
    }

    #[test]
    fn hardlink_in_web_tree_is_unavailable() {
        let base = scratch("hardlink");
        let discovered = write_plugin(&base, MANIFEST);
        let root = discovered.manifest.workbench.as_ref().unwrap().web_root.clone();
        #[cfg(unix)]
        {
            let outside = base.join("outside.txt");
            std::fs::write(&outside, "outside").unwrap();
            std::fs::hard_link(&outside, root.join("linked.txt")).unwrap();
            let error = hash_plugin(&discovered).unwrap_err();
            assert!(error.contains("hard-linked"), "{error}");
        }
    }

    #[test]
    fn file_count_and_byte_limits_fail_closed() {
        let base = scratch("limits");
        let discovered = write_plugin(&base, MANIFEST);
        let error = hash_plugin_with_limits(
            &discovered,
            IntegrityLimits {
                max_files: 1,
                max_total_bytes: MAX_COVERED_BYTES,
            },
        )
        .unwrap_err();
        assert!(error.contains("limit"), "{error}");

        let error = hash_plugin_with_limits(
            &discovered,
            IntegrityLimits {
                max_files: MAX_COVERED_FILES,
                max_total_bytes: 4,
            },
        )
        .unwrap_err();
        assert!(error.contains("limit"), "{error}");
    }

    #[test]
    fn path_normalization_is_unambiguous_and_fails_closed_on_aliases() {
        // NFC and NFD spellings of "é" normalize to the same key.
        let nfc = normalize_component(OsStr::new("\u{00e9}")).unwrap();
        let nfd = normalize_component(OsStr::new("e\u{0301}")).unwrap();
        assert_eq!(nfc.0, nfd.0);
        assert_eq!(nfc.1, nfd.1);
        // Case aliases collide in the folded key.
        let upper = normalize_component(OsStr::new("A")).unwrap();
        let lower = normalize_component(OsStr::new("a")).unwrap();
        assert_ne!(upper.0, lower.0);
        assert_eq!(upper.1, lower.1);
        // Backslash is a literal byte, not a separator, and is kept verbatim.
        let backslash = normalize_component(OsStr::new("a\\b")).unwrap();
        assert_ne!(backslash.0, normalize_component(OsStr::new("a")).unwrap().0);
        assert!(backslash.0.windows(1).any(|window| window == b"\\"));
        // Windows reserved names and trailing dot/space fail closed.
        for bad in ["CON", "con.txt", "NUL", "COM1", "lpt9.js", "a.", "a "] {
            assert!(
                normalize_component(OsStr::new(bad)).is_err(),
                "accepted unsafe component {bad}"
            );
        }
    }

    #[test]
    fn hash_covers_tree_shape_additions_deletions_and_renames() {
        let base = scratch("shape");
        let discovered = write_plugin(&base, MANIFEST);
        let root = discovered.manifest.workbench.as_ref().unwrap().web_root.clone();
        let initial = hash_plugin(&discovered).unwrap();

        std::fs::create_dir_all(root.join("nested")).unwrap();
        let with_empty_dir = hash_plugin(&discovered).unwrap();
        assert_ne!(initial, with_empty_dir, "empty directory must be hashed");

        std::fs::write(root.join("nested/page.js"), "console.log(1);").unwrap();
        let with_file = hash_plugin(&discovered).unwrap();
        assert_ne!(with_empty_dir, with_file);

        std::fs::rename(root.join("nested/page.js"), root.join("nested/other.js")).unwrap();
        let renamed = hash_plugin(&discovered).unwrap();
        assert_ne!(with_file, renamed, "relative path must be hashed");

        std::fs::remove_file(root.join("nested/other.js")).unwrap();
        assert_eq!(hash_plugin(&discovered).unwrap(), with_empty_dir);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn case_aliased_files_in_covered_tree_are_unavailable() {
        let base = scratch("case-alias");
        let discovered = write_plugin(&base, MANIFEST);
        let root = discovered.manifest.workbench.as_ref().unwrap().web_root.clone();
        std::fs::write(root.join("Page.html"), "one").unwrap();
        // Preserve the error if the underlying filesystem is case-insensitive.
        match std::fs::write(root.join("page.html"), "two") {
            Ok(()) => {
                let error = hash_plugin(&discovered).unwrap_err();
                assert!(error.contains("case/NFC-aliased"), "{error}");
            }
            Err(error) => panic!("Linux CI filesystem should allow alias files: {error}"),
        }
    }

    #[cfg(unix)]
    #[test]
    fn backslash_file_name_is_hashed_without_rewriting() {
        let base = scratch("backslash");
        let discovered = write_plugin(&base, MANIFEST);
        let root = discovered.manifest.workbench.as_ref().unwrap().web_root.clone();
        std::fs::write(root.join("a\\b.txt"), "one").unwrap();
        let first = hash_plugin(&discovered).unwrap();
        std::fs::write(root.join("a\\b.txt"), "two").unwrap();
        assert_ne!(first, hash_plugin(&discovered).unwrap());
    }
}
