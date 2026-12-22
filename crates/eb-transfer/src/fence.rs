//! Durable Q4-style source fence: a crash-safe marker file plus a read-only
//! directory handle proving the source handle was opened `O_RDONLY` and still
//! refers to the same filesystem object (`dev`, `ino`) when the fence is checked.

use crate::{
    is_valid_sha256, is_valid_wire_id, now_unix_ms, random_hex, sha256_bytes, Result,
    TransferError,
};
use serde::{Deserialize, Serialize};
use std::fs::{File, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};

pub const FENCE_SCHEMA_VERSION: u32 = 1;
pub const FENCE_STATE: &str = "handoff_fenced";

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ReadOnlyHandleEvidence {
    pub path: String,
    pub access_mode: String,
    pub fd_flags: u32,
    pub dev: u64,
    pub ino: u64,
    pub verified_read_only: bool,
    pub opened_at_unix_ms: u64,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FenceMarker {
    pub schema_version: u32,
    pub migration_id: String,
    pub task_id: String,
    pub execution_id: String,
    pub capture_id: String,
    pub workspace_root: String,
    pub source_runner_id: String,
    pub source_attempt_id: String,
    pub source_epoch: u64,
    pub fenced_epoch: u64,
    pub state: String,
    pub stop_proof_digest: String,
    pub package_manifest_digest: String,
    pub read_only_handle: ReadOnlyHandleEvidence,
    pub created_at_unix_ms: u64,
    pub marker_digest: String,
}

impl FenceMarker {
    /// Compute the canonical digest over the marker with `marker_digest`
    /// blanked. Any field tampering changes the digest.
    pub fn compute_digest(&self) -> Result<String> {
        let mut blank = self.clone();
        blank.marker_digest.clear();
        let bytes = serde_json::to_vec(&blank)
            .map_err(|error| TransferError::Fence(format!("serialize fence marker: {error}")))?;
        Ok(sha256_bytes(&bytes))
    }

    pub fn seal(&mut self) -> Result<()> {
        self.marker_digest = self.compute_digest()?;
        Ok(())
    }

    pub fn validate(&self) -> Result<()> {
        if self.schema_version != FENCE_SCHEMA_VERSION {
            return Err(TransferError::Fence(format!(
                "unsupported fence schema {}",
                self.schema_version
            )));
        }
        for (name, value) in [
            ("migration_id", self.migration_id.as_str()),
            ("task_id", self.task_id.as_str()),
            ("execution_id", self.execution_id.as_str()),
            ("source_runner_id", self.source_runner_id.as_str()),
            ("source_attempt_id", self.source_attempt_id.as_str()),
        ] {
            if !is_valid_wire_id(value) {
                return Err(TransferError::Fence(format!(
                    "fence {name} is not a valid wire id"
                )));
            }
        }
        if !eb_handoff::is_valid_capture_id(&self.capture_id) {
            return Err(TransferError::Fence(
                "fence capture_id is not a valid E1 capture id".into(),
            ));
        }
        if self.workspace_root.trim().is_empty() {
            return Err(TransferError::Fence(
                "fence workspace_root must be non-empty".into(),
            ));
        }
        if self.source_epoch == 0 || self.fenced_epoch != self.source_epoch {
            return Err(TransferError::Fence(format!(
                "fence fenced_epoch {} must equal non-zero source_epoch {}",
                self.fenced_epoch, self.source_epoch
            )));
        }
        if self.state != FENCE_STATE {
            return Err(TransferError::Fence(format!(
                "unexpected fence state {:?}",
                self.state
            )));
        }
        if !is_valid_sha256(&self.stop_proof_digest) {
            return Err(TransferError::Fence(
                "fence stop_proof_digest is not a valid sha256".into(),
            ));
        }
        if !is_valid_sha256(&self.package_manifest_digest) {
            return Err(TransferError::Fence(
                "fence package_manifest_digest is not a valid sha256".into(),
            ));
        }
        validate_handle_evidence(&self.read_only_handle, Path::new(&self.workspace_root))?;
        let expected = self.compute_digest()?;
        if self.marker_digest != expected {
            return Err(TransferError::Fence(format!(
                "fence marker digest mismatch: stored {} recomputed {}",
                self.marker_digest, expected
            )));
        }
        Ok(())
    }
}

fn validate_handle_evidence(evidence: &ReadOnlyHandleEvidence, expected_root: &Path) -> Result<()> {
    if evidence.path.trim().is_empty() {
        return Err(TransferError::Fence(
            "read-only handle evidence lacks a path".into(),
        ));
    }
    if evidence.access_mode != "O_RDONLY" {
        return Err(TransferError::Fence(format!(
            "read-only handle access mode must be O_RDONLY, got {:?}",
            evidence.access_mode
        )));
    }
    #[cfg(unix)]
    if evidence.fd_flags & libc::O_ACCMODE as u32 != libc::O_RDONLY as u32 {
        return Err(TransferError::Fence(format!(
            "read-only handle fd flags {:#o} are not O_RDONLY",
            evidence.fd_flags
        )));
    }
    if !evidence.verified_read_only {
        return Err(TransferError::Fence(
            "read-only handle is not verified read-only".into(),
        ));
    }
    if evidence.dev == 0 && evidence.ino == 0 {
        return Err(TransferError::Fence(
            "read-only handle evidence lacks object identity".into(),
        ));
    }
    if evidence.path != expected_root.to_string_lossy() {
        return Err(TransferError::Fence(format!(
            "read-only handle path {} does not match fence workspace root {}",
            evidence.path,
            expected_root.display()
        )));
    }
    Ok(())
}

/// A source directory handle opened read-only and pinned to the object identity
/// observed at fence time. Holding it across transfer ensures the source handle
/// was not swapped before the Controller accepted the handoff.
pub struct ReadOnlySourceHandle {
    file: File,
    evidence: ReadOnlyHandleEvidence,
}

impl ReadOnlySourceHandle {
    #[cfg(unix)]
    pub fn open(root: &Path) -> Result<Self> {
        use std::ffi::CString;
        use std::os::unix::ffi::OsStrExt;
        use std::os::unix::io::FromRawFd;
        let root_meta = std::fs::symlink_metadata(root).map_err(|error| {
            TransferError::Fence(format!(
                "cannot inspect source root {}: {error}",
                root.display()
            ))
        })?;
        if root_meta.file_type().is_symlink() || !root_meta.is_dir() {
            return Err(TransferError::Fence(format!(
                "source root {} must be a real directory, not a symlink",
                root.display()
            )));
        }
        let canonical = std::fs::canonicalize(root).map_err(|error| {
            TransferError::Fence(format!(
                "cannot resolve source root {}: {error}",
                root.display()
            ))
        })?;
        let bytes = canonical.as_os_str().as_bytes();
        let c_path = CString::new(bytes)
            .map_err(|_| TransferError::Fence("source root path contains NUL".into()))?;
        let flags = libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC;
        let fd = unsafe { libc::open(c_path.as_ptr(), flags) };
        if fd < 0 {
            return Err(TransferError::Fence(format!(
                "cannot open source root {} read-only: {}",
                canonical.display(),
                std::io::Error::last_os_error()
            )));
        }
        // Ownership of the fd moves into File; failures below close via Drop.
        let file = unsafe { File::from_raw_fd(fd) };
        let current_flags = unsafe { libc::fcntl(fd, libc::F_GETFL) };
        if current_flags < 0 {
            return Err(TransferError::Fence(format!(
                "fcntl F_GETFL failed: {}",
                std::io::Error::last_os_error()
            )));
        }
        let mut stat: libc::stat = unsafe { std::mem::zeroed() };
        if unsafe { libc::fstat(fd, &mut stat) } != 0 {
            return Err(TransferError::Fence(format!(
                "fstat failed: {}",
                std::io::Error::last_os_error()
            )));
        }
        let fd_flags = current_flags as u32;
        let access_ok = fd_flags & libc::O_ACCMODE as u32 == libc::O_RDONLY as u32;
        if !access_ok {
            return Err(TransferError::Fence(format!(
                "opened handle flags {fd_flags:#o} are not read-only"
            )));
        }
        if stat.st_mode & libc::S_IFMT != libc::S_IFDIR {
            return Err(TransferError::Fence(format!(
                "source root {} is not a directory",
                canonical.display()
            )));
        }
        let evidence = ReadOnlyHandleEvidence {
            path: canonical.to_string_lossy().into_owned(),
            access_mode: "O_RDONLY".into(),
            fd_flags,
            dev: stat.st_dev as u64,
            ino: stat.st_ino as u64,
            verified_read_only: true,
            opened_at_unix_ms: now_unix_ms(),
        };
        Ok(Self { file, evidence })
    }

    #[cfg(not(unix))]
    pub fn open(_root: &Path) -> Result<Self> {
        Err(TransferError::Fence(
            "read-only source handle requires a Unix filesystem".into(),
        ))
    }

    pub fn evidence(&self) -> &ReadOnlyHandleEvidence {
        &self.evidence
    }

    /// Re-read the live kernel state of the open descriptor. Fails if the
    /// descriptor is no longer read-only or points to a different object.
    #[cfg(unix)]
    pub fn verify(&self) -> Result<()> {
        use std::os::unix::io::AsRawFd;
        let fd = self.file.as_raw_fd();
        let flags = unsafe { libc::fcntl(fd, libc::F_GETFL) };
        if flags < 0 {
            return Err(TransferError::Fence(format!(
                "read-only handle fcntl failed: {}",
                std::io::Error::last_os_error()
            )));
        }
        let flags = flags as u32;
        if flags & libc::O_ACCMODE as u32 != libc::O_RDONLY as u32 {
            return Err(TransferError::Fence(format!(
                "read-only handle lost O_RDONLY: flags {flags:#o}"
            )));
        }
        let mut stat: libc::stat = unsafe { std::mem::zeroed() };
        if unsafe { libc::fstat(fd, &mut stat) } != 0 {
            return Err(TransferError::Fence(format!(
                "read-only handle fstat failed: {}",
                std::io::Error::last_os_error()
            )));
        }
        if stat.st_dev as u64 != self.evidence.dev || stat.st_ino as u64 != self.evidence.ino {
            return Err(TransferError::Fence(format!(
                "read-only handle object changed: expected dev/ino {}/{}, got {}/{}",
                self.evidence.dev,
                self.evidence.ino,
                stat.st_dev,
                stat.st_ino
            )));
        }
        if stat.st_mode & libc::S_IFMT != libc::S_IFDIR {
            return Err(TransferError::Fence(
                "read-only handle is no longer a directory".into(),
            ));
        }
        Ok(())
    }

    #[cfg(not(unix))]
    pub fn verify(&self) -> Result<()> {
        Err(TransferError::Fence(
            "read-only source handle requires a Unix filesystem".into(),
        ))
    }

    /// Check that `path` currently resolves to the same object as the held
    /// read-only descriptor (detects rename/replace of the source root).
    pub fn verify_path_same_object(&self, path: &Path) -> Result<()> {
        let metadata = std::fs::symlink_metadata(path).map_err(|error| {
            TransferError::Fence(format!(
                "source root {} metadata unavailable: {error}",
                path.display()
            ))
        })?;
        if metadata.file_type().is_symlink() {
            return Err(TransferError::Fence(format!(
                "source root {} was replaced by a symlink",
                path.display()
            )));
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            if metadata.dev() != self.evidence.dev || metadata.ino() != self.evidence.ino {
                return Err(TransferError::Fence(format!(
                    "source root {} object changed: expected dev/ino {}/{}, got {}/{}",
                    path.display(),
                    self.evidence.dev,
                    self.evidence.ino,
                    metadata.dev(),
                    metadata.ino()
                )));
            }
        }
        self.verify()
    }
}

/// Fence marker store bound to one directory. Markers are written atomically
/// with private permissions and never overwrite an existing marker (same-dir
/// restarts must observe the durable marker, not replace it).
#[derive(Clone, Debug)]
pub struct FenceStore {
    dir: PathBuf,
}

impl FenceStore {
    pub fn new(dir: impl Into<PathBuf>) -> Self {
        Self { dir: dir.into() }
    }

    pub fn dir(&self) -> &Path {
        &self.dir
    }

    pub fn marker_path(&self, migration_id: &str) -> Result<PathBuf> {
        if !is_valid_wire_id(migration_id) {
            return Err(TransferError::Fence(format!(
                "migration_id {migration_id:?} is not a valid wire id"
            )));
        }
        Ok(self.dir.join(format!("{migration_id}.fence.json")))
    }

    pub fn ensure_dir(&self) -> Result<()> {
        match std::fs::symlink_metadata(&self.dir) {
            Ok(metadata) => {
                if metadata.file_type().is_symlink() || !metadata.is_dir() {
                    return Err(TransferError::Fence(format!(
                        "fence directory {} must be a real directory",
                        self.dir.display()
                    )));
                }
                #[cfg(unix)]
                {
                    use std::os::unix::fs::PermissionsExt;
                    if metadata.permissions().mode() & 0o077 != 0 {
                        std::fs::set_permissions(
                            &self.dir,
                            std::fs::Permissions::from_mode(0o700),
                        )
                        .map_err(|error| {
                            TransferError::Fence(format!(
                                "cannot restrict fence directory {}: {error}",
                                self.dir.display()
                            ))
                        })?;
                    }
                }
                Ok(())
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                let mut builder = std::fs::DirBuilder::new();
                builder.recursive(true);
                #[cfg(unix)]
                {
                    use std::os::unix::fs::DirBuilderExt;
                    builder.mode(0o700);
                }
                builder.create(&self.dir).map_err(|error| {
                    TransferError::Fence(format!(
                        "cannot create fence directory {}: {error}",
                        self.dir.display()
                    ))
                })
            }
            Err(error) => Err(TransferError::Fence(format!(
                "cannot inspect fence directory {}: {error}",
                self.dir.display()
            ))),
        }
    }

    /// Persist `marker` once. Re-placing an identical sealed marker is
    /// idempotent; a conflicting or tampered marker fails closed.
    pub fn place(&self, marker: &FenceMarker) -> Result<FenceMarker> {
        marker.validate()?;
        self.ensure_dir()?;
        let path = self.marker_path(&marker.migration_id)?;
        match std::fs::symlink_metadata(&path) {
            Ok(_) => {
                let existing = self.load(&marker.migration_id)?;
                if existing == *marker {
                    return Ok(existing);
                }
                return Err(TransferError::Fence(format!(
                    "fence marker {} already exists with different content",
                    path.display()
                )));
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => {
                return Err(TransferError::Fence(format!(
                    "cannot inspect fence marker {}: {error}",
                    path.display()
                )));
            }
        }
        let bytes = serde_json::to_vec_pretty(marker)
            .map_err(|error| TransferError::Fence(format!("serialize fence marker: {error}")))?;
        let temp_name = format!(
            ".{}.tmp-{}",
            path.file_name()
                .and_then(|name| name.to_str())
                .unwrap_or("fence"),
            random_hex(12)?
        );
        let temp_path = self.dir.join(temp_name);
        let write_result = (|| -> Result<()> {
            let mut options = OpenOptions::new();
            options.write(true).create_new(true);
            #[cfg(unix)]
            {
                use std::os::unix::fs::OpenOptionsExt;
                options.mode(0o600);
            }
            let mut file = options.open(&temp_path).map_err(|error| {
                TransferError::Fence(format!(
                    "cannot create fence temp {}: {error}",
                    temp_path.display()
                ))
            })?;
            file.write_all(&bytes).map_err(|error| {
                TransferError::Fence(format!(
                    "cannot write fence temp {}: {error}",
                    temp_path.display()
                ))
            })?;
            file.sync_all().map_err(|error| {
                TransferError::Fence(format!(
                    "cannot sync fence temp {}: {error}",
                    temp_path.display()
                ))
            })?;
            // hard_link is exclusive: never overwrites an existing marker or
            // symlink published concurrently.
            std::fs::hard_link(&temp_path, &path).map_err(|error| {
                TransferError::Fence(format!(
                    "cannot publish fence marker {}: {error}",
                    path.display()
                ))
            })?;
            #[cfg(unix)]
            {
                if let Ok(dir_handle) = File::open(&self.dir) {
                    let _ = dir_handle.sync_all();
                }
            }
            Ok(())
        })();
        let _ = std::fs::remove_file(&temp_path);
        write_result?;
        self.load(&marker.migration_id)
    }

    pub fn load(&self, migration_id: &str) -> Result<FenceMarker> {
        let path = self.marker_path(migration_id)?;
        let metadata = std::fs::symlink_metadata(&path).map_err(|error| {
            TransferError::Fence(format!(
                "fence marker {} unavailable: {error}",
                path.display()
            ))
        })?;
        if metadata.file_type().is_symlink() || !metadata.is_file() {
            return Err(TransferError::Fence(format!(
                "fence marker {} must be a regular file",
                path.display()
            )));
        }
        let bytes = std::fs::read(&path).map_err(|error| {
            TransferError::Fence(format!(
                "cannot read fence marker {}: {error}",
                path.display()
            ))
        })?;
        let marker: FenceMarker = serde_json::from_slice(&bytes).map_err(|error| {
            TransferError::Fence(format!(
                "cannot parse fence marker {}: {error}",
                path.display()
            ))
        })?;
        marker.validate()?;
        if marker.migration_id != migration_id {
            return Err(TransferError::Fence(format!(
                "fence marker file {} declares migration {}",
                path.display(),
                marker.migration_id
            )));
        }
        Ok(marker)
    }

    /// A new handoff epoch is only permissible above every fenced epoch.
    pub fn assert_epoch_allowed(&self, migration_id: &str, epoch: u64) -> Result<FenceMarker> {
        let marker = self.load(migration_id)?;
        if epoch <= marker.fenced_epoch {
            return Err(TransferError::Fence(format!(
                "source epoch {epoch} is fenced at {}; a newer epoch is required",
                marker.fenced_epoch
            )));
        }
        Ok(marker)
    }
}
