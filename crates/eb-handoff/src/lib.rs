use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::{HashMap, HashSet};
use std::fmt;
use std::fs::{File, Metadata};
use std::io::Read;
use std::path::{Path, PathBuf};
use std::time::SystemTime;
use unicode_normalization::UnicodeNormalization;

mod archive;
mod barrier;
mod package;

pub use archive::{
    unpack_package, verify_package, write_package, PackageIdentity, PackageInputs, PackagedHandoff,
    UnpackedPackage, ARCHIVE_FORMAT_VERSION, ARCHIVE_MAGIC,
};
pub use barrier::{
    is_valid_capture_id, BarrierCategory, BarrierError, BarrierRecord, BarrierSession, CaptureId,
    CaptureIdIssuer, EventsBinding, ProviderStateBinding, SealedBarrier, WorkspaceBinding,
};
pub use package::{
    category_digest, metadata_paths, validate_events_segment, validate_provider_state_meta,
    ArtifactEntry, CategoryDisposition, CategoryRecord, EventCoverage, EventRecord, EventsSegment,
    PackageCategory, PackageError, PackageManifest, PackageReview, PackageValidationError,
    ProviderStateMeta, ResourceLimits, ReviewNotice, SecretRef, TaskPolicy, TaskState,
    ARTIFACTS_PATH, EVENTS_PATH, MAX_CATEGORY_METADATA_BYTES, PACKAGE_SCHEMA_VERSION, POLICY_PATH,
    PROVIDER_CHECKPOINT_PATH, PROVIDER_META_PATH, SECRET_REFS_PATH, TASK_STATE_PATH,
};

pub const SCHEMA_VERSION: u32 = 1;

/// Byte ceiling applied to an encoded manifest before it is parsed, so an
/// untrusted payload cannot be expanded into memory ahead of every other limit.
pub const MAX_MANIFEST_BYTES: usize = 64 * 1024 * 1024;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HandoffManifest {
    pub schema_version: u32,
    pub task_id: String,
    pub execution_id: String,
    pub migration_id: String,
    pub source_platform: String,
    pub image_digest: String,
    pub agent_id: String,
    pub agent_version: String,
    pub files: Vec<FileEntry>,
    pub deleted_paths: Vec<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FileEntry {
    pub path: String,
    pub size: u64,
    pub sha256: String,
    pub executable: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ValidationLimits {
    pub max_files: usize,
    pub max_file_size: u64,
    pub max_total_size: u64,
}

impl Default for ValidationLimits {
    fn default() -> Self {
        Self {
            max_files: 100_000,
            max_file_size: 4 * 1024 * 1024 * 1024,
            max_total_size: 64 * 1024 * 1024 * 1024,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ValidationError {
    UnsupportedSchema(u32),
    MissingField(&'static str),
    InvalidDigest(String),
    InvalidPath(String),
    DuplicatePath(String),
    ConflictingDeletedPath {
        deleted: String,
        file: String,
    },
    TooManyFiles {
        actual: usize,
        limit: usize,
    },
    FileTooLarge {
        path: String,
        actual: u64,
        limit: u64,
    },
    PackageTooLarge {
        actual: u64,
        limit: u64,
    },
    SizeOverflow,
    ContentSizeMismatch {
        path: String,
        expected: u64,
        actual: u64,
    },
    ContentHashMismatch {
        path: String,
    },
}

impl fmt::Display for ValidationError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::UnsupportedSchema(version) => write!(f, "unsupported schema version {version}"),
            Self::MissingField(field) => write!(f, "missing required field {field}"),
            Self::InvalidDigest(value) => write!(f, "invalid sha256 digest {value:?}"),
            Self::InvalidPath(path) => write!(f, "invalid logical path {path:?}"),
            Self::DuplicatePath(path) => {
                write!(f, "duplicate or portable-case-colliding path {path:?}")
            }
            Self::ConflictingDeletedPath { deleted, file } => write!(
                f,
                "deleted path {deleted:?} contradicts surviving file {file:?}"
            ),
            Self::TooManyFiles { actual, limit } => {
                write!(f, "file count {actual} exceeds limit {limit}")
            }
            Self::FileTooLarge {
                path,
                actual,
                limit,
            } => write!(f, "file {path:?} size {actual} exceeds limit {limit}"),
            Self::PackageTooLarge { actual, limit } => {
                write!(f, "package size {actual} exceeds limit {limit}")
            }
            Self::SizeOverflow => f.write_str("package size overflow"),
            Self::ContentSizeMismatch {
                path,
                expected,
                actual,
            } => write!(
                f,
                "file {path:?} size mismatch: expected {expected}, got {actual}"
            ),
            Self::ContentHashMismatch { path } => write!(f, "file {path:?} sha256 mismatch"),
        }
    }
}

impl std::error::Error for ValidationError {}

/// Failure modes of [`HandoffManifest::from_json_bytes`].
#[derive(Debug)]
pub enum ManifestError {
    InputTooLarge { actual: usize, limit: usize },
    Parse(serde_json::Error),
    Validation(ValidationError),
}

impl fmt::Display for ManifestError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InputTooLarge { actual, limit } => {
                write!(f, "manifest input of {actual} bytes exceeds limit {limit}")
            }
            Self::Parse(error) => write!(f, "parsing manifest: {error}"),
            Self::Validation(error) => error.fmt(f),
        }
    }
}

impl std::error::Error for ManifestError {}

impl HandoffManifest {
    pub fn validate(&self, limits: ValidationLimits) -> Result<(), ValidationError> {
        if self.schema_version != SCHEMA_VERSION {
            return Err(ValidationError::UnsupportedSchema(self.schema_version));
        }
        for (name, value) in [
            ("task_id", self.task_id.as_str()),
            ("execution_id", self.execution_id.as_str()),
            ("migration_id", self.migration_id.as_str()),
            ("source_platform", self.source_platform.as_str()),
            ("image_digest", self.image_digest.as_str()),
            ("agent_id", self.agent_id.as_str()),
            ("agent_version", self.agent_version.as_str()),
        ] {
            if value.trim().is_empty() {
                return Err(ValidationError::MissingField(name));
            }
        }
        validate_sha256(&self.image_digest)?;
        // Deleted paths share the entry budget, so an untrusted manifest cannot
        // grow without bound through the deletion list alone.
        let entry_count = self.files.len().saturating_add(self.deleted_paths.len());
        if entry_count > limits.max_files {
            return Err(ValidationError::TooManyFiles {
                actual: entry_count,
                limit: limits.max_files,
            });
        }

        let mut paths = HashSet::with_capacity(entry_count);
        let file_paths: HashMap<String, &str> = self
            .files
            .iter()
            .map(|file| (portable_path_key(&file.path), file.path.as_str()))
            .collect();
        let deleted_paths: HashMap<String, &str> = self
            .deleted_paths
            .iter()
            .map(|path| (portable_path_key(path), path.as_str()))
            .collect();
        let mut total = 0u64;
        for file in &self.files {
            validate_logical_path(&file.path)?;
            let key = portable_path_key(&file.path);
            if !paths.insert(key.clone()) {
                return Err(ValidationError::DuplicatePath(file.path.clone()));
            }
            for parent in ancestor_keys(&key) {
                if file_paths.contains_key(&parent) {
                    return Err(ValidationError::DuplicatePath(file.path.clone()));
                }
                if let Some(deleted) = deleted_paths.get(&parent) {
                    return Err(ValidationError::ConflictingDeletedPath {
                        deleted: (*deleted).to_string(),
                        file: file.path.clone(),
                    });
                }
            }
            validate_sha256(&file.sha256)?;
            if file.size > limits.max_file_size {
                return Err(ValidationError::FileTooLarge {
                    path: file.path.clone(),
                    actual: file.size,
                    limit: limits.max_file_size,
                });
            }
            total = total
                .checked_add(file.size)
                .ok_or(ValidationError::SizeOverflow)?;
            if total > limits.max_total_size {
                return Err(ValidationError::PackageTooLarge {
                    actual: total,
                    limit: limits.max_total_size,
                });
            }
        }
        for path in &self.deleted_paths {
            validate_logical_path(path)?;
            let key = portable_path_key(path);
            if !paths.insert(key.clone()) {
                return Err(ValidationError::DuplicatePath(path.clone()));
            }
            // A deletion cannot sit under a file that survives the handoff.
            for parent in ancestor_keys(&key) {
                if let Some(file) = file_paths.get(&parent) {
                    return Err(ValidationError::ConflictingDeletedPath {
                        deleted: path.clone(),
                        file: (*file).to_string(),
                    });
                }
            }
        }
        Ok(())
    }

    /// Orders every field into a total order, so [`Self::digest`] depends on the
    /// entry set alone. Sorting by path only left ties (repeated paths) in input
    /// order, which made two manifests with the same entries hash differently.
    pub fn canonicalize(&mut self) {
        self.files.sort_by(|a, b| {
            (&a.path, &a.sha256, a.size, a.executable).cmp(&(
                &b.path,
                &b.sha256,
                b.size,
                b.executable,
            ))
        });
        self.deleted_paths.sort();
    }

    pub fn digest(&self) -> Result<String, serde_json::Error> {
        let mut canonical = self.clone();
        // Paths are treated as NFC aliases by the conflict checks, so the digest
        // has to hash that same normalized form rather than the raw bytes.
        for file in &mut canonical.files {
            file.path = nfc_normalized(&file.path);
        }
        for path in &mut canonical.deleted_paths {
            *path = nfc_normalized(path);
        }
        canonical.canonicalize();
        let bytes = serde_json::to_vec(&canonical)?;
        Ok(format!("sha256:{}", sha256_hex(&bytes)))
    }

    /// Parses and validates in one step: the encoded size is bounded before
    /// deserialization, unknown fields are rejected by serde, and the decoded
    /// manifest is validated against `limits` before it is handed back.
    pub fn from_json_bytes(bytes: &[u8], limits: ValidationLimits) -> Result<Self, ManifestError> {
        if bytes.len() > MAX_MANIFEST_BYTES {
            return Err(ManifestError::InputTooLarge {
                actual: bytes.len(),
                limit: MAX_MANIFEST_BYTES,
            });
        }
        let manifest: HandoffManifest =
            serde_json::from_slice(bytes).map_err(ManifestError::Parse)?;
        manifest
            .validate(limits)
            .map_err(ManifestError::Validation)?;
        Ok(manifest)
    }
}

pub fn file_entry(path: impl Into<String>, bytes: &[u8], executable: bool) -> FileEntry {
    FileEntry {
        path: path.into(),
        size: bytes.len() as u64,
        sha256: format!("sha256:{}", sha256_hex(bytes)),
        executable,
    }
}

#[derive(Debug)]
pub enum CollectionError {
    Io {
        path: PathBuf,
        source: std::io::Error,
    },
    InvalidRoot(PathBuf),
    UnsupportedEntry(PathBuf),
    SourceChanged(PathBuf),
    Validation(ValidationError),
}

impl fmt::Display for CollectionError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io { path, source } => write!(f, "reading {}: {source}", path.display()),
            Self::InvalidRoot(path) => write!(f, "invalid handoff root {}", path.display()),
            Self::UnsupportedEntry(path) => {
                write!(f, "unsupported filesystem entry {}", path.display())
            }
            Self::SourceChanged(path) => {
                write!(f, "source changed while reading {}", path.display())
            }
            Self::Validation(error) => error.fmt(f),
        }
    }
}

impl std::error::Error for CollectionError {}

/// Collects every regular file under `root` into manifest entries.
///
/// What is enforced while walking:
/// - symlinks, FIFOs, sockets and devices are refused, and on unix so are hard
///   links (`nlink > 1`), which would otherwise pull a file from outside the
///   tree into the manifest;
/// - per-file, per-count and total size limits are decided from traversal
///   metadata, before any byte is read, and re-checked on every chunk;
/// - each file is read through a single descriptor opened without following a
///   symlink and without blocking, and the descriptor's `fstat` must match the
///   identity seen during traversal both before and after the read.
///
/// Residual window, stated plainly: the guarantee covers the read, not the
/// lifetime of the result. A file rewritten after its final `fstat` is not
/// detected, an in-place rewrite that keeps size and mtime (same timestamp
/// granularity) is not detected, and directories are re-checked by path rather
/// than through a descriptor, so a directory swapped for a symlink between its
/// check and `read_dir` is not caught. On Windows there is no `O_NOFOLLOW` and
/// no `dev`/`ino`/`nlink`, so only size and mtime are compared: hard links are
/// accepted and a symlink swapped in after the traversal stat is detected only
/// when it changes size or mtime.
///
/// Names that cannot round-trip through a manifest are refused rather than
/// rewritten: non-UTF-8 file names, components that Windows normalization would
/// alter or resolve to a device (see `is_portable_component`), and names holding
/// a backslash byte, which a logical path cannot express without becoming a
/// separator on Windows.
pub fn collect_file_entries(
    root: &Path,
    limits: ValidationLimits,
) -> Result<Vec<FileEntry>, CollectionError> {
    let root_meta = std::fs::symlink_metadata(root).map_err(|source| CollectionError::Io {
        path: root.to_path_buf(),
        source,
    })?;
    if !root_meta.is_dir() {
        return Err(CollectionError::InvalidRoot(root.to_path_buf()));
    }

    // Explicit worklist instead of recursion: a deep tree must not grow the
    // call stack, and every directory is re-checked when it is popped.
    let mut pending: Vec<(PathBuf, FileIdentity)> =
        vec![(root.to_path_buf(), identity_of(&root_meta))];
    let mut entries: Vec<FileEntry> = Vec::new();
    let mut collected_total = 0u64;

    while let Some((dir, expected)) = pending.pop() {
        let current = std::fs::symlink_metadata(&dir).map_err(|source| CollectionError::Io {
            path: dir.clone(),
            source,
        })?;
        if current.file_type().is_symlink() || !current.is_dir() {
            return Err(CollectionError::UnsupportedEntry(dir));
        }
        if !same_inode(&identity_of(&current), &expected) {
            return Err(CollectionError::SourceChanged(dir));
        }
        let read_dir = std::fs::read_dir(&dir).map_err(|source| CollectionError::Io {
            path: dir.clone(),
            source,
        })?;
        for item in read_dir {
            let item = item.map_err(|source| CollectionError::Io {
                path: dir.clone(),
                source,
            })?;
            let path = item.path();
            let metadata =
                std::fs::symlink_metadata(&path).map_err(|source| CollectionError::Io {
                    path: path.clone(),
                    source,
                })?;
            if metadata.file_type().is_symlink() {
                return Err(CollectionError::UnsupportedEntry(path));
            }
            let identity = identity_of(&metadata);
            if metadata.is_dir() {
                pending.push((path, identity));
                continue;
            }
            if !metadata.is_file() {
                return Err(CollectionError::UnsupportedEntry(path));
            }
            if identity.nlink > 1 {
                return Err(CollectionError::UnsupportedEntry(path));
            }
            let relative = logical_relative_path(root, &path)?;
            validate_logical_path(&relative).map_err(CollectionError::Validation)?;

            // Every limit is decided from traversal metadata, before a single
            // byte of the file is read.
            if identity.size > limits.max_file_size {
                return Err(CollectionError::Validation(ValidationError::FileTooLarge {
                    path: relative,
                    actual: identity.size,
                    limit: limits.max_file_size,
                }));
            }
            if entries.len() >= limits.max_files {
                return Err(CollectionError::Validation(ValidationError::TooManyFiles {
                    actual: entries.len() + 1,
                    limit: limits.max_files,
                }));
            }
            let projected = collected_total
                .checked_add(identity.size)
                .ok_or(CollectionError::Validation(ValidationError::SizeOverflow))?;
            if projected > limits.max_total_size {
                return Err(CollectionError::Validation(
                    ValidationError::PackageTooLarge {
                        actual: projected,
                        limit: limits.max_total_size,
                    },
                ));
            }

            let entry = read_entry(&path, &relative, &identity, collected_total, limits)?;
            collected_total = projected;
            entries.push(entry);
        }
    }

    entries.sort_by(|a, b| a.path.cmp(&b.path));
    let manifest = HandoffManifest {
        schema_version: SCHEMA_VERSION,
        task_id: "collection".into(),
        execution_id: "collection".into(),
        migration_id: "collection".into(),
        source_platform: "unknown".into(),
        image_digest: format!("sha256:{}", "0".repeat(64)),
        agent_id: "collection".into(),
        agent_version: "collection".into(),
        files: entries.clone(),
        deleted_paths: Vec::new(),
    };
    manifest
        .validate(limits)
        .map_err(CollectionError::Validation)?;
    Ok(entries)
}

/// Bytes consumed per streaming iteration. Files are hashed chunk by chunk, so
/// peak memory stays at one buffer no matter how large (or sparse) the file is.
pub(crate) const READ_CHUNK_BYTES: usize = 64 * 1024;

/// Identity of a file as observed by one `stat`. `dev`/`ino`/`nlink` are only
/// meaningful on unix; elsewhere they are constant and the remaining fields
/// carry the comparison.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct FileIdentity {
    pub(crate) size: u64,
    pub(crate) modified: Option<SystemTime>,
    pub(crate) dev: u64,
    pub(crate) ino: u64,
    pub(crate) nlink: u64,
}

pub(crate) fn identity_of(metadata: &Metadata) -> FileIdentity {
    #[cfg(unix)]
    let (dev, ino, nlink) = {
        use std::os::unix::fs::MetadataExt as _;
        (metadata.dev(), metadata.ino(), metadata.nlink())
    };
    #[cfg(not(unix))]
    let (dev, ino, nlink) = (0u64, 0u64, 1u64);
    FileIdentity {
        size: metadata.len(),
        modified: metadata.modified().ok(),
        dev,
        ino,
        nlink,
    }
}

pub(crate) fn same_inode(left: &FileIdentity, right: &FileIdentity) -> bool {
    left.dev == right.dev && left.ino == right.ino
}

/// Object identity used by the handoff package barrier. Unlike content
/// metadata (`size`/`mtime`), this tuple identifies the filesystem object:
/// `(dev, ino, btime)` plus the Linux inode generation when the filesystem
/// exposes it. A delete/recreate that reuses an inode must change at least one
/// component; `BarrierSession` additionally records observed-missing history.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct ObjectIdentity {
    pub(crate) dev: u64,
    pub(crate) ino: u64,
    pub(crate) created: Option<SystemTime>,
    pub(crate) generation: Option<u64>,
}

pub(crate) fn object_identity_of(metadata: &Metadata, file: Option<&File>) -> ObjectIdentity {
    #[cfg(unix)]
    let (dev, ino) = {
        use std::os::unix::fs::MetadataExt as _;
        (metadata.dev(), metadata.ino())
    };
    #[cfg(not(unix))]
    let (dev, ino) = (0u64, 0u64);
    ObjectIdentity {
        dev,
        ino,
        created: metadata.created().ok(),
        generation: file.and_then(inode_generation),
    }
}

#[cfg(target_os = "linux")]
fn inode_generation(file: &File) -> Option<u64> {
    use std::os::unix::io::AsRawFd as _;
    #[cfg(target_pointer_width = "64")]
    const FS_IOC_GETVERSION: libc::c_ulong = 0x8008_7601;
    #[cfg(target_pointer_width = "32")]
    const FS_IOC_GETVERSION: libc::c_ulong = 0x8004_7601;
    let mut generation: libc::c_ulong = 0;
    let result = unsafe { libc::ioctl(file.as_raw_fd(), FS_IOC_GETVERSION, &mut generation) };
    (result == 0).then_some(generation as u64)
}

#[cfg(not(target_os = "linux"))]
fn inode_generation(_file: &File) -> Option<u64> {
    None
}

pub(crate) fn metadata_nlink(metadata: &Metadata) -> u64 {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt as _;
        metadata.nlink()
    }
    #[cfg(not(unix))]
    {
        let _ = metadata;
        1
    }
}

#[cfg(all(unix, any(target_os = "linux", target_os = "android")))]
pub(crate) fn open_flags() -> i32 {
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
pub(crate) fn open_flags() -> i32 {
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
pub(crate) fn open_flags() -> i32 {
    // Unknown unix flavour: fall back to the descriptor identity check alone.
    0
}

/// Opens the source without following a symlink and without blocking on a FIFO
/// that was swapped in after the traversal stat.
pub(crate) fn open_source_file(path: &Path) -> std::io::Result<File> {
    let mut options = std::fs::OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        options.custom_flags(open_flags());
    }
    options.open(path)
}

fn logical_relative_path(root: &Path, path: &Path) -> Result<String, CollectionError> {
    let relative = path
        .strip_prefix(root)
        .map_err(|_| CollectionError::InvalidRoot(root.to_path_buf()))?;
    let mut parts = Vec::new();
    for component in relative.components() {
        let std::path::Component::Normal(name) = component else {
            return Err(CollectionError::UnsupportedEntry(path.to_path_buf()));
        };
        // A lossy name would record a path the receiver cannot resolve, and two
        // distinct names could collapse onto one logical path.
        let Some(name) = name.to_str() else {
            return Err(CollectionError::UnsupportedEntry(path.to_path_buf()));
        };
        parts.push(name);
    }
    // Components are rejoined with `/`, so a Windows separator becomes a logical
    // separator while a backslash byte inside a POSIX file name is left alone
    // and can never be mistaken for a directory level.
    Ok(parts.join("/"))
}

/// Reads one file through a single descriptor and hashes it while streaming.
///
/// The descriptor is the only handle used after the open: its `fstat` must match
/// the identity collected during traversal, and it is compared again after the
/// last byte, so a path that was swapped underneath us is reported instead of
/// silently collected.
fn read_entry(
    path: &Path,
    relative: &str,
    expected: &FileIdentity,
    collected_total: u64,
    limits: ValidationLimits,
) -> Result<FileEntry, CollectionError> {
    let io_error = |source| CollectionError::Io {
        path: path.to_path_buf(),
        source,
    };
    let mut file = match open_source_file(path) {
        Ok(file) => file,
        Err(source) => {
            // A symlink swapped in after the traversal stat fails the open with
            // ELOOP; that is a source race, not an I/O failure.
            if std::fs::symlink_metadata(path)
                .map(|metadata| metadata.file_type().is_symlink())
                .unwrap_or(false)
            {
                return Err(CollectionError::SourceChanged(path.to_path_buf()));
            }
            return Err(io_error(source));
        }
    };

    let opened = file.metadata().map_err(io_error)?;
    if !opened.is_file() {
        return Err(CollectionError::SourceChanged(path.to_path_buf()));
    }
    let opened_identity = identity_of(&opened);
    if opened_identity != *expected {
        return Err(CollectionError::SourceChanged(path.to_path_buf()));
    }
    if opened_identity.nlink > 1 {
        return Err(CollectionError::UnsupportedEntry(path.to_path_buf()));
    }

    let mut hasher = Sha256::new();
    let mut buffer = vec![0u8; READ_CHUNK_BYTES];
    let mut read_bytes = 0u64;
    loop {
        let count = file.read(&mut buffer).map_err(io_error)?;
        if count == 0 {
            break;
        }
        read_bytes += count as u64;
        if read_bytes > expected.size {
            return Err(CollectionError::SourceChanged(path.to_path_buf()));
        }
        if read_bytes > limits.max_file_size {
            return Err(CollectionError::Validation(ValidationError::FileTooLarge {
                path: relative.to_string(),
                actual: read_bytes,
                limit: limits.max_file_size,
            }));
        }
        let running = collected_total
            .checked_add(read_bytes)
            .ok_or(CollectionError::Validation(ValidationError::SizeOverflow))?;
        if running > limits.max_total_size {
            return Err(CollectionError::Validation(
                ValidationError::PackageTooLarge {
                    actual: running,
                    limit: limits.max_total_size,
                },
            ));
        }
        hasher.update(&buffer[..count]);
    }
    if read_bytes != expected.size {
        return Err(CollectionError::SourceChanged(path.to_path_buf()));
    }

    let after = file.metadata().map_err(io_error)?;
    if identity_of(&after) != opened_identity {
        return Err(CollectionError::SourceChanged(path.to_path_buf()));
    }

    #[cfg(unix)]
    let executable = {
        use std::os::unix::fs::PermissionsExt as _;
        after.permissions().mode() & 0o111 != 0
    };
    #[cfg(not(unix))]
    let executable = false;

    Ok(FileEntry {
        path: relative.to_string(),
        size: read_bytes,
        sha256: format!("sha256:{}", hex_of(&hasher.finalize())),
        executable,
    })
}

pub fn verify_content(entry: &FileEntry, bytes: &[u8]) -> Result<(), ValidationError> {
    if entry.size != bytes.len() as u64 {
        return Err(ValidationError::ContentSizeMismatch {
            path: entry.path.clone(),
            expected: entry.size,
            actual: bytes.len() as u64,
        });
    }
    let actual = format!("sha256:{}", sha256_hex(bytes));
    if entry.sha256 != actual {
        return Err(ValidationError::ContentHashMismatch {
            path: entry.path.clone(),
        });
    }
    Ok(())
}

pub(crate) fn validate_logical_path(path: &str) -> Result<(), ValidationError> {
    let invalid = || ValidationError::InvalidPath(path.to_string());
    if path.is_empty()
        || path.starts_with('/')
        || path.contains('\\')
        || path.contains('\0')
        || path.contains(':')
    {
        return Err(invalid());
    }
    for part in path.split('/') {
        if part.is_empty() || part == "." || part == ".." || !is_portable_component(part) {
            return Err(invalid());
        }
    }
    Ok(())
}

/// Rejects component forms that Win32 path normalization would rewrite or
/// resolve to a device: names ending in a dot or whitespace (stripped on
/// Windows, so they alias the trimmed name), names with leading whitespace,
/// control characters, and reserved device names.
fn is_portable_component(component: &str) -> bool {
    if component.chars().any(char::is_control) {
        return false;
    }
    if component.starts_with(|c: char| c.is_whitespace())
        || component.ends_with(|c: char| c.is_whitespace())
        || component.ends_with('.')
    {
        return false;
    }
    !is_windows_reserved_name(component)
}

/// Reserved device names from Microsoft's "Naming Files, Paths, and Namespaces"
/// (<https://learn.microsoft.com/windows/win32/fileio/naming-a-file>), which
/// also lists the superscript COM/LPT variants and states that a reserved name
/// followed by an extension (`NUL.txt`) still resolves to the device. The
/// console pseudo-devices CONIN$/CONOUT$ are included for the same reason.
const WINDOWS_RESERVED_DEVICE_NAMES: &[&str] = &[
    "CON",
    "PRN",
    "AUX",
    "NUL",
    "CONIN$",
    "CONOUT$",
    "COM0",
    "COM1",
    "COM2",
    "COM3",
    "COM4",
    "COM5",
    "COM6",
    "COM7",
    "COM8",
    "COM9",
    "COM\u{00b9}",
    "COM\u{00b2}",
    "COM\u{00b3}",
    "LPT0",
    "LPT1",
    "LPT2",
    "LPT3",
    "LPT4",
    "LPT5",
    "LPT6",
    "LPT7",
    "LPT8",
    "LPT9",
    "LPT\u{00b9}",
    "LPT\u{00b2}",
    "LPT\u{00b3}",
];

fn is_windows_reserved_name(component: &str) -> bool {
    let stem = component.split('.').next().unwrap_or(component);
    let upper = stem.to_uppercase();
    WINDOWS_RESERVED_DEVICE_NAMES
        .iter()
        .any(|reserved| *reserved == upper)
}

pub(crate) fn nfc_normalized(path: &str) -> String {
    path.nfc().collect()
}

pub(crate) fn portable_path_key(path: &str) -> String {
    let normalized: String = nfc_normalized(path)
        .chars()
        .flat_map(char::to_lowercase)
        .collect();
    // Trailing dots and spaces are stripped by Win32 normalization, so the key
    // has to collapse them even though `validate_logical_path` refuses them.
    normalized
        .split('/')
        .map(|component| component.trim_end_matches(|c| c == '.' || c == ' '))
        .collect::<Vec<_>>()
        .join("/")
}

/// Every strict ancestor prefix of a `/`-separated key, outermost first.
pub(crate) fn ancestor_keys(key: &str) -> Vec<String> {
    let mut ancestors = Vec::new();
    let mut parent = String::new();
    let mut components = key.split('/').peekable();
    while let Some(component) = components.next() {
        if components.peek().is_some() {
            if !parent.is_empty() {
                parent.push('/');
            }
            parent.push_str(component);
            ancestors.push(parent.clone());
        }
    }
    ancestors
}

pub(crate) fn validate_sha256(value: &str) -> Result<(), ValidationError> {
    let Some(hex) = value.strip_prefix("sha256:") else {
        return Err(ValidationError::InvalidDigest(value.to_string()));
    };
    if hex.len() != 64
        || !hex
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
    {
        return Err(ValidationError::InvalidDigest(value.to_string()));
    }
    Ok(())
}

pub(crate) fn sha256_hex(bytes: &[u8]) -> String {
    hex_of(&Sha256::digest(bytes))
}

pub(crate) fn hex_of(digest: &[u8]) -> String {
    let mut output = String::with_capacity(digest.len() * 2);
    for byte in digest {
        use fmt::Write as _;
        let _ = write!(output, "{byte:02x}");
    }
    output
}

#[cfg(test)]
mod tests {
    use super::*;

    fn manifest(files: Vec<FileEntry>, deleted_paths: Vec<String>) -> HandoffManifest {
        HandoffManifest {
            schema_version: SCHEMA_VERSION,
            task_id: "task_test".into(),
            execution_id: "exec_test".into(),
            migration_id: "migration_test".into(),
            source_platform: "macos-aarch64".into(),
            image_digest: format!("sha256:{}", "a".repeat(64)),
            agent_id: "opencode".into(),
            agent_version: "2.5.1".into(),
            files,
            deleted_paths,
        }
    }

    #[test]
    fn verifies_content_by_full_sha256_and_size() {
        let entry = file_entry("src/main.rs", b"trusted bytes", true);
        assert!(verify_content(&entry, b"trusted bytes").is_ok());
        assert!(matches!(
            verify_content(&entry, b"different bytes"),
            Err(ValidationError::ContentSizeMismatch { .. })
        ));
        let mut same_size = entry.clone();
        same_size.sha256 = format!("sha256:{}", "b".repeat(64));
        assert!(matches!(
            verify_content(&same_size, b"trusted bytes"),
            Err(ValidationError::ContentHashMismatch { .. })
        ));
    }

    #[test]
    fn rejects_absolute_traversal_windows_and_alias_paths() {
        for path in [
            "/etc/passwd",
            "../secret",
            "src/../../secret",
            "C:/secret",
            "src\\secret",
            "src//file",
            "src/./file",
        ] {
            let value = manifest(vec![file_entry(path, b"x", false)], vec![]);
            assert!(
                matches!(
                    value.validate(ValidationLimits::default()),
                    Err(ValidationError::InvalidPath(_))
                ),
                "{path}"
            );
        }
        let value = manifest(
            vec![
                file_entry("Src/File", b"x", false),
                file_entry("src/file", b"y", false),
            ],
            vec![],
        );
        assert!(matches!(
            value.validate(ValidationLimits::default()),
            Err(ValidationError::DuplicatePath(_))
        ));
    }

    #[test]
    fn rejects_invalid_digest_and_oversized_package() {
        let mut value = manifest(vec![file_entry("file", b"x", false)], vec![]);
        value.files[0].sha256 = "fnv1a:1234".into();
        assert!(matches!(
            value.validate(ValidationLimits::default()),
            Err(ValidationError::InvalidDigest(_))
        ));

        let value = manifest(
            vec![
                file_entry("a", b"123", false),
                file_entry("b", b"456", false),
            ],
            vec![],
        );
        let limits = ValidationLimits {
            max_total_size: 5,
            ..ValidationLimits::default()
        };
        assert!(matches!(
            value.validate(limits),
            Err(ValidationError::PackageTooLarge { .. })
        ));
    }

    #[test]
    fn canonical_digest_is_independent_of_entry_order() {
        let a = file_entry("a", b"a", false);
        let b = file_entry("b", b"b", false);
        let first = manifest(
            vec![a.clone(), b.clone()],
            vec!["gone/z".into(), "gone/a".into()],
        );
        let second = manifest(vec![b, a], vec!["gone/a".into(), "gone/z".into()]);
        assert_eq!(first.digest().unwrap(), second.digest().unwrap());
    }

    #[test]
    fn rejects_duplicate_deleted_and_present_paths() {
        let value = manifest(vec![file_entry("same", b"x", false)], vec!["same".into()]);
        assert!(matches!(
            value.validate(ValidationLimits::default()),
            Err(ValidationError::DuplicatePath(_))
        ));
    }

    #[test]
    fn collects_nested_files_and_rejects_symlinks() {
        let root = std::env::temp_dir().join(format!("eb-handoff-collect-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join("src")).unwrap();
        std::fs::write(root.join("src/main.rs"), b"fn main() {}").unwrap();
        std::fs::write(root.join("README"), b"read me").unwrap();
        let entries = collect_file_entries(&root, ValidationLimits::default()).unwrap();
        assert_eq!(
            entries
                .iter()
                .map(|entry| entry.path.as_str())
                .collect::<Vec<_>>(),
            vec!["README", "src/main.rs"]
        );
        assert_eq!(
            entries[1].sha256,
            file_entry("x", b"fn main() {}", false).sha256
        );

        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(root.join("README"), root.join("link")).unwrap();
            assert!(matches!(
                collect_file_entries(&root, ValidationLimits::default()),
                Err(CollectionError::UnsupportedEntry(_))
            ));
        }
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn collector_enforces_file_and_total_limits() {
        let root = std::env::temp_dir().join(format!("eb-handoff-limits-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(root.join("a"), b"123456").unwrap();
        let limits = ValidationLimits {
            max_file_size: 5,
            ..ValidationLimits::default()
        };
        assert!(matches!(
            collect_file_entries(&root, limits),
            Err(CollectionError::Validation(
                ValidationError::FileTooLarge { .. }
            ))
        ));
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn rejects_unicode_normalization_aliases_and_file_parent_conflicts() {
        let unicode = manifest(
            vec![
                file_entry("é/name", b"x", false),
                file_entry("e\u{301}/name", b"y", false),
            ],
            vec![],
        );
        assert!(matches!(
            unicode.validate(ValidationLimits::default()),
            Err(ValidationError::DuplicatePath(_))
        ));

        let hierarchy = manifest(
            vec![
                file_entry("folder", b"x", false),
                file_entry("folder/child", b"y", false),
            ],
            vec![],
        );
        assert!(matches!(
            hierarchy.validate(ValidationLimits::default()),
            Err(ValidationError::DuplicatePath(_))
        ));
    }

    fn temp_root(tag: &str) -> PathBuf {
        let root = std::env::temp_dir().join(format!("eb-handoff-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        root
    }

    fn identity_at(path: &Path) -> FileIdentity {
        identity_of(&std::fs::symlink_metadata(path).unwrap())
    }

    #[test]
    fn detects_same_size_content_replacement() {
        let root = temp_root("same-size");
        let path = root.join("payload");
        std::fs::write(&path, vec![b'a'; 4096]).unwrap();
        let expected = identity_at(&path);

        // Replaced by a different inode carrying the same number of bytes.
        let replacement = root.join("payload.next");
        std::fs::write(&replacement, vec![b'b'; 4096]).unwrap();
        std::fs::rename(&replacement, &path).unwrap();
        assert!(matches!(
            read_entry(&path, "payload", &expected, 0, ValidationLimits::default()),
            Err(CollectionError::SourceChanged(_))
        ));

        // Rewritten in place: same inode, same size, only the mtime moves.
        let in_place = root.join("in-place");
        std::fs::write(&in_place, vec![b'a'; 4096]).unwrap();
        let expected = identity_at(&in_place);
        std::fs::write(&in_place, vec![b'b'; 4096]).unwrap();
        let handle = std::fs::OpenOptions::new()
            .write(true)
            .open(&in_place)
            .unwrap();
        handle
            .set_modified(expected.modified.expect("mtime") + std::time::Duration::from_secs(60))
            .unwrap();
        drop(handle);
        assert!(matches!(
            read_entry(
                &in_place,
                "in-place",
                &expected,
                0,
                ValidationLimits::default()
            ),
            Err(CollectionError::SourceChanged(_))
        ));

        let _ = std::fs::remove_dir_all(&root);
    }

    #[cfg(unix)]
    #[test]
    fn detects_hardlink_replacement_and_refuses_hardlinks() {
        let root = temp_root("hardlink");
        let other = temp_root("hardlink-target");
        let path = root.join("payload");
        std::fs::write(&path, vec![b'a'; 4096]).unwrap();
        let expected = identity_at(&path);

        // Swapped for a hard link to a file outside the tree.
        let target = other.join("target");
        std::fs::write(&target, vec![b'b'; 4096]).unwrap();
        std::fs::remove_file(&path).unwrap();
        std::fs::hard_link(&target, &path).unwrap();
        assert!(matches!(
            read_entry(&path, "payload", &expected, 0, ValidationLimits::default()),
            Err(CollectionError::SourceChanged(_))
        ));

        // A hard link that already exists when the tree is walked is refused.
        let linked = temp_root("hardlink-present");
        std::fs::write(linked.join("original"), b"payload").unwrap();
        std::fs::hard_link(linked.join("original"), linked.join("linked")).unwrap();
        assert!(matches!(
            collect_file_entries(&linked, ValidationLimits::default()),
            Err(CollectionError::UnsupportedEntry(_))
        ));

        let _ = std::fs::remove_dir_all(&root);
        let _ = std::fs::remove_dir_all(&other);
        let _ = std::fs::remove_dir_all(&linked);
    }

    #[cfg(unix)]
    #[test]
    fn source_open_refuses_symlinks() {
        let root = temp_root("nofollow");
        let target = root.join("target");
        std::fs::write(&target, b"x").unwrap();
        let link = root.join("link");
        std::os::unix::fs::symlink(&target, &link).unwrap();
        assert!(open_source_file(&link).is_err());
        assert!(open_source_file(&target).is_ok());
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn refuses_oversized_sparse_file_without_reading_it() {
        let root = temp_root("sparse");
        let handle = File::create(root.join("sparse.bin")).unwrap();
        // Nominal size only: no data blocks are written.
        handle.set_len(64 * 1024 * 1024).unwrap();
        drop(handle);
        let limits = ValidationLimits {
            max_file_size: 1024 * 1024,
            ..ValidationLimits::default()
        };
        assert!(matches!(
            collect_file_entries(&root, limits),
            Err(CollectionError::Validation(
                ValidationError::FileTooLarge { .. }
            ))
        ));
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn refuses_oversized_total_before_reading() {
        let root = temp_root("total");
        std::fs::write(root.join("a"), vec![b'a'; 4096]).unwrap();
        std::fs::write(root.join("b"), vec![b'b'; 4096]).unwrap();
        let limits = ValidationLimits {
            max_total_size: 4096,
            ..ValidationLimits::default()
        };
        assert!(matches!(
            collect_file_entries(&root, limits),
            Err(CollectionError::Validation(
                ValidationError::PackageTooLarge { .. }
            ))
        ));
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn streams_files_larger_than_one_chunk() {
        let root = temp_root("stream");
        let path = root.join("big.bin");
        let payload: Vec<u8> = (0..READ_CHUNK_BYTES * 3 + 17)
            .map(|index| (index % 251) as u8)
            .collect();
        std::fs::write(&path, &payload).unwrap();
        let identity = identity_at(&path);
        let entry =
            read_entry(&path, "big.bin", &identity, 0, ValidationLimits::default()).unwrap();
        assert_eq!(entry.size, payload.len() as u64);
        assert_eq!(entry.sha256, file_entry("big.bin", &payload, false).sha256);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn rejects_windows_alias_and_reserved_components() {
        for path in [
            "file.",
            "file. ",
            " file",
            "docs/readme.",
            "docs/readme ",
            "CON",
            "nul",
            "com1.txt",
            "aux",
            "src/COM1.txt",
            "aux.json",
            "folder/con",
            "NUL.tar.gz",
            "COM\u{00b9}",
            "line\nbreak",
        ] {
            let value = manifest(vec![file_entry(path, b"x", false)], vec![]);
            assert!(
                matches!(
                    value.validate(ValidationLimits::default()),
                    Err(ValidationError::InvalidPath(_))
                ),
                "{path:?}"
            );
        }
        let deleted = manifest(vec![], vec!["con".into()]);
        assert!(matches!(
            deleted.validate(ValidationLimits::default()),
            Err(ValidationError::InvalidPath(_))
        ));

        assert_eq!(
            portable_path_key("docs/readme."),
            portable_path_key("docs/readme")
        );
        assert_eq!(
            portable_path_key("docs/readme "),
            portable_path_key("docs/readme")
        );
        assert_eq!(
            portable_path_key("Docs/ReadMe"),
            portable_path_key("docs/readme")
        );
    }

    #[test]
    fn rejects_duplicate_paths_and_digests_repeated_paths_stably() {
        let first = manifest(
            vec![
                file_entry("same", b"x", false),
                file_entry("same", b"y", false),
            ],
            vec![],
        );
        assert!(matches!(
            first.validate(ValidationLimits::default()),
            Err(ValidationError::DuplicatePath(_))
        ));

        let reordered = manifest(
            vec![
                file_entry("same", b"y", false),
                file_entry("same", b"x", false),
            ],
            vec![],
        );
        assert_eq!(first.digest().unwrap(), reordered.digest().unwrap());
    }

    #[test]
    fn rejects_unknown_fields_and_validates_on_parse() {
        let zeros = "0".repeat(64);
        let base = format!(
            r#"{{"schema_version":1,"task_id":"t","execution_id":"e","migration_id":"m","source_platform":"p","image_digest":"sha256:{zeros}","agent_id":"a","agent_version":"v","files":[],"deleted_paths":[]"#
        );
        assert!(serde_json::from_str::<HandoffManifest>(&format!("{base}}}")).is_ok());
        assert!(serde_json::from_str::<HandoffManifest>(&format!(
            r#"{base},"injected_field":true}}"#
        ))
        .is_err());
        let entry = format!(
            r#"{{"path":"a","size":1,"sha256":"sha256:{zeros}","executable":false,"injected":1}}"#
        );
        assert!(
            serde_json::from_str::<HandoffManifest>(&format!(r#"{base},"files":[{entry}]}}"#))
                .is_err()
        );

        let valid = manifest(vec![file_entry("a", b"x", false)], vec![]);
        let encoded = serde_json::to_vec(&valid).unwrap();
        assert!(HandoffManifest::from_json_bytes(&encoded, ValidationLimits::default()).is_ok());

        let mut broken = valid.clone();
        broken.files[0].sha256 = "fnv1a:1234".into();
        let encoded = serde_json::to_vec(&broken).unwrap();
        assert!(matches!(
            HandoffManifest::from_json_bytes(&encoded, ValidationLimits::default()),
            Err(ManifestError::Validation(ValidationError::InvalidDigest(_)))
        ));

        let oversize = vec![b' '; MAX_MANIFEST_BYTES + 1];
        assert!(matches!(
            HandoffManifest::from_json_bytes(&oversize, ValidationLimits::default()),
            Err(ManifestError::InputTooLarge { .. })
        ));
    }

    #[cfg(unix)]
    #[test]
    fn preserves_backslash_bytes_in_posix_file_names() {
        let root = temp_root("backslash");
        let literal = root.join("a\\b");
        std::fs::write(&literal, b"literal").unwrap();
        std::fs::create_dir_all(root.join("a")).unwrap();
        std::fs::write(root.join("a").join("file"), b"nested").unwrap();

        // The literal name keeps its backslash byte instead of being rewritten
        // into a separator, so it can never collide with the real `a/file`.
        assert_eq!(logical_relative_path(&root, &literal).unwrap(), "a\\b");
        assert_eq!(
            logical_relative_path(&root, &root.join("a/file")).unwrap(),
            "a/file"
        );

        // It is refused as unrepresentable rather than mislabelled, and never
        // reported as a duplicate of `a/file`.
        assert!(matches!(
            collect_file_entries(&root, ValidationLimits::default()),
            Err(CollectionError::Validation(ValidationError::InvalidPath(_)))
        ));
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn counts_deleted_paths_against_the_entry_limit() {
        let limits = ValidationLimits {
            max_files: 2,
            ..ValidationLimits::default()
        };
        let over = manifest(
            vec![file_entry("a", b"x", false)],
            vec!["gone/a".into(), "gone/b".into()],
        );
        assert!(matches!(
            over.validate(limits),
            Err(ValidationError::TooManyFiles {
                actual: 3,
                limit: 2
            })
        ));

        let within = manifest(vec![file_entry("a", b"x", false)], vec!["gone/a".into()]);
        assert!(within.validate(limits).is_ok());
    }

    #[test]
    fn rejects_deleted_paths_that_contradict_surviving_files() {
        let ancestor = manifest(vec![file_entry("d/child", b"x", false)], vec!["d".into()]);
        assert!(matches!(
            ancestor.validate(ValidationLimits::default()),
            Err(ValidationError::ConflictingDeletedPath { .. })
        ));

        let descendant = manifest(vec![file_entry("d", b"x", false)], vec!["d/child".into()]);
        assert!(matches!(
            descendant.validate(ValidationLimits::default()),
            Err(ValidationError::ConflictingDeletedPath { .. })
        ));

        let unrelated = manifest(vec![file_entry("d/child", b"x", false)], vec!["e".into()]);
        assert!(unrelated.validate(ValidationLimits::default()).is_ok());
    }

    #[test]
    fn digest_is_stable_across_normalization_forms() {
        let composed = manifest(vec![file_entry("caf\u{e9}.txt", b"x", false)], vec![]);
        let decomposed = manifest(vec![file_entry("cafe\u{301}.txt", b"x", false)], vec![]);
        assert_eq!(composed.digest().unwrap(), decomposed.digest().unwrap());
    }
}
