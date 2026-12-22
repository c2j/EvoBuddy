use crate::barrier::{workspace_path, SealedBarrier};
use crate::package::{
    category_digest, metadata_paths, ArtifactEntry, CategoryRecord, PackageCategory, PackageError,
    PackageManifest, PackageReview, PackageValidationError, SecretRef, TaskPolicy, TaskState,
    ARTIFACTS_PATH, EVENTS_PATH, MAX_CATEGORY_METADATA_BYTES, PACKAGE_SCHEMA_VERSION, POLICY_PATH,
    PROVIDER_CHECKPOINT_PATH, PROVIDER_META_PATH, SECRET_REFS_PATH, TASK_STATE_PATH,
};
use crate::{
    file_entry, hex_of, metadata_nlink, object_identity_of, open_source_file, FileEntry,
    HandoffManifest, ValidationLimits, MAX_MANIFEST_BYTES, READ_CHUNK_BYTES, SCHEMA_VERSION,
};
#[cfg(unix)]
use crate::open_flags;
use serde::Serialize;
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::fs::{File, OpenOptions};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};

pub const ARCHIVE_MAGIC: [u8; 8] = *b"EBHOFF01";
pub const ARCHIVE_FORMAT_VERSION: u32 = 1;
const HEADER_BYTES: usize = 8 + 4 + 8;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PackageIdentity {
    pub task_id: String,
    pub execution_id: String,
    pub migration_id: String,
    pub source_platform: String,
    pub image_digest: String,
    pub agent_id: String,
    pub agent_version: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PackageInputs {
    pub task_state: TaskState,
    pub policy: TaskPolicy,
    pub secret_refs: Option<Vec<SecretRef>>,
    pub artifacts: Option<Vec<ArtifactEntry>>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PackagedHandoff {
    pub manifest: PackageManifest,
    pub manifest_digest: String,
    pub archive_bytes: u64,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct UnpackedPackage {
    pub manifest: PackageManifest,
    pub manifest_digest: String,
    pub review: PackageReview,
}

fn serialize_payload<T: Serialize>(
    category: PackageCategory,
    path: &str,
    value: &T,
) -> Result<Vec<u8>, PackageError> {
    let bytes = serde_json::to_vec(value).map_err(|error| {
        PackageError::Validation(PackageValidationError::InvalidCategoryPayload {
            category,
            path: path.to_string(),
            detail: error.to_string(),
        })
    })?;
    if bytes.len() as u64 > MAX_CATEGORY_METADATA_BYTES {
        return Err(PackageError::Validation(
            PackageValidationError::InvalidCategoryFile {
                path: path.to_string(),
                reason: format!("metadata file exceeds {MAX_CATEGORY_METADATA_BYTES} byte ceiling"),
            },
        ));
    }
    Ok(bytes)
}

fn metadata_record(
    category: PackageCategory,
    files: Vec<FileEntry>,
) -> Result<CategoryRecord, PackageError> {
    let mut files = files;
    files.sort_by(|a, b| {
        (&a.path, &a.sha256, a.size, a.executable).cmp(&(&b.path, &b.sha256, b.size, b.executable))
    });
    let digest = category_digest(category, &files, &[]);
    Ok(CategoryRecord {
        category,
        digest,
        files,
    })
}

fn create_temp_file(parent: &Path, dest_name: &str) -> Result<(File, PathBuf), PackageError> {
    for _ in 0..8 {
        let mut random = [0u8; 16];
        getrandom::fill(&mut random)
            .map_err(|error| PackageError::RandomSource(error.to_string()))?;
        let name = format!(".{dest_name}.tmp-{}", hex_of(&random));
        let path = parent.join(name);
        let mut options = OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt as _;
            options.mode(0o600);
            options.custom_flags(open_flags());
        }
        match options.open(&path) {
            Ok(file) => return Ok((file, path)),
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(source) => return Err(PackageError::Io { path, source }),
        }
    }
    Err(PackageError::Io {
        path: parent.to_path_buf(),
        source: std::io::Error::new(
            std::io::ErrorKind::AlreadyExists,
            "could not allocate a unique temp file",
        ),
    })
}

struct TempFileGuard {
    path: Option<PathBuf>,
}

impl TempFileGuard {
    fn new(path: PathBuf) -> Self {
        Self { path: Some(path) }
    }

    fn disarm(&mut self) {
        self.path = None;
    }
}

impl Drop for TempFileGuard {
    fn drop(&mut self) {
        if let Some(path) = self.path.take() {
            let _ = std::fs::remove_file(path);
        }
    }
}

/// Writes a complete handoff package to `dest` from a sealed barrier plus the
/// non-workspace metadata inputs. Workspace files are reopened and re-verified
/// against the identities and hashes captured at barrier time; a changed
/// workspace aborts the write and removes the temporary file.
pub fn write_package(
    dest: &Path,
    identity: PackageIdentity,
    sealed: &SealedBarrier,
    inputs: &PackageInputs,
    limits: ValidationLimits,
) -> Result<PackagedHandoff, PackageError> {
    let dest_name = dest
        .file_name()
        .and_then(|name| name.to_str())
        .filter(|name| !name.is_empty())
        .ok_or_else(|| PackageError::InvalidDestination(dest.to_path_buf()))?;
    match std::fs::symlink_metadata(dest) {
        Ok(_) => return Err(PackageError::DestinationExists(dest.to_path_buf())),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(source) => {
            return Err(PackageError::Io {
                path: dest.to_path_buf(),
                source,
            });
        }
    }
    let parent = dest
        .parent()
        .filter(|path| !path.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let parent_meta = std::fs::metadata(parent).map_err(|source| PackageError::Io {
        path: parent.to_path_buf(),
        source,
    })?;
    if !parent_meta.is_dir() {
        return Err(PackageError::InvalidDestination(dest.to_path_buf()));
    }

    let task_bytes = serialize_payload(
        PackageCategory::TaskState,
        TASK_STATE_PATH,
        &inputs.task_state,
    )?;
    let policy_bytes = serialize_payload(PackageCategory::Policy, POLICY_PATH, &inputs.policy)?;
    let events_bytes = sealed.events_bytes.clone();
    let mut metadata_bytes: HashMap<String, Vec<u8>> = HashMap::new();
    metadata_bytes.insert(TASK_STATE_PATH.to_string(), task_bytes);
    metadata_bytes.insert(POLICY_PATH.to_string(), policy_bytes);
    metadata_bytes.insert(EVENTS_PATH.to_string(), events_bytes);
    metadata_bytes.insert(
        PROVIDER_META_PATH.to_string(),
        sealed.provider_meta_bytes.clone(),
    );

    let mut categories: Vec<CategoryRecord> = Vec::new();
    let task_record = metadata_record(
        PackageCategory::TaskState,
        vec![file_entry(
            TASK_STATE_PATH,
            metadata_bytes
                .get(TASK_STATE_PATH)
                .expect("task bytes inserted"),
            false,
        )],
    )?;
    categories.push(task_record);

    let provider_record = metadata_record(
        PackageCategory::ProviderState,
        sealed.provider_files.clone(),
    )?;
    categories.push(provider_record);

    let workspace_digest = category_digest(
        PackageCategory::Workspace,
        &sealed.workspace_files,
        &sealed.workspace_deleted_paths,
    );
    categories.push(CategoryRecord {
        category: PackageCategory::Workspace,
        digest: workspace_digest,
        files: Vec::new(),
    });

    let policy_record = metadata_record(
        PackageCategory::Policy,
        vec![file_entry(
            POLICY_PATH,
            metadata_bytes
                .get(POLICY_PATH)
                .expect("policy bytes inserted"),
            false,
        )],
    )?;
    categories.push(policy_record);

    if let Some(refs) = &inputs.secret_refs {
        let bytes = serialize_payload(PackageCategory::SecretRefs, SECRET_REFS_PATH, refs)?;
        let record = metadata_record(
            PackageCategory::SecretRefs,
            vec![file_entry(SECRET_REFS_PATH, &bytes, false)],
        )?;
        metadata_bytes.insert(SECRET_REFS_PATH.to_string(), bytes);
        categories.push(record);
    }
    if let Some(artifacts) = &inputs.artifacts {
        let bytes = serialize_payload(PackageCategory::Artifacts, ARTIFACTS_PATH, artifacts)?;
        let record = metadata_record(
            PackageCategory::Artifacts,
            vec![file_entry(ARTIFACTS_PATH, &bytes, false)],
        )?;
        metadata_bytes.insert(ARTIFACTS_PATH.to_string(), bytes);
        categories.push(record);
    }

    let events_record = metadata_record(PackageCategory::Events, sealed.events_files.clone())?;
    categories.push(events_record);

    let mut files = sealed.workspace_files.clone();
    files.sort_by(|a, b| {
        (&a.path, &a.sha256, a.size, a.executable).cmp(&(&b.path, &b.sha256, b.size, b.executable))
    });
    let mut deleted_paths = sealed.workspace_deleted_paths.clone();
    deleted_paths.sort();
    let mut handoff = HandoffManifest {
        schema_version: SCHEMA_VERSION,
        task_id: identity.task_id,
        execution_id: identity.execution_id,
        migration_id: identity.migration_id,
        source_platform: identity.source_platform,
        image_digest: identity.image_digest,
        agent_id: identity.agent_id,
        agent_version: identity.agent_version,
        files,
        deleted_paths,
    };
    handoff.canonicalize();

    let manifest = PackageManifest {
        schema_version: PACKAGE_SCHEMA_VERSION,
        handoff,
        categories,
        barrier: sealed.record().clone(),
    };
    manifest
        .validate(limits)
        .map_err(PackageError::Validation)?;
    let _review = manifest
        .validate_payload_metadata(&metadata_bytes)
        .map_err(PackageError::Validation)?;
    let manifest = manifest.canonicalized();
    manifest
        .validate(limits)
        .map_err(PackageError::Validation)?;
    let manifest_bytes =
        serde_json::to_vec(&manifest).map_err(|error| PackageError::ManifestParse(error))?;
    if manifest_bytes.len() > MAX_MANIFEST_BYTES {
        return Err(PackageError::ManifestTooLarge {
            actual: manifest_bytes.len(),
            limit: MAX_MANIFEST_BYTES,
        });
    }
    let manifest_digest = manifest.digest();

    let (mut output, temp_path) = create_temp_file(parent, dest_name)?;
    let mut guard = TempFileGuard::new(temp_path.clone());
    let io_at = |path: &Path, source: std::io::Error| PackageError::Io {
        path: path.to_path_buf(),
        source,
    };
    output
        .write_all(&ARCHIVE_MAGIC)
        .map_err(|source| io_at(&temp_path, source))?;
    output
        .write_all(&ARCHIVE_FORMAT_VERSION.to_be_bytes())
        .map_err(|source| io_at(&temp_path, source))?;
    output
        .write_all(&(manifest_bytes.len() as u64).to_be_bytes())
        .map_err(|source| io_at(&temp_path, source))?;
    output
        .write_all(&manifest_bytes)
        .map_err(|source| io_at(&temp_path, source))?;

    let mut archive_bytes = HEADER_BYTES as u64 + manifest_bytes.len() as u64;
    let entries = manifest.archive_files();
    let mut buffer = vec![0u8; READ_CHUNK_BYTES];
    for (archive_path, entry) in &entries {
        archive_bytes = archive_bytes
            .checked_add(entry.size)
            .ok_or(PackageError::ArchiveCorrupt("archive size overflow"))?;
        if let Some(logical_path) = archive_path.strip_prefix("workspace/") {
            if logical_path != entry.path {
                return Err(PackageError::ArchiveCorrupt(
                    "workspace archive path does not match manifest entry",
                ));
            }
            let identity = sealed
                .workspace_identities
                .get(logical_path)
                .ok_or_else(|| PackageError::WorkspaceChanged {
                    detail: format!("missing captured identity for {logical_path:?}"),
                })?;
            let source_path = workspace_path(&sealed.workspace_root, logical_path);
            if sealed.workspace_was_missing(logical_path) {
                return Err(PackageError::SourceChanged(source_path));
            }
            let mut file = match open_source_file(&source_path) {
                Ok(file) => file,
                Err(source) => {
                    let is_symlink = std::fs::symlink_metadata(&source_path)
                        .map(|meta| meta.file_type().is_symlink())
                        .unwrap_or(false);
                    if is_symlink || source.kind() == std::io::ErrorKind::NotFound {
                        sealed.mark_workspace_missing(logical_path);
                        return Err(PackageError::SourceChanged(source_path));
                    }
                    return Err(PackageError::Io {
                        path: source_path,
                        source,
                    });
                }
            };
            let opened = file
                .metadata()
                .map_err(|source| io_at(&source_path, source))?;
            if !opened.is_file() {
                return Err(PackageError::SourceChanged(source_path));
            }
            let opened_identity = object_identity_of(&opened, Some(&file));
            if opened_identity != *identity || metadata_nlink(&opened) > 1 {
                return Err(PackageError::SourceChanged(source_path));
            }
            let mut hasher = Sha256::new();
            let mut read_bytes = 0u64;
            loop {
                let count = file
                    .read(&mut buffer)
                    .map_err(|source| io_at(&source_path, source))?;
                if count == 0 {
                    break;
                }
                read_bytes += count as u64;
                if read_bytes > entry.size {
                    return Err(PackageError::WorkspaceChanged {
                        detail: format!("workspace file {logical_path:?} grew after capture"),
                    });
                }
                hasher.update(&buffer[..count]);
                output
                    .write_all(&buffer[..count])
                    .map_err(|source| io_at(&temp_path, source))?;
            }
            if read_bytes != entry.size {
                return Err(PackageError::WorkspaceChanged {
                    detail: format!("workspace file {logical_path:?} changed size after capture"),
                });
            }
            let after = file
                .metadata()
                .map_err(|source| io_at(&source_path, source))?;
            if object_identity_of(&after, Some(&file)) != opened_identity
                || metadata_nlink(&after) > 1
                || after.len() != opened.len()
            {
                return Err(PackageError::SourceChanged(source_path));
            }
            let actual = format!("sha256:{}", hex_of(&hasher.finalize()));
            if actual != entry.sha256 {
                return Err(PackageError::WorkspaceChanged {
                    detail: format!(
                        "workspace file {logical_path:?} content changed after capture"
                    ),
                });
            }
        } else {
            let bytes = if archive_path == PROVIDER_CHECKPOINT_PATH {
                &sealed.provider_checkpoint
            } else {
                metadata_bytes
                    .get(archive_path)
                    .ok_or(PackageError::ArchiveCorrupt(
                        "metadata entry missing from writer state",
                    ))?
            };
            let actual = format!("sha256:{}", crate::sha256_hex(bytes));
            if bytes.len() as u64 != entry.size || actual != entry.sha256 {
                return Err(PackageError::ArchiveCorrupt(
                    "metadata entry does not match manifest entry",
                ));
            }
            output
                .write_all(bytes)
                .map_err(|source| io_at(&temp_path, source))?;
        }
    }
    output
        .sync_all()
        .map_err(|source| io_at(&temp_path, source))?;
    drop(output);
    match std::fs::hard_link(&temp_path, dest) {
        Ok(()) => {}
        Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
            return Err(PackageError::DestinationExists(dest.to_path_buf()));
        }
        Err(source) => {
            return Err(PackageError::Io {
                path: dest.to_path_buf(),
                source,
            });
        }
    }
    let _ = std::fs::remove_file(&temp_path);
    guard.disarm();
    Ok(PackagedHandoff {
        manifest,
        manifest_digest,
        archive_bytes,
    })
}

fn read_archive_exact<R: Read>(reader: &mut R, buffer: &mut [u8]) -> Result<(), PackageError> {
    match reader.read_exact(buffer) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::UnexpectedEof => Err(
            PackageError::ArchiveCorrupt("truncated archive header or manifest"),
        ),
        Err(source) => Err(PackageError::Io {
            path: PathBuf::from("<archive>"),
            source,
        }),
    }
}

fn read_manifest_prefix<R: Read>(
    reader: &mut R,
    limits: ValidationLimits,
) -> Result<(PackageManifest, String, Vec<(String, FileEntry)>), PackageError> {
    let mut magic = [0u8; 8];
    read_archive_exact(reader, &mut magic)?;
    if magic != ARCHIVE_MAGIC {
        return Err(PackageError::ArchiveCorrupt("bad archive magic"));
    }
    let mut version_bytes = [0u8; 4];
    read_archive_exact(reader, &mut version_bytes)?;
    let version = u32::from_be_bytes(version_bytes);
    if version != ARCHIVE_FORMAT_VERSION {
        return Err(PackageError::UnsupportedArchiveFormat(version));
    }
    let mut length_bytes = [0u8; 8];
    read_archive_exact(reader, &mut length_bytes)?;
    let manifest_len = u64::from_be_bytes(length_bytes);
    if manifest_len > MAX_MANIFEST_BYTES as u64 {
        return Err(PackageError::ManifestTooLarge {
            actual: manifest_len.min(usize::MAX as u64) as usize,
            limit: MAX_MANIFEST_BYTES,
        });
    }
    let mut manifest_bytes = vec![0u8; manifest_len as usize];
    read_archive_exact(reader, &mut manifest_bytes)?;
    let manifest = PackageManifest::from_json_bytes(&manifest_bytes, limits)?;
    let digest = manifest.digest();
    let entries = manifest.archive_files();
    Ok((manifest, digest, entries))
}

fn split_safe_archive_path(archive_path: &str) -> Result<Vec<&str>, PackageError> {
    if crate::validate_logical_path(archive_path).is_err() {
        return Err(PackageError::UnsafeExtractionPath(archive_path.to_string()));
    }
    let parts: Vec<&str> = archive_path.split('/').collect();
    if parts.is_empty()
        || parts
            .iter()
            .any(|part| part.is_empty() || *part == "." || *part == "..")
    {
        return Err(PackageError::UnsafeExtractionPath(archive_path.to_string()));
    }
    Ok(parts)
}

struct Extractor {
    root: PathBuf,
    #[cfg(unix)]
    root_dir: File,
}

#[cfg(unix)]
mod unix_extract {
    use super::{PackageError, Path};
    use std::ffi::{CStr, CString, OsStr};
    use std::fs::File;
    use std::io;
    use std::os::fd::{AsRawFd, FromRawFd, RawFd};
    use std::os::unix::ffi::OsStrExt;
    use std::path::{Component, PathBuf};

    fn c_name(name: &OsStr, display: &Path) -> Result<CString, PackageError> {
        CString::new(name.as_bytes())
            .map_err(|_| PackageError::InvalidDestination(display.to_path_buf()))
    }

    pub(super) fn stat_kind_at(dir_fd: RawFd, name: &CStr) -> Option<u32> {
        let mut stat: libc::stat = unsafe { std::mem::zeroed() };
        let result =
            unsafe { libc::fstatat(dir_fd, name.as_ptr(), &mut stat, libc::AT_SYMLINK_NOFOLLOW) };
        (result == 0).then_some((stat.st_mode as u32) & (libc::S_IFMT as u32))
    }

    fn open_anchor(absolute: bool) -> Result<File, PackageError> {
        let (raw, path) = if absolute {
            (b"/\0".as_ptr().cast::<libc::c_char>(), PathBuf::from("/"))
        } else {
            (b".\0".as_ptr().cast::<libc::c_char>(), PathBuf::from("."))
        };
        let flags = libc::O_RDONLY | libc::O_DIRECTORY | libc::O_CLOEXEC;
        let fd = unsafe { libc::open(raw, flags) };
        if fd < 0 {
            return Err(PackageError::Io {
                path,
                source: io::Error::last_os_error(),
            });
        }
        Ok(unsafe { File::from_raw_fd(fd) })
    }

    fn mkdirat_component(dir_fd: RawFd, name: &CStr) -> Result<bool, io::Error> {
        let result = unsafe { libc::mkdirat(dir_fd, name.as_ptr(), 0o700) };
        if result == 0 {
            Ok(true)
        } else {
            let error = io::Error::last_os_error();
            if error.kind() == io::ErrorKind::AlreadyExists {
                Ok(false)
            } else {
                Err(error)
            }
        }
    }

    fn openat_dir(dir_fd: RawFd, name: &CStr) -> Result<File, io::Error> {
        let flags = libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC;
        let fd = unsafe { libc::openat(dir_fd, name.as_ptr(), flags) };
        if fd < 0 {
            Err(io::Error::last_os_error())
        } else {
            Ok(unsafe { File::from_raw_fd(fd) })
        }
    }

    fn classify_dir_error(
        dir_fd: RawFd,
        name: &CStr,
        display: PathBuf,
        source: io::Error,
        staging: bool,
    ) -> PackageError {
        match stat_kind_at(dir_fd, name) {
            Some(kind) if kind == libc::S_IFLNK as u32 => {
                if staging {
                    PackageError::StagingSymlink(display)
                } else {
                    PackageError::SymlinkDestination(display)
                }
            }
            Some(kind) if kind != libc::S_IFDIR as u32 => {
                if staging {
                    PackageError::InvalidDestination(display)
                } else {
                    PackageError::SymlinkDestination(display)
                }
            }
            Some(_) => PackageError::Io {
                path: display,
                source,
            },
            None => PackageError::Io {
                path: display,
                source,
            },
        }
    }

    pub(super) fn dir_is_empty(dir: &File, path: &Path) -> Result<bool, PackageError> {
        let duplicate = unsafe { libc::dup(dir.as_raw_fd()) };
        if duplicate < 0 {
            return Err(PackageError::Io {
                path: path.to_path_buf(),
                source: io::Error::last_os_error(),
            });
        }
        let handle = unsafe { libc::fdopendir(duplicate) };
        if handle.is_null() {
            let source = io::Error::last_os_error();
            unsafe { libc::close(duplicate) };
            return Err(PackageError::Io {
                path: path.to_path_buf(),
                source,
            });
        }
        let mut empty = true;
        loop {
            clear_errno();
            let entry = unsafe { libc::readdir(handle) };
            if entry.is_null() {
                let error = io::Error::last_os_error();
                if error.raw_os_error().unwrap_or(0) != 0 {
                    unsafe { libc::closedir(handle) };
                    return Err(PackageError::Io {
                        path: path.to_path_buf(),
                        source: error,
                    });
                }
                break;
            }
            let name = unsafe { CStr::from_ptr((*entry).d_name.as_ptr()) }.to_bytes();
            if name != b"." && name != b".." {
                empty = false;
                break;
            }
        }
        unsafe { libc::closedir(handle) };
        Ok(empty)
    }

    #[cfg(any(target_os = "linux", target_os = "android"))]
    fn clear_errno() {
        unsafe { *libc::__errno_location() = 0 };
    }

    #[cfg(any(
        target_os = "macos",
        target_os = "ios",
        target_os = "freebsd",
        target_os = "netbsd",
        target_os = "openbsd",
        target_os = "dragonfly"
    ))]
    fn clear_errno() {
        unsafe { *libc::__error() = 0 };
    }

    #[cfg(not(any(
        target_os = "linux",
        target_os = "android",
        target_os = "macos",
        target_os = "ios",
        target_os = "freebsd",
        target_os = "netbsd",
        target_os = "openbsd",
        target_os = "dragonfly"
    )))]
    fn clear_errno() {}

    pub(super) fn prepare(staging: &Path) -> Result<File, PackageError> {
        let absolute = staging.is_absolute();
        let mut anchor: Option<File> = None;
        let mut display = PathBuf::new();
        let mut last_created = false;
        if absolute {
            display.push("/");
        }
        for component in staging.components() {
            match component {
                Component::RootDir => {
                    if anchor.is_none() {
                        anchor = Some(open_anchor(true)?);
                    }
                    continue;
                }
                Component::CurDir => continue,
                Component::ParentDir | Component::Prefix(_) => {
                    return Err(PackageError::InvalidDestination(staging.to_path_buf()));
                }
                Component::Normal(name) => {
                    display.push(name);
                    if anchor.is_none() {
                        anchor = Some(open_anchor(absolute)?);
                    }
                    let parent = anchor.as_ref().expect("anchor initialized");
                    let parent_fd = parent.as_raw_fd();
                    let name = c_name(name, &display)?;
                    let created =
                        mkdirat_component(parent_fd, &name).map_err(|source| PackageError::Io {
                            path: display.clone(),
                            source,
                        })?;
                    match openat_dir(parent_fd, &name) {
                        Ok(next) => {
                            anchor = Some(next);
                            last_created = created;
                        }
                        Err(source) => {
                            return Err(classify_dir_error(
                                parent_fd,
                                &name,
                                display.clone(),
                                source,
                                true,
                            ));
                        }
                    }
                }
            }
        }
        let dir = anchor.ok_or_else(|| PackageError::InvalidDestination(staging.to_path_buf()))?;
        if !last_created && !dir_is_empty(&dir, staging)? {
            return Err(PackageError::StagingNotEmpty(staging.to_path_buf()));
        }
        let result = unsafe { libc::fchmod(dir.as_raw_fd(), 0o700) };
        if result != 0 {
            return Err(PackageError::Io {
                path: staging.to_path_buf(),
                source: io::Error::last_os_error(),
            });
        }
        Ok(dir)
    }

    pub(super) fn create_file(
        root_dir: &File,
        root: &Path,
        archive_path: &str,
    ) -> Result<File, PackageError> {
        let parts = super::split_safe_archive_path(archive_path)?;
        let root_fd = root_dir.as_raw_fd();
        let duplicate = unsafe { libc::dup(root_fd) };
        if duplicate < 0 {
            return Err(PackageError::Io {
                path: root.to_path_buf(),
                source: io::Error::last_os_error(),
            });
        }
        let mut current = unsafe { File::from_raw_fd(duplicate) };
        let mut display = root.to_path_buf();
        for part in &parts[..parts.len() - 1] {
            display.push(part);
            let name = c_name(OsStr::new(part), &display)?;
            let parent_fd = current.as_raw_fd();
            mkdirat_component(parent_fd, &name).map_err(|source| PackageError::Io {
                path: display.clone(),
                source,
            })?;
            match openat_dir(parent_fd, &name) {
                Ok(next) => current = next,
                Err(source) => {
                    return Err(classify_dir_error(
                        parent_fd,
                        &name,
                        display.clone(),
                        source,
                        false,
                    ));
                }
            }
        }
        let last = parts[parts.len() - 1];
        display.push(last);
        let name = c_name(OsStr::new(last), &display)?;
        let flags =
            libc::O_WRONLY | libc::O_CREAT | libc::O_EXCL | libc::O_NOFOLLOW | libc::O_CLOEXEC;
        let fd = unsafe {
            libc::openat(
                current.as_raw_fd(),
                name.as_ptr(),
                flags,
                0o600 as libc::c_uint,
            )
        };
        if fd < 0 {
            let source = io::Error::last_os_error();
            if stat_kind_at(current.as_raw_fd(), &name) == Some(libc::S_IFLNK as u32) {
                return Err(PackageError::SymlinkDestination(display));
            }
            return Err(PackageError::Io {
                path: display,
                source,
            });
        }
        Ok(unsafe { File::from_raw_fd(fd) })
    }
}

impl Extractor {
    #[cfg(unix)]
    fn prepare(staging: &Path) -> Result<Self, PackageError> {
        let root_dir = unix_extract::prepare(staging)?;
        Ok(Self {
            root: staging.to_path_buf(),
            root_dir,
        })
    }

    #[cfg(unix)]
    fn create_file(&self, archive_path: &str, _entry: &FileEntry) -> Result<File, PackageError> {
        unix_extract::create_file(&self.root_dir, &self.root, archive_path)
    }

    #[cfg(not(unix))]
    fn prepare(staging: &Path) -> Result<Self, PackageError> {
        match std::fs::symlink_metadata(staging) {
            Ok(metadata) => {
                if metadata.file_type().is_symlink() {
                    return Err(PackageError::StagingSymlink(staging.to_path_buf()));
                }
                if !metadata.is_dir() {
                    return Err(PackageError::InvalidDestination(staging.to_path_buf()));
                }
                let mut entries =
                    std::fs::read_dir(staging).map_err(|source| PackageError::Io {
                        path: staging.to_path_buf(),
                        source,
                    })?;
                if entries.next().is_some() {
                    return Err(PackageError::StagingNotEmpty(staging.to_path_buf()));
                }
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                std::fs::create_dir_all(staging).map_err(|source| PackageError::Io {
                    path: staging.to_path_buf(),
                    source,
                })?;
            }
            Err(source) => {
                return Err(PackageError::Io {
                    path: staging.to_path_buf(),
                    source,
                });
            }
        }
        Ok(Self {
            root: staging.to_path_buf(),
        })
    }

    #[cfg(not(unix))]
    fn create_file(&self, archive_path: &str, _entry: &FileEntry) -> Result<File, PackageError> {
        let parts = split_safe_archive_path(archive_path)?;
        let mut parent = self.root.clone();
        for part in &parts[..parts.len() - 1] {
            parent.push(part);
            match std::fs::symlink_metadata(&parent) {
                Ok(metadata) => {
                    if metadata.file_type().is_symlink() || !metadata.is_dir() {
                        return Err(PackageError::SymlinkDestination(parent));
                    }
                }
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                    match std::fs::create_dir(&parent) {
                        Ok(()) => {}
                        Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
                            let metadata =
                                std::fs::symlink_metadata(&parent).map_err(|source| {
                                    PackageError::Io {
                                        path: parent.clone(),
                                        source,
                                    }
                                })?;
                            if metadata.file_type().is_symlink() || !metadata.is_dir() {
                                return Err(PackageError::SymlinkDestination(parent));
                            }
                        }
                        Err(source) => {
                            return Err(PackageError::Io {
                                path: parent.clone(),
                                source,
                            });
                        }
                    }
                }
                Err(source) => {
                    return Err(PackageError::Io {
                        path: parent.clone(),
                        source,
                    });
                }
            }
        }
        let file_path = parent.join(parts[parts.len() - 1]);
        let mut options = OpenOptions::new();
        options.write(true).create_new(true);
        match options.open(&file_path) {
            Ok(file) => Ok(file),
            Err(error) => {
                let is_symlink = std::fs::symlink_metadata(&file_path)
                    .map(|metadata| metadata.file_type().is_symlink())
                    .unwrap_or(false);
                if is_symlink || error.kind() == std::io::ErrorKind::AlreadyExists {
                    if is_symlink {
                        return Err(PackageError::SymlinkDestination(file_path));
                    }
                }
                Err(PackageError::Io {
                    path: file_path,
                    source: error,
                })
            }
        }
    }
}

fn process_archive<R: Read>(
    mut reader: R,
    staging: Option<&Path>,
    limits: ValidationLimits,
) -> Result<UnpackedPackage, PackageError> {
    let (manifest, manifest_digest, entries) = read_manifest_prefix(&mut reader, limits)?;
    let extractor = match staging {
        Some(root) => Some(Extractor::prepare(root)?),
        None => None,
    };
    let mut metadata: HashMap<String, Vec<u8>> = HashMap::new();
    let mut buffer = vec![0u8; READ_CHUNK_BYTES];
    for (archive_path, entry) in entries {
        let capture = metadata_paths().contains(&archive_path.as_str());
        let mut captured: Option<Vec<u8>> = if capture {
            Some(Vec::with_capacity(entry.size as usize))
        } else {
            None
        };
        let mut file: Option<File> = match &extractor {
            Some(extractor) => Some(extractor.create_file(&archive_path, &entry)?),
            None => None,
        };
        let mut hasher = Sha256::new();
        let mut remaining = entry.size;
        while remaining > 0 {
            let want = remaining.min(buffer.len() as u64) as usize;
            let count = reader
                .read(&mut buffer[..want])
                .map_err(|source| PackageError::Io {
                    path: PathBuf::from("<archive>"),
                    source,
                })?;
            if count == 0 {
                return Err(PackageError::Truncated { path: archive_path });
            }
            hasher.update(&buffer[..count]);
            if let Some(bytes) = captured.as_mut() {
                bytes.extend_from_slice(&buffer[..count]);
            }
            if let Some(file) = file.as_mut() {
                file.write_all(&buffer[..count])
                    .map_err(|source| PackageError::Io {
                        path: staging
                            .map(|root| root.join(&archive_path))
                            .unwrap_or_else(|| PathBuf::from(&archive_path)),
                        source,
                    })?;
            }
            remaining -= count as u64;
        }
        if let Some(mut file) = file {
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt as _;
                let mode = if entry.executable { 0o700 } else { 0o600 };
                file.set_permissions(std::fs::Permissions::from_mode(mode))
                    .map_err(|source| PackageError::Io {
                        path: staging
                            .map(|root| root.join(&archive_path))
                            .unwrap_or_else(|| PathBuf::from(&archive_path)),
                        source,
                    })?;
            }
            file.flush().map_err(|source| PackageError::Io {
                path: staging
                    .map(|root| root.join(&archive_path))
                    .unwrap_or_else(|| PathBuf::from(&archive_path)),
                source,
            })?;
        }
        let actual = format!("sha256:{}", hex_of(&hasher.finalize()));
        if actual != entry.sha256 {
            return Err(PackageError::ContentHashMismatch { path: archive_path });
        }
        if let Some(bytes) = captured {
            metadata.insert(archive_path, bytes);
        }
    }
    let mut trailing = [0u8; 1];
    match reader.read(&mut trailing) {
        Ok(0) => {}
        Ok(_) => return Err(PackageError::TrailingData),
        Err(source) => {
            return Err(PackageError::Io {
                path: PathBuf::from("<archive>"),
                source,
            });
        }
    }
    let review = manifest
        .validate_payload_metadata(&metadata)
        .map_err(PackageError::Validation)?;
    Ok(UnpackedPackage {
        manifest,
        manifest_digest,
        review,
    })
}

/// Verifies an archive without writing anything to disk. The manifest is
/// bounded, parsed and validated before any payload byte is consumed; payload
/// entries are streamed at a fixed 64 KiB buffer and checked against manifest
/// sizes and hashes.
pub fn verify_package<R: Read>(
    reader: R,
    limits: ValidationLimits,
) -> Result<UnpackedPackage, PackageError> {
    process_archive(reader, None, limits)
}

/// Verifies an archive and extracts it into `staging` (which must be empty or
/// absent). Extraction refuses traversal/absolute paths, symlink destinations
/// and overwrites, and never carries symlinks from the archive. On error the
/// staging directory is left in place and must be discarded by the caller.
pub fn unpack_package<R: Read>(
    reader: R,
    staging: &Path,
    limits: ValidationLimits,
) -> Result<UnpackedPackage, PackageError> {
    process_archive(reader, Some(staging), limits)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::barrier::{is_valid_capture_id, BarrierSession, CaptureIdIssuer, SealedBarrier};
    use crate::package::{
        ArtifactEntry, CategoryRecord, EventCoverage, EventRecord, EventsSegment, PackageCategory,
        PackageValidationError, ProviderStateMeta, ResourceLimits, ReviewNotice, SecretRef,
        TaskPolicy, TaskState, ARTIFACTS_PATH, EVENTS_PATH, POLICY_PATH, PROVIDER_CHECKPOINT_PATH,
        PROVIDER_META_PATH, SECRET_REFS_PATH, TASK_STATE_PATH,
    };
    use crate::ValidationError;
    use std::io::Cursor;
    use std::sync::atomic::{AtomicUsize, Ordering};

    static TEMP_COUNTER: AtomicUsize = AtomicUsize::new(0);

    struct TempRoot {
        path: PathBuf,
    }

    impl TempRoot {
        fn new(tag: &str) -> Self {
            let id = TEMP_COUNTER.fetch_add(1, Ordering::SeqCst);
            let path = std::env::temp_dir().join(format!(
                "eb-handoff-e1-archive-{tag}-{}-{id}",
                std::process::id()
            ));
            let _ = std::fs::remove_dir_all(&path);
            std::fs::create_dir_all(&path).unwrap();
            let path = std::fs::canonicalize(&path).unwrap();
            Self { path }
        }

        fn path(&self) -> &Path {
            &self.path
        }
    }

    impl Drop for TempRoot {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.path);
        }
    }

    fn sample_identity() -> PackageIdentity {
        PackageIdentity {
            task_id: "task-e1".to_string(),
            execution_id: "exec-e1".to_string(),
            migration_id: "migration-e1".to_string(),
            source_platform: "linux-x86_64".to_string(),
            image_digest: format!("sha256:{}", "a".repeat(64)),
            agent_id: "opencode".to_string(),
            agent_version: "2.5.1".to_string(),
        }
    }

    fn sample_task_state() -> TaskState {
        TaskState {
            goal: "handoff to remote runner".to_string(),
            constraints: vec!["preserve permissions".to_string()],
            plan: vec!["seal barrier".to_string(), "write package".to_string()],
            current_stage: "packaging".to_string(),
            completed_work: vec!["barrier capture".to_string()],
            remaining_work: vec!["import".to_string()],
            recent_user_instruction: "write package".to_string(),
        }
    }

    fn sample_policy() -> TaskPolicy {
        TaskPolicy {
            tool_class_allowlist: vec!["read".to_string(), "write".to_string()],
            path_prefixes: vec!["src".to_string(), ".".to_string()],
            resource_limits: ResourceLimits {
                max_file_bytes: 1024,
                max_total_bytes: 4096,
                max_duration_secs: 300,
            },
            network_egress_allowlist: vec!["api.example.com:443".to_string()],
            reapproval_scopes: vec!["write".to_string()],
        }
    }

    fn sample_inputs() -> PackageInputs {
        PackageInputs {
            task_state: sample_task_state(),
            policy: sample_policy(),
            secret_refs: None,
            artifacts: None,
        }
    }

    fn sample_events() -> EventsSegment {
        EventsSegment {
            schema_version: 1,
            coverage: EventCoverage { from: 0, to: 2 },
            explicit_empty: false,
            events: vec![
                EventRecord {
                    seq: 0,
                    kind: "tool_call".to_string(),
                    tool_call_id: Some("call-0".to_string()),
                    tool_class: Some("write".to_string()),
                    exit_status: Some("ok".to_string()),
                    effect_confirmed: Some(true),
                    retry_allowed: Some(true),
                },
                EventRecord {
                    seq: 1,
                    kind: "user_message".to_string(),
                    tool_call_id: None,
                    tool_class: None,
                    exit_status: None,
                    effect_confirmed: None,
                    retry_allowed: None,
                },
            ],
        }
    }

    fn sample_meta() -> ProviderStateMeta {
        ProviderStateMeta {
            schema_version: 1,
            provider_event_cursor: 2,
            provider_revision: 9,
        }
    }

    fn write_workspace_file(root: &Path, relative: &str, bytes: &[u8], executable: bool) {
        let path = root.join(relative);
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).unwrap();
        }
        std::fs::write(&path, bytes).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            let mode = if executable { 0o755 } else { 0o644 };
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(mode)).unwrap();
        }
        #[cfg(not(unix))]
        let _ = executable;
    }

    fn seal_session(
        root: &Path,
        events: EventsSegment,
        meta: ProviderStateMeta,
        deleted_paths: Vec<String>,
    ) -> SealedBarrier {
        let mut session = BarrierSession::begin(
            CaptureIdIssuer::issue().unwrap(),
            ValidationLimits::default(),
        );
        let cursor = events.coverage.to;
        assert_eq!(meta.provider_event_cursor, cursor);
        session.capture_events(events).unwrap();
        session
            .capture_provider_state(meta, b"\x00checkpoint-slice\xff".to_vec())
            .unwrap();
        session.capture_workspace(root, deleted_paths).unwrap();
        session.seal().unwrap()
    }

    fn base_workspace(tag: &str) -> TempRoot {
        let root = TempRoot::new(tag);
        write_workspace_file(root.path(), "README.md", b"# handoff\n", false);
        write_workspace_file(root.path(), "src/main.rs", b"fn main() {}\n", true);
        write_workspace_file(root.path(), "caf\u{e9}.txt", b"unicode", false);
        root
    }

    fn write_bytes(
        identity: PackageIdentity,
        sealed: &SealedBarrier,
        inputs: &PackageInputs,
        limits: ValidationLimits,
    ) -> (Vec<u8>, PackagedHandoff) {
        let out = TempRoot::new("write");
        let dest = out.path().join("handoff.ebh");
        let packaged = write_package(&dest, identity, sealed, inputs, limits).unwrap();
        let bytes = std::fs::read(&dest).unwrap();
        (bytes, packaged)
    }

    fn split_archive(bytes: &[u8]) -> (PackageManifest, HashMap<String, Vec<u8>>) {
        assert_eq!(&bytes[..8], &ARCHIVE_MAGIC);
        assert_eq!(&bytes[8..12], &ARCHIVE_FORMAT_VERSION.to_be_bytes());
        let manifest_len = u64::from_be_bytes(bytes[12..20].try_into().unwrap()) as usize;
        let manifest = PackageManifest::from_json_bytes(
            &bytes[20..20 + manifest_len],
            ValidationLimits::default(),
        )
        .unwrap();
        let mut payloads = HashMap::new();
        let mut offset = 20 + manifest_len;
        for (path, entry) in manifest.archive_files() {
            let end = offset + entry.size as usize;
            payloads.insert(path, bytes[offset..end].to_vec());
            offset = end;
        }
        assert_eq!(offset, bytes.len());
        (manifest, payloads)
    }

    fn build_archive(manifest: &PackageManifest, payloads: &HashMap<String, Vec<u8>>) -> Vec<u8> {
        let canonical = manifest.canonicalized();
        let manifest_bytes = serde_json::to_vec(&canonical).unwrap();
        let mut out = Vec::new();
        out.extend_from_slice(&ARCHIVE_MAGIC);
        out.extend_from_slice(&ARCHIVE_FORMAT_VERSION.to_be_bytes());
        out.extend_from_slice(&(manifest_bytes.len() as u64).to_be_bytes());
        out.extend_from_slice(&manifest_bytes);
        for (path, entry) in canonical.archive_files() {
            let bytes = payloads
                .get(&path)
                .unwrap_or_else(|| panic!("missing payload for {path}"));
            assert_eq!(bytes.len() as u64, entry.size);
            out.extend_from_slice(bytes);
        }
        out
    }

    fn header_with_manifest_json(manifest_json: &[u8]) -> Vec<u8> {
        let mut out = Vec::new();
        out.extend_from_slice(&ARCHIVE_MAGIC);
        out.extend_from_slice(&ARCHIVE_FORMAT_VERSION.to_be_bytes());
        out.extend_from_slice(&(manifest_json.len() as u64).to_be_bytes());
        out.extend_from_slice(manifest_json);
        out
    }

    fn raw_archive(manifest: &PackageManifest) -> Vec<u8> {
        header_with_manifest_json(&serde_json::to_vec(manifest).unwrap())
    }

    fn resign_events_payload(
        manifest: &mut PackageManifest,
        payloads: &mut HashMap<String, Vec<u8>>,
        new_events: &EventsSegment,
    ) {
        let new_bytes = serde_json::to_vec(new_events).unwrap();
        payloads.insert(EVENTS_PATH.to_string(), new_bytes.clone());
        let record = manifest
            .categories
            .iter_mut()
            .find(|record| record.category == PackageCategory::Events)
            .unwrap();
        for file in &mut record.files {
            if file.path == EVENTS_PATH {
                *file = file_entry(EVENTS_PATH, &new_bytes, false);
            }
        }
        record.digest = category_digest(PackageCategory::Events, &record.files, &[]);
        manifest.barrier.events.content_sha256 = record.digest.clone();
    }

    fn resign_provider_meta_payload(
        manifest: &mut PackageManifest,
        payloads: &mut HashMap<String, Vec<u8>>,
        new_meta: &ProviderStateMeta,
    ) {
        let new_bytes = serde_json::to_vec(new_meta).unwrap();
        payloads.insert(PROVIDER_META_PATH.to_string(), new_bytes.clone());
        let record = manifest
            .categories
            .iter_mut()
            .find(|record| record.category == PackageCategory::ProviderState)
            .unwrap();
        let checkpoint = payloads.get(PROVIDER_CHECKPOINT_PATH).unwrap().clone();
        let mut files = vec![
            file_entry(PROVIDER_META_PATH, &new_bytes, false),
            file_entry(PROVIDER_CHECKPOINT_PATH, &checkpoint, false),
        ];
        files.sort_by(|a, b| a.path.cmp(&b.path));
        record.files = files;
        record.digest = category_digest(PackageCategory::ProviderState, &record.files, &[]);
        manifest.barrier.provider_state.content_sha256 = record.digest.clone();
    }

    fn resign_task_payload(
        manifest: &mut PackageManifest,
        payloads: &mut HashMap<String, Vec<u8>>,
        new_task_bytes: &[u8],
    ) {
        payloads.insert(TASK_STATE_PATH.to_string(), new_task_bytes.to_vec());
        let record = manifest
            .categories
            .iter_mut()
            .find(|record| record.category == PackageCategory::TaskState)
            .unwrap();
        record.files = vec![file_entry(TASK_STATE_PATH, new_task_bytes, false)];
        record.digest = category_digest(PackageCategory::TaskState, &record.files, &[]);
    }

    #[test]
    fn writer_verify_unpack_roundtrip_and_determinism() {
        let root = base_workspace("roundtrip");
        let sealed = seal_session(
            root.path(),
            sample_events(),
            sample_meta(),
            vec!["old/deleted.txt".to_string()],
        );
        let inputs = PackageInputs {
            task_state: sample_task_state(),
            policy: sample_policy(),
            secret_refs: Some(vec![SecretRef {
                name: "API_KEY".to_string(),
                provider: "vault".to_string(),
            }]),
            artifacts: Some(vec![ArtifactEntry {
                logical_path: "out/report.txt".to_string(),
                size: 3,
                sha256: format!("sha256:{}", crate::sha256_hex(b"abc")),
                source: "workspace".to_string(),
            }]),
        };
        let (bytes, packaged) = write_bytes(
            sample_identity(),
            &sealed,
            &inputs,
            ValidationLimits::default(),
        );
        assert_eq!(packaged.archive_bytes as usize, bytes.len());
        assert_eq!(&bytes[..8], &ARCHIVE_MAGIC);
        assert!(packaged.manifest_digest.starts_with("sha256:"));
        assert_eq!(packaged.manifest_digest.len(), 7 + 64);
        assert_eq!(packaged.manifest.schema_version, PACKAGE_SCHEMA_VERSION);
        assert_eq!(packaged.manifest.categories.len(), 7);
        assert_eq!(packaged.manifest.barrier.capture_id, sealed.capture_id());
        assert!(is_valid_capture_id(&packaged.manifest.barrier.capture_id));
        assert_eq!(
            packaged
                .manifest
                .handoff
                .files
                .iter()
                .map(|entry| entry.path.as_str())
                .collect::<Vec<_>>(),
            vec!["README.md", "caf\u{e9}.txt", "src/main.rs"]
        );
        assert_eq!(
            packaged.manifest.handoff.deleted_paths,
            vec!["old/deleted.txt"]
        );
        assert_eq!(
            packaged.manifest.barrier.events.content_sha256,
            packaged
                .manifest
                .categories
                .iter()
                .find(|record| record.category == PackageCategory::Events)
                .unwrap()
                .digest
        );

        let (bytes2, packaged2) = write_bytes(
            sample_identity(),
            &sealed,
            &inputs,
            ValidationLimits::default(),
        );
        assert_eq!(bytes, bytes2);
        assert_eq!(packaged.manifest_digest, packaged2.manifest_digest);

        let verified = verify_package(Cursor::new(&bytes), ValidationLimits::default()).unwrap();
        assert_eq!(verified.manifest, packaged.manifest);
        assert_eq!(verified.manifest_digest, packaged.manifest_digest);
        assert!(!verified.review.requires_review());
        let verified_again =
            verify_package(Cursor::new(&bytes), ValidationLimits::default()).unwrap();
        assert_eq!(verified_again.manifest_digest, packaged.manifest_digest);

        let out = TempRoot::new("unpack");
        let staging = out.path().join("staging");
        let unpacked =
            unpack_package(Cursor::new(&bytes), &staging, ValidationLimits::default()).unwrap();
        assert_eq!(unpacked.manifest, packaged.manifest);
        assert_eq!(unpacked.manifest_digest, packaged.manifest_digest);
        assert_eq!(
            std::fs::read(staging.join("workspace/README.md")).unwrap(),
            b"# handoff\n"
        );
        assert_eq!(
            std::fs::read(staging.join("workspace/src/main.rs")).unwrap(),
            b"fn main() {}\n"
        );
        assert_eq!(
            std::fs::read(staging.join("workspace/caf\u{e9}.txt")).unwrap(),
            b"unicode"
        );
        assert_eq!(
            std::fs::read(staging.join(PROVIDER_CHECKPOINT_PATH)).unwrap(),
            b"\x00checkpoint-slice\xff"
        );
        let extracted_task: TaskState =
            serde_json::from_slice(&std::fs::read(staging.join(TASK_STATE_PATH)).unwrap()).unwrap();
        assert_eq!(extracted_task, sample_task_state());
        let extracted_policy: TaskPolicy =
            serde_json::from_slice(&std::fs::read(staging.join(POLICY_PATH)).unwrap()).unwrap();
        assert_eq!(extracted_policy, sample_policy());
        let extracted_events: EventsSegment =
            serde_json::from_slice(&std::fs::read(staging.join(EVENTS_PATH)).unwrap()).unwrap();
        assert_eq!(extracted_events, sample_events());
        let extracted_refs: Vec<SecretRef> =
            serde_json::from_slice(&std::fs::read(staging.join(SECRET_REFS_PATH)).unwrap())
                .unwrap();
        assert_eq!(extracted_refs, inputs.secret_refs.clone().unwrap());
        let extracted_artifacts: Vec<ArtifactEntry> =
            serde_json::from_slice(&std::fs::read(staging.join(ARTIFACTS_PATH)).unwrap()).unwrap();
        assert_eq!(extracted_artifacts, inputs.artifacts.clone().unwrap());

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            let dir_mode = std::fs::symlink_metadata(&staging)
                .unwrap()
                .permissions()
                .mode()
                & 0o777;
            assert_eq!(dir_mode, 0o700);
            let exec_mode = std::fs::symlink_metadata(staging.join("workspace/src/main.rs"))
                .unwrap()
                .permissions()
                .mode()
                & 0o777;
            assert_eq!(exec_mode, 0o700);
            let plain_mode = std::fs::symlink_metadata(staging.join("workspace/README.md"))
                .unwrap()
                .permissions()
                .mode()
                & 0o777;
            assert_eq!(plain_mode, 0o600);
            let subdir_mode = std::fs::symlink_metadata(staging.join("workspace/src"))
                .unwrap()
                .permissions()
                .mode()
                & 0o777;
            assert_eq!(subdir_mode, 0o700);
            // No symlinks are carried or created by extraction.
            fn assert_no_symlinks(path: &Path) {
                for entry in std::fs::read_dir(path).unwrap() {
                    let entry = entry.unwrap();
                    let metadata = std::fs::symlink_metadata(entry.path()).unwrap();
                    assert!(!metadata.file_type().is_symlink());
                    if metadata.is_dir() {
                        assert_no_symlinks(&entry.path());
                    }
                }
            }
            assert_no_symlinks(&staging);
        }
    }

    #[test]
    fn writer_rejects_existing_destination_and_invalid_inputs() {
        let root = base_workspace("dest");
        let sealed = seal_session(root.path(), sample_events(), sample_meta(), Vec::new());
        let out = TempRoot::new("destout");
        let dest = out.path().join("package.ebh");
        std::fs::write(&dest, b"original").unwrap();
        assert!(matches!(
            write_package(
                &dest,
                sample_identity(),
                &sealed,
                &sample_inputs(),
                ValidationLimits::default()
            ),
            Err(PackageError::DestinationExists(path)) if path == dest
        ));
        assert_eq!(std::fs::read(&dest).unwrap(), b"original");

        #[cfg(unix)]
        {
            let target = out.path().join("target");
            std::fs::write(&target, b"target-original").unwrap();
            let link = out.path().join("link.ebh");
            std::os::unix::fs::symlink(&target, &link).unwrap();
            assert!(matches!(
                write_package(
                    &link,
                    sample_identity(),
                    &sealed,
                    &sample_inputs(),
                    ValidationLimits::default()
                ),
                Err(PackageError::DestinationExists(_))
            ));
            assert_eq!(std::fs::read(&target).unwrap(), b"target-original");
        }

        assert!(matches!(
            write_package(
                Path::new(""),
                sample_identity(),
                &sealed,
                &sample_inputs(),
                ValidationLimits::default()
            ),
            Err(PackageError::InvalidDestination(_))
        ));

        let mut invalid_task = sample_inputs();
        invalid_task.task_state.goal = " ".to_string();
        let fresh = out.path().join("invalid-task.ebh");
        assert!(matches!(
            write_package(
                &fresh,
                sample_identity(),
                &sealed,
                &invalid_task,
                ValidationLimits::default()
            ),
            Err(PackageError::Validation(
                PackageValidationError::InvalidCategoryPayload {
                    category: PackageCategory::TaskState,
                    ..
                }
            ))
        ));
        assert!(!fresh.exists());

        let mut invalid_refs = sample_inputs();
        invalid_refs.secret_refs = Some(vec![SecretRef {
            name: String::new(),
            provider: "vault".to_string(),
        }]);
        let fresh = out.path().join("invalid-refs.ebh");
        assert!(matches!(
            write_package(
                &fresh,
                sample_identity(),
                &sealed,
                &invalid_refs,
                ValidationLimits::default()
            ),
            Err(PackageError::Validation(
                PackageValidationError::InvalidSecretRef { .. }
            ))
        ));
        assert!(!fresh.exists());

        let mut invalid_policy = sample_inputs();
        invalid_policy.policy.resource_limits.max_total_bytes = 1;
        let fresh = out.path().join("invalid-policy.ebh");
        assert!(matches!(
            write_package(
                &fresh,
                sample_identity(),
                &sealed,
                &invalid_policy,
                ValidationLimits::default()
            ),
            Err(PackageError::Validation(
                PackageValidationError::InvalidPolicy { .. }
            ))
        ));
        assert!(!fresh.exists());
    }

    #[test]
    fn writer_rejects_workspace_changed_after_capture_and_cleans_temp() {
        let root = base_workspace("changed");
        let sealed = seal_session(root.path(), sample_events(), sample_meta(), Vec::new());
        let out = TempRoot::new("changedout");
        let dest = out.path().join("changed.ebh");

        // Same inode + same size + restored mtime: identity checks pass, so
        // the streaming content hash must be what catches the stale workspace.
        let readme = root.path().join("README.md");
        let captured_mtime = std::fs::symlink_metadata(&readme)
            .unwrap()
            .modified()
            .unwrap();
        {
            use std::io::Write as _;
            let mut file = OpenOptions::new().write(true).open(&readme).unwrap();
            file.write_all(b"# HANDOFF\n").unwrap();
            file.flush().unwrap();
            file.set_modified(captured_mtime).unwrap();
        }
        assert_eq!(std::fs::read(&readme).unwrap().len(), b"# handoff\n".len());
        assert!(matches!(
            write_package(
                &dest,
                sample_identity(),
                &sealed,
                &sample_inputs(),
                ValidationLimits::default()
            ),
            Err(PackageError::WorkspaceChanged { .. })
        ));
        assert!(!dest.exists());
        assert_eq!(std::fs::read_dir(out.path()).unwrap().count(), 0);

        let root2 = base_workspace("replaced");
        let sealed2 = seal_session(root2.path(), sample_events(), sample_meta(), Vec::new());
        let dest2 = out.path().join("replaced.ebh");
        #[cfg(unix)]
        let pinned_inode = File::open(root2.path().join("src/main.rs")).unwrap();
        std::fs::remove_file(root2.path().join("src/main.rs")).unwrap();
        write_workspace_file(root2.path(), "src/main.rs", b"fn main() {}\n", true);
        let result = write_package(
            &dest2,
            sample_identity(),
            &sealed2,
            &sample_inputs(),
            ValidationLimits::default(),
        );
        #[cfg(unix)]
        {
            drop(pinned_inode);
            assert!(matches!(result, Err(PackageError::SourceChanged(_))));
        }
        #[cfg(not(unix))]
        assert!(matches!(
            result,
            Err(PackageError::SourceChanged(_)) | Err(PackageError::WorkspaceChanged { .. })
        ));
        assert!(!dest2.exists());
        assert_eq!(std::fs::read_dir(out.path()).unwrap().count(), 0);
    }

    #[test]
    fn writer_tracks_object_identity_and_observed_missing_history() {
        let root = base_workspace("identity");
        let sealed = seal_session(root.path(), sample_events(), sample_meta(), Vec::new());
        let readme = root.path().join("README.md");
        let before = File::open(&readme).unwrap();
        let before_meta = before.metadata().unwrap();
        let before_identity = object_identity_of(&before_meta, Some(&before));
        {
            use std::io::Write as _;
            let mut file = OpenOptions::new().write(true).open(&readme).unwrap();
            file.write_all(b"# other!!\n").unwrap();
            file.flush().unwrap();
        }
        let after = File::open(&readme).unwrap();
        let after_meta = after.metadata().unwrap();
        let after_identity = object_identity_of(&after_meta, Some(&after));
        assert_eq!(
            before_identity, after_identity,
            "in-place content changes keep object identity; content is a new version"
        );
        let base_identity = crate::ObjectIdentity {
            dev: 1,
            ino: 2,
            created: Some(std::time::SystemTime::UNIX_EPOCH),
            generation: Some(7),
        };
        assert_ne!(
            base_identity,
            crate::ObjectIdentity {
                generation: Some(8),
                ..base_identity
            },
            "inode generation distinguishes reused inode objects"
        );
        assert_ne!(
            base_identity,
            crate::ObjectIdentity {
                created: Some(
                    std::time::SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(1)
                ),
                ..base_identity
            },
            "creation time distinguishes replacement objects"
        );
        let _ = sealed;

        let out = TempRoot::new("missingout");
        let dest = out.path().join("marked.ebh");
        let marked_root = base_workspace("markedroot");
        let marked_sealed = seal_session(
            marked_root.path(),
            sample_events(),
            sample_meta(),
            Vec::new(),
        );
        marked_sealed.mark_workspace_missing("README.md");
        assert!(marked_sealed.workspace_was_missing("README.md"));
        assert!(matches!(
            write_package(
                &dest,
                sample_identity(),
                &marked_sealed,
                &sample_inputs(),
                ValidationLimits::default()
            ),
            Err(PackageError::SourceChanged(_))
        ));
        assert!(!dest.exists());

        let actual_root = base_workspace("actualmissing");
        let actual_sealed = seal_session(
            actual_root.path(),
            sample_events(),
            sample_meta(),
            Vec::new(),
        );
        std::fs::remove_file(actual_root.path().join("README.md")).unwrap();
        assert!(!actual_sealed.workspace_was_missing("README.md"));
        let dest2 = out.path().join("actual.ebh");
        assert!(matches!(
            write_package(
                &dest2,
                sample_identity(),
                &actual_sealed,
                &sample_inputs(),
                ValidationLimits::default()
            ),
            Err(PackageError::SourceChanged(_))
        ));
        assert!(actual_sealed.workspace_was_missing("README.md"));
        assert!(!dest2.exists());
    }

    #[test]
    fn verify_rejects_bad_magic_version_truncation_trailing_and_corruption() {
        let root = base_workspace("corrupt");
        let sealed = seal_session(root.path(), sample_events(), sample_meta(), Vec::new());
        let (bytes, _) = write_bytes(
            sample_identity(),
            &sealed,
            &sample_inputs(),
            ValidationLimits::default(),
        );
        let limits = ValidationLimits::default();

        let mut bad_magic = bytes.clone();
        bad_magic[0] ^= 0xff;
        assert!(matches!(
            verify_package(Cursor::new(&bad_magic), limits),
            Err(PackageError::ArchiveCorrupt("bad archive magic"))
        ));

        let mut bad_version = bytes.clone();
        bad_version[8..12].copy_from_slice(&2u32.to_be_bytes());
        assert!(matches!(
            verify_package(Cursor::new(&bad_version), limits),
            Err(PackageError::UnsupportedArchiveFormat(2))
        ));

        assert!(matches!(
            verify_package(Cursor::new(&bytes[..10]), limits),
            Err(PackageError::ArchiveCorrupt(_))
        ));
        assert!(matches!(
            verify_package(Cursor::new(&bytes[..bytes.len() - 1]), limits),
            Err(PackageError::Truncated { .. })
        ));

        let mut trailing = bytes.clone();
        trailing.push(0);
        assert!(matches!(
            verify_package(Cursor::new(&trailing), limits),
            Err(PackageError::TrailingData)
        ));

        let mut mutated_payload = bytes.clone();
        let last = mutated_payload.len() - 1;
        mutated_payload[last] ^= 0x01;
        assert!(matches!(
            verify_package(Cursor::new(&mutated_payload), limits),
            Err(PackageError::ContentHashMismatch { .. })
        ));

        let mut huge_len = bytes.clone();
        huge_len[12..20].copy_from_slice(&((MAX_MANIFEST_BYTES as u64) + 1).to_be_bytes());
        assert!(matches!(
            verify_package(Cursor::new(&huge_len), limits),
            Err(PackageError::ManifestTooLarge { .. })
        ));

        let mut short_manifest = bytes[..20].to_vec();
        short_manifest[12..20].copy_from_slice(&100u64.to_be_bytes());
        short_manifest.extend_from_slice(b"{}");
        assert!(matches!(
            verify_package(Cursor::new(&short_manifest), limits),
            Err(PackageError::ArchiveCorrupt(_))
        ));

        let bad_json = header_with_manifest_json(b"{not json");
        assert!(matches!(
            verify_package(Cursor::new(&bad_json), limits),
            Err(PackageError::ManifestParse(_))
        ));
    }

    #[test]
    fn verify_and_unpack_reject_hostile_manifest_before_materialization() {
        let root = base_workspace("hostilemanifest");
        let sealed = seal_session(root.path(), sample_events(), sample_meta(), Vec::new());
        let (bytes, _) = write_bytes(
            sample_identity(),
            &sealed,
            &sample_inputs(),
            ValidationLimits::default(),
        );
        let (manifest, _) = split_archive(&bytes);
        let limits = ValidationLimits::default();

        for bad_path in [
            "../escape",
            "/etc/passwd",
            "src/../../escape",
            "C:/secret",
            "a\\b",
            "src//file",
            "src/./file",
            "CON",
            "nul.txt",
            "trailing.",
            " leading",
            "trailing ",
        ] {
            let mut tampered = manifest.clone();
            tampered.handoff.files[0].path = bad_path.to_string();
            let raw = raw_archive(&tampered);
            assert!(
                matches!(
                    verify_package(Cursor::new(&raw), limits),
                    Err(PackageError::Validation(PackageValidationError::Manifest(
                        ValidationError::InvalidPath(_)
                    )))
                ),
                "{bad_path:?}"
            );
            let out = TempRoot::new("hostileout");
            let staging = out.path().join("staging");
            assert!(matches!(
                unpack_package(Cursor::new(&raw), &staging, limits),
                Err(PackageError::Validation(PackageValidationError::Manifest(
                    ValidationError::InvalidPath(_)
                )))
            ));
            assert!(!staging.exists(), "{bad_path:?} materialized staging");
        }

        for (a, b) in [
            ("Src/File", "src/file"),
            ("caf\u{e9}.txt", "cafe\u{301}.txt"),
            ("folder", "folder/child"),
        ] {
            let mut tampered = manifest.clone();
            tampered.handoff.files = vec![file_entry(a, b"a", false), file_entry(b, b"b", false)];
            assert!(matches!(
                verify_package(Cursor::new(&raw_archive(&tampered)), limits),
                Err(PackageError::Validation(PackageValidationError::Manifest(
                    ValidationError::DuplicatePath(_)
                )))
            ));
        }

        let mut unknown_category_json = serde_json::to_value(&manifest).unwrap();
        unknown_category_json["categories"][0]["category"] = serde_json::json!("pid");
        let raw = header_with_manifest_json(&serde_json::to_vec(&unknown_category_json).unwrap());
        assert!(matches!(
            verify_package(Cursor::new(&raw), limits),
            Err(PackageError::ManifestParse(_))
        ));

        let mut unknown_field_json = serde_json::to_value(&manifest).unwrap();
        unknown_field_json["rogue"] = serde_json::json!(true);
        let raw = header_with_manifest_json(&serde_json::to_vec(&unknown_field_json).unwrap());
        assert!(matches!(
            verify_package(Cursor::new(&raw), limits),
            Err(PackageError::ManifestParse(_))
        ));

        let mut missing_required = manifest.clone();
        missing_required
            .categories
            .retain(|record| record.category != PackageCategory::TaskState);
        assert!(matches!(
            verify_package(Cursor::new(&raw_archive(&missing_required)), limits),
            Err(PackageError::Validation(
                PackageValidationError::MissingRequiredCategory(PackageCategory::TaskState)
            ))
        ));

        let mut rejected = manifest.clone();
        rejected.categories.push(CategoryRecord {
            category: PackageCategory::ProcessHandles,
            digest: format!("sha256:{}", "b".repeat(64)),
            files: Vec::new(),
        });
        assert!(matches!(
            verify_package(Cursor::new(&raw_archive(&rejected)), limits),
            Err(PackageError::Validation(
                PackageValidationError::RejectedCategory(PackageCategory::ProcessHandles)
            ))
        ));

        let mut missing_file = manifest.clone();
        let task = missing_file
            .categories
            .iter_mut()
            .find(|record| record.category == PackageCategory::TaskState)
            .unwrap();
        task.files.clear();
        assert!(matches!(
            verify_package(Cursor::new(&raw_archive(&missing_file)), limits),
            Err(PackageError::Validation(
                PackageValidationError::MissingCategoryFile {
                    category: PackageCategory::TaskState,
                    path: TASK_STATE_PATH
                }
            ))
        ));

        let mut bad_digest = manifest.clone();
        let task = bad_digest
            .categories
            .iter_mut()
            .find(|record| record.category == PackageCategory::TaskState)
            .unwrap();
        task.digest = format!("sha256:{}", "c".repeat(64));
        assert!(matches!(
            verify_package(Cursor::new(&raw_archive(&bad_digest)), limits),
            Err(PackageError::Validation(
                PackageValidationError::CategoryDigestMismatch {
                    category: PackageCategory::TaskState,
                    ..
                }
            ))
        ));
    }

    #[test]
    fn misalignment_probe_same_capture_id_and_hashes_with_stale_provider_rejected() {
        let root = base_workspace("misalign");
        let sealed = seal_session(root.path(), sample_events(), sample_meta(), Vec::new());
        assert_eq!(sealed.record().provider_state.event_cursor, 2);
        let (bytes, _packaged) = write_bytes(
            sample_identity(),
            &sealed,
            &sample_inputs(),
            ValidationLimits::default(),
        );
        let limits = ValidationLimits::default();

        // Positive control: the valid package verifies.
        verify_package(Cursor::new(&bytes), limits).unwrap();

        // Probe 1: provider_state/meta.json in payload is stale (cursor 1 < 2)
        // while all category hashes, barrier hashes and capture_id are recomputed
        // and consistent.
        let (mut manifest, mut payloads) = split_archive(&bytes);
        let original_id = manifest.barrier.capture_id.clone();
        let mut stale_meta = sample_meta();
        stale_meta.provider_event_cursor = 1;
        resign_provider_meta_payload(&mut manifest, &mut payloads, &stale_meta);
        assert_eq!(manifest.barrier.capture_id, original_id);
        manifest.validate(limits).unwrap();
        let stale_bytes = build_archive(&manifest, &payloads);
        let (stale_manifest, stale_payloads) = split_archive(&stale_bytes);
        assert_eq!(stale_manifest.barrier.capture_id, original_id);
        assert_eq!(
            stale_manifest.barrier.provider_state.content_sha256,
            stale_manifest
                .categories
                .iter()
                .find(|record| record.category == PackageCategory::ProviderState)
                .unwrap()
                .digest
        );
        assert_eq!(
            stale_payloads.get(PROVIDER_META_PATH).unwrap(),
            &serde_json::to_vec(&stale_meta).unwrap()
        );
        assert!(matches!(
            verify_package(Cursor::new(&stale_bytes), limits),
            Err(PackageError::Validation(
                PackageValidationError::ProviderStateStale {
                    observed: 1,
                    expected: 2
                }
            ))
        ));
        let out = TempRoot::new("misalignout");
        let staging = out.path().join("stale");
        assert!(matches!(
            unpack_package(Cursor::new(&stale_bytes), &staging, limits),
            Err(PackageError::Validation(
                PackageValidationError::ProviderStateStale {
                    observed: 1,
                    expected: 2
                }
            ))
        ));
        assert!(
            staging.join("workspace/README.md").exists(),
            "structural validation passes before payload streaming; semantic payload rejection happens after staging materialization and the caller must discard staging"
        );

        // Probe 2: barrier binding cursor is stale while hashes are all correct.
        let (mut manifest, payloads) = split_archive(&bytes);
        manifest.barrier.provider_state.event_cursor = 1;
        manifest.validate(limits).unwrap_err();
        assert!(matches!(
            verify_package(Cursor::new(&build_archive(&manifest, &payloads)), limits),
            Err(PackageError::Validation(
                PackageValidationError::ProviderStateStale {
                    observed: 1,
                    expected: 2
                }
            ))
        ));

        // Probe 3: events interval has a gap (seq 1 removed, coverage still
        // [0,2)) while events hash + barrier hash are recomputed and capture_id
        // is unchanged.
        let (mut manifest, mut payloads) = split_archive(&bytes);
        let mut gapped = sample_events();
        gapped.events.truncate(1);
        resign_events_payload(&mut manifest, &mut payloads, &gapped);
        assert_eq!(manifest.barrier.capture_id, original_id);
        manifest.validate(limits).unwrap();
        let gapped_bytes = build_archive(&manifest, &payloads);
        assert!(matches!(
            verify_package(Cursor::new(&gapped_bytes), limits),
            Err(PackageError::Validation(
                PackageValidationError::EventSequenceMismatch {
                    expected: 2,
                    actual: 1
                }
            ))
        ));

        // Probe 4: capture_id mismatched on one binding, hashes untouched.
        let (mut manifest, payloads) = split_archive(&bytes);
        let other_id = CaptureIdIssuer::issue().unwrap().as_str().to_string();
        assert_ne!(other_id, original_id);
        manifest.barrier.events.capture_id = other_id.clone();
        manifest.validate(limits).unwrap_err();
        assert!(matches!(
            verify_package(Cursor::new(&build_archive(&manifest, &payloads)), limits),
            Err(PackageError::Validation(
                PackageValidationError::BarrierCaptureIdMismatch {
                    category: "events",
                    ..
                }
            ))
        ));

        // Probe 5: capture order tampered while hashes and capture_id match.
        let (mut manifest, payloads) = split_archive(&bytes);
        manifest.barrier.provider_state.capture_seq = 2;
        manifest.validate(limits).unwrap_err();
        assert!(matches!(
            verify_package(Cursor::new(&build_archive(&manifest, &payloads)), limits),
            Err(PackageError::Validation(
                PackageValidationError::BarrierCaptureOrder {
                    category: "provider_state",
                    expected: 1,
                    actual: 2
                }
            ))
        ));

        // Probe 6: payload semantic tamper with unknown field re-signed so all
        // hashes and capture_id are consistent; payload parsing must reject.
        let (mut manifest, mut payloads) = split_archive(&bytes);
        let mut task_value: serde_json::Value =
            serde_json::from_slice(payloads.get(TASK_STATE_PATH).unwrap()).unwrap();
        task_value["rogue"] = serde_json::json!("field");
        let task_bytes = serde_json::to_vec(&task_value).unwrap();
        resign_task_payload(&mut manifest, &mut payloads, &task_bytes);
        manifest.validate(limits).unwrap();
        let rogue_bytes = build_archive(&manifest, &payloads);
        assert!(matches!(
            verify_package(Cursor::new(&rogue_bytes), limits),
            Err(PackageError::Validation(
                PackageValidationError::InvalidCategoryPayload {
                    category: PackageCategory::TaskState,
                    ..
                }
            ))
        ));
    }

    #[test]
    fn explicit_empty_events_roundtrip_and_review_notices_survive_import() {
        let root = TempRoot::new("emptyevent");
        let empty_events = EventsSegment {
            schema_version: 1,
            coverage: EventCoverage { from: 4, to: 4 },
            explicit_empty: true,
            events: Vec::new(),
        };
        let mut meta = sample_meta();
        meta.provider_event_cursor = 4;
        let sealed = seal_session(root.path(), empty_events, meta, Vec::new());
        let (bytes, packaged) = write_bytes(
            sample_identity(),
            &sealed,
            &sample_inputs(),
            ValidationLimits::default(),
        );
        let verified = verify_package(Cursor::new(&bytes), ValidationLimits::default()).unwrap();
        assert_eq!(
            verified.manifest.barrier.events.coverage,
            EventCoverage { from: 4, to: 4 }
        );
        assert_eq!(
            verified.manifest.barrier.events.capture_id,
            verified.manifest.barrier.capture_id
        );
        assert_eq!(verified.manifest_digest, packaged.manifest_digest);

        let root2 = TempRoot::new("needsreview");
        let mut review_events = sample_events();
        review_events.events[0].effect_confirmed = Some(false);
        review_events.events[0].retry_allowed = Some(false);
        let sealed2 = seal_session(root2.path(), review_events, sample_meta(), Vec::new());
        let (bytes2, _) = write_bytes(
            sample_identity(),
            &sealed2,
            &sample_inputs(),
            ValidationLimits::default(),
        );
        let verified = verify_package(Cursor::new(&bytes2), ValidationLimits::default()).unwrap();
        assert!(verified.review.requires_review());
        assert_eq!(
            verified.review.notices,
            vec![
                ReviewNotice::EffectUnconfirmed {
                    tool_call_id: "call-0".to_string()
                },
                ReviewNotice::RetryDisallowed {
                    tool_call_id: "call-0".to_string()
                },
            ]
        );
    }

    #[test]
    fn unpack_staging_policy_rejects_symlink_nonempty_and_non_directory() {
        let root = base_workspace("stagingpolicy");
        let sealed = seal_session(root.path(), sample_events(), sample_meta(), Vec::new());
        let (bytes, _) = write_bytes(
            sample_identity(),
            &sealed,
            &sample_inputs(),
            ValidationLimits::default(),
        );
        let limits = ValidationLimits::default();
        let out = TempRoot::new("stagingout");

        let file_staging = out.path().join("file-staging");
        std::fs::write(&file_staging, b"not a dir").unwrap();
        assert!(matches!(
            unpack_package(Cursor::new(&bytes), &file_staging, limits),
            Err(PackageError::InvalidDestination(_))
        ));
        assert!(matches!(
            unpack_package(Cursor::new(&bytes), out.path(), limits),
            Err(PackageError::StagingNotEmpty(_))
        ));

        let nonempty = out.path().join("nonempty");
        std::fs::create_dir(&nonempty).unwrap();
        std::fs::write(nonempty.join("stale"), b"x").unwrap();
        assert!(matches!(
            unpack_package(Cursor::new(&bytes), &nonempty, limits),
            Err(PackageError::StagingNotEmpty(_))
        ));
        assert_eq!(std::fs::read_dir(&nonempty).unwrap().count(), 1);

        let empty = out.path().join("empty");
        std::fs::create_dir(&empty).unwrap();
        unpack_package(Cursor::new(&bytes), &empty, limits).unwrap();
        assert!(empty.join("workspace/README.md").exists());

        #[cfg(unix)]
        {
            let outside = TempRoot::new("stagingoutside");
            std::fs::write(outside.path().join("keep"), b"keep").unwrap();
            let link = out.path().join("link-staging");
            std::os::unix::fs::symlink(outside.path(), &link).unwrap();
            assert!(matches!(
                unpack_package(Cursor::new(&bytes), &link, limits),
                Err(PackageError::StagingSymlink(_))
            ));
            assert_eq!(std::fs::read_dir(outside.path()).unwrap().count(), 1);
        }
    }

    #[test]
    #[cfg(unix)]
    fn unpack_rejects_symlink_parent_component_even_when_staging_absent() {
        let root = base_workspace("symlinkparent");
        let sealed = seal_session(root.path(), sample_events(), sample_meta(), Vec::new());
        let (bytes, _) = write_bytes(
            sample_identity(),
            &sealed,
            &sample_inputs(),
            ValidationLimits::default(),
        );
        let limits = ValidationLimits::default();
        let base = TempRoot::new("symlinkbase");
        let outside = TempRoot::new("symlinkoutside");
        std::fs::write(outside.path().join("keep.txt"), b"keep").unwrap();
        let link = base.path().join("link");
        std::os::unix::fs::symlink(outside.path(), &link).unwrap();

        let staging = base.path().join("link/child");
        assert!(!staging.exists());
        assert!(matches!(
            unpack_package(Cursor::new(&bytes), &staging, limits),
            Err(PackageError::StagingSymlink(_))
        ));
        assert!(!outside.path().join("child").exists());
        assert_eq!(std::fs::read_dir(outside.path()).unwrap().count(), 1);
        assert!(std::fs::symlink_metadata(&staging).is_err());

        let existing_child = outside.path().join("child2");
        std::fs::create_dir(&existing_child).unwrap();
        let existing_staging = base.path().join("link/child2");
        assert!(matches!(
            unpack_package(Cursor::new(&bytes), &existing_staging, limits),
            Err(PackageError::StagingSymlink(_))
        ));
        assert_eq!(std::fs::read_dir(&existing_child).unwrap().count(), 0);
    }

    #[test]
    fn extractor_rejects_symlink_destinations_and_unsafe_paths() {
        let staging = TempRoot::new("extractor");
        let extractor = Extractor::prepare(staging.path()).unwrap();
        let entry = file_entry("x", b"evil", false);
        for bad in [
            "",
            "/absolute",
            "../escape",
            "a/../b",
            "a/./b",
            "a//b",
            "a\\b",
            "C:file",
            "CON",
            "nul.txt",
            "foo.",
        ] {
            assert!(
                matches!(
                    split_safe_archive_path(bad),
                    Err(PackageError::UnsafeExtractionPath(_))
                ),
                "{bad:?}"
            );
            assert!(matches!(
                extractor.create_file(bad, &entry),
                Err(PackageError::UnsafeExtractionPath(_))
            ));
        }
        assert!(split_safe_archive_path("workspace/src/main.rs").is_ok());
        assert!(split_safe_archive_path("task_state/task.json").is_ok());
        assert!(split_safe_archive_path("workspace/caf\u{e9}.txt").is_ok());

        #[cfg(unix)]
        {
            let outside = TempRoot::new("extractoroutside");
            std::fs::write(outside.path().join("secret.txt"), b"keep").unwrap();
            std::fs::create_dir(outside.path().join("dir")).unwrap();

            let dir_link = staging.path().join("dirlink");
            std::os::unix::fs::symlink(outside.path().join("dir"), &dir_link).unwrap();
            assert!(matches!(
                extractor.create_file("dirlink/escape.txt", &entry),
                Err(PackageError::SymlinkDestination(_))
            ));
            assert!(!outside.path().join("dir/escape.txt").exists());

            let file_link = staging.path().join("filelink");
            std::os::unix::fs::symlink(outside.path().join("secret.txt"), &file_link).unwrap();
            assert!(matches!(
                extractor.create_file("filelink", &entry),
                Err(PackageError::SymlinkDestination(_))
            ));
            assert_eq!(
                std::fs::read(outside.path().join("secret.txt")).unwrap(),
                b"keep"
            );

            std::fs::write(staging.path().join("blocker"), b"file").unwrap();
            assert!(matches!(
                extractor.create_file("blocker/child.txt", &entry),
                Err(PackageError::SymlinkDestination(_))
            ));
        }
    }
}
