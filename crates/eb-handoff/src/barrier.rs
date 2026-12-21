use crate::package::{
    category_digest, validate_events_segment, EventCoverage, EventsSegment, PackageCategory,
    PackageValidationError, ProviderStateMeta, EVENTS_PATH, MAX_CATEGORY_METADATA_BYTES,
    PROVIDER_CHECKPOINT_PATH, PROVIDER_META_PATH,
};
use crate::{
    collect_file_entries, file_entry, hex_of, metadata_nlink, object_identity_of, open_source_file,
    validate_logical_path, CollectionError, FileEntry, HandoffManifest, ObjectIdentity,
    ValidationError, ValidationLimits, SCHEMA_VERSION,
};
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::fmt;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

const CAPTURE_ID_PREFIX: &str = "cap_";
const CAPTURE_ID_RANDOM_BYTES: usize = 16;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BarrierCategory {
    Events,
    ProviderState,
    Workspace,
}

impl BarrierCategory {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Events => "events",
            Self::ProviderState => "provider_state",
            Self::Workspace => "workspace",
        }
    }
}

impl fmt::Display for BarrierCategory {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct EventsBinding {
    pub capture_id: String,
    pub capture_seq: u32,
    pub content_sha256: String,
    pub coverage: EventCoverage,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProviderStateBinding {
    pub capture_id: String,
    pub capture_seq: u32,
    pub content_sha256: String,
    pub event_cursor: u64,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WorkspaceBinding {
    pub capture_id: String,
    pub capture_seq: u32,
    pub content_sha256: String,
}

/// Contract record binding the three barrier captures to one `capture_id`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BarrierRecord {
    pub capture_id: String,
    pub events: EventsBinding,
    pub provider_state: ProviderStateBinding,
    pub workspace: WorkspaceBinding,
}

/// `capture_id` is issued once per barrier by the orchestrator as `cap_`
/// followed by 32 lowercase hex characters (128 random bits).
pub fn is_valid_capture_id(id: &str) -> bool {
    let Some(hex) = id.strip_prefix(CAPTURE_ID_PREFIX) else {
        return false;
    };
    hex.len() == CAPTURE_ID_RANDOM_BYTES * 2
        && hex
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
}

/// An orchestrator-issued barrier correlation identifier. Construct it either
/// by parsing an externally issued value or through [`CaptureIdIssuer::issue`];
/// [`BarrierSession`] only binds an already-issued identifier and never invents
/// one for the caller.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CaptureId(String);

impl CaptureId {
    pub fn parse(value: impl Into<String>) -> Result<Self, BarrierError> {
        let value = value.into();
        if is_valid_capture_id(&value) {
            Ok(Self(value))
        } else {
            Err(BarrierError::InvalidCaptureId(value))
        }
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for CaptureId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// Orchestrator-side issuer for fresh `capture_id` values. This is the only
/// public way to mint a new identifier; the session receives a [`CaptureId`]
/// value supplied by the orchestrator.
pub struct CaptureIdIssuer;

impl CaptureIdIssuer {
    pub fn issue() -> Result<CaptureId, BarrierError> {
        let mut bytes = [0u8; CAPTURE_ID_RANDOM_BYTES];
        getrandom::fill(&mut bytes)
            .map_err(|error| BarrierError::GenerateRandom(error.to_string()))?;
        Ok(CaptureId(format!("{CAPTURE_ID_PREFIX}{}", hex_of(&bytes))))
    }
}

#[derive(Debug)]
pub enum BarrierError {
    GenerateRandom(String),
    InvalidCaptureId(String),
    OutOfOrder {
        expected: BarrierCategory,
        actual: BarrierCategory,
    },
    AlreadyCaptured(BarrierCategory),
    MissingCapture(BarrierCategory),
    Events(PackageValidationError),
    ProviderState(PackageValidationError),
    ProviderStateStale {
        observed: u64,
        expected: u64,
    },
    ProviderStateAhead {
        observed: u64,
        expected: u64,
    },
    MetadataTooLarge {
        path: &'static str,
        size: u64,
        limit: u64,
    },
    WorkspaceCollection(CollectionError),
    WorkspaceInvalid(ValidationError),
    InvalidDeletedPath(String),
    UnsupportedWorkspaceForm {
        path: String,
        form: &'static str,
    },
    SourceChanged(PathBuf),
    Io {
        path: PathBuf,
        source: std::io::Error,
    },
}

impl fmt::Display for BarrierError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::GenerateRandom(detail) => {
                write!(f, "generating capture_id failed: {detail}")
            }
            Self::InvalidCaptureId(id) => write!(f, "invalid capture_id {id:?}"),
            Self::OutOfOrder { expected, actual } => write!(
                f,
                "barrier capture out of order: expected {expected}, got {actual}"
            ),
            Self::AlreadyCaptured(category) => {
                write!(f, "barrier category {category} was already captured")
            }
            Self::MissingCapture(category) => {
                write!(f, "barrier is missing required capture {category}")
            }
            Self::Events(error) => write!(f, "invalid events capture: {error}"),
            Self::ProviderState(error) => write!(f, "invalid provider state capture: {error}"),
            Self::ProviderStateStale { observed, expected } => write!(
                f,
                "provider state is stale: provider_event_cursor {observed} does not cover event cursor {expected}"
            ),
            Self::ProviderStateAhead { observed, expected } => write!(
                f,
                "provider state is misaligned: provider_event_cursor {observed} exceeds event cursor {expected}"
            ),
            Self::MetadataTooLarge { path, size, limit } => {
                write!(f, "metadata {path:?} size {size} exceeds limit {limit}")
            }
            Self::WorkspaceCollection(error) => error.fmt(f),
            Self::WorkspaceInvalid(error) => error.fmt(f),
            Self::InvalidDeletedPath(path) => {
                write!(f, "invalid deleted workspace path {path:?}")
            }
            Self::UnsupportedWorkspaceForm { path, form } => {
                write!(f, "unsupported workspace form {form} at {path:?}")
            }
            Self::SourceChanged(path) => {
                write!(f, "workspace source changed during capture: {}", path.display())
            }
            Self::Io { path, source } => write!(f, "io error at {}: {source}", path.display()),
        }
    }
}

impl std::error::Error for BarrierError {}

#[derive(Clone, Debug)]
struct CapturedEvents {
    segment: EventsSegment,
    bytes: Vec<u8>,
    files: Vec<FileEntry>,
    digest: String,
}

#[derive(Clone, Debug)]
struct CapturedProvider {
    meta: ProviderStateMeta,
    meta_bytes: Vec<u8>,
    checkpoint: Vec<u8>,
    files: Vec<FileEntry>,
    digest: String,
}

#[derive(Clone, Debug)]
struct CapturedWorkspace {
    root: PathBuf,
    files: Vec<FileEntry>,
    deleted_paths: Vec<String>,
    identities: HashMap<String, ObjectIdentity>,
    digest: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum NextCapture {
    Events,
    ProviderState,
    Workspace,
    Sealed,
}

/// Orchestrates one barrier. The capture order is fixed by this state machine
/// (events -> provider state -> workspace); a packer can only consume a
/// `SealedBarrier`, so it cannot attach a newer label to previously captured
/// data.
pub struct BarrierSession {
    capture_id: String,
    limits: ValidationLimits,
    next: NextCapture,
    events: Option<CapturedEvents>,
    provider: Option<CapturedProvider>,
    workspace: Option<CapturedWorkspace>,
}

impl BarrierSession {
    pub fn begin(capture_id: CaptureId, limits: ValidationLimits) -> Self {
        Self {
            capture_id: capture_id.0,
            limits,
            next: NextCapture::Events,
            events: None,
            provider: None,
            workspace: None,
        }
    }

    pub fn capture_id(&self) -> &str {
        &self.capture_id
    }

    pub fn limits(&self) -> ValidationLimits {
        self.limits
    }

    fn check_stage(
        &self,
        expected: NextCapture,
        actual: BarrierCategory,
        already: Option<BarrierCategory>,
    ) -> Result<(), BarrierError> {
        if self.next == expected {
            return Ok(());
        }
        if let Some(category) = already {
            if category == actual {
                return Err(BarrierError::AlreadyCaptured(category));
            }
        }
        let expected_category = match self.next {
            NextCapture::Events => BarrierCategory::Events,
            NextCapture::ProviderState => BarrierCategory::ProviderState,
            NextCapture::Workspace => BarrierCategory::Workspace,
            NextCapture::Sealed => BarrierCategory::Workspace,
        };
        Err(BarrierError::OutOfOrder {
            expected: expected_category,
            actual,
        })
    }

    /// Captures the event segment (including an explicit empty segment; empty
    /// segments still need a declared closed coverage interval and are bound to
    /// the same `capture_id`).
    pub fn capture_events(&mut self, segment: EventsSegment) -> Result<(), BarrierError> {
        self.check_stage(
            NextCapture::Events,
            BarrierCategory::Events,
            self.events.as_ref().map(|_| BarrierCategory::Events),
        )?;
        let review = validate_events_segment(&segment, None).map_err(BarrierError::Events)?;
        // Review state is recomputed on import from the same payload.
        let _ = review;
        let bytes = serde_json::to_vec(&segment).map_err(|error| {
            BarrierError::Events(PackageValidationError::InvalidCategoryPayload {
                category: PackageCategory::Events,
                path: EVENTS_PATH.to_string(),
                detail: error.to_string(),
            })
        })?;
        if bytes.len() as u64 > MAX_CATEGORY_METADATA_BYTES {
            return Err(BarrierError::MetadataTooLarge {
                path: EVENTS_PATH,
                size: bytes.len() as u64,
                limit: MAX_CATEGORY_METADATA_BYTES,
            });
        }
        if bytes.len() as u64 > self.limits.max_file_size {
            return Err(BarrierError::Events(PackageValidationError::Manifest(
                ValidationError::FileTooLarge {
                    path: EVENTS_PATH.to_string(),
                    actual: bytes.len() as u64,
                    limit: self.limits.max_file_size,
                },
            )));
        }
        if bytes.len() as u64 > self.limits.max_total_size {
            return Err(BarrierError::Events(PackageValidationError::Manifest(
                ValidationError::PackageTooLarge {
                    actual: bytes.len() as u64,
                    limit: self.limits.max_total_size,
                },
            )));
        }
        let files = vec![file_entry(EVENTS_PATH, &bytes, false)];
        let digest = category_digest(PackageCategory::Events, &files, &[]);
        self.events = Some(CapturedEvents {
            segment,
            bytes,
            files,
            digest,
        });
        self.next = NextCapture::ProviderState;
        Ok(())
    }

    /// Captures provider state. The provider cursor must equal the captured
    /// event cursor `coverage.to`; a stale provider snapshot is rejected so the
    /// orchestrator keeps waiting instead of letting a misaligned checkpoint
    /// through. On rejection the session stays at this stage and the capture can
    /// be retried once the provider has caught up.
    pub fn capture_provider_state(
        &mut self,
        meta: ProviderStateMeta,
        checkpoint: Vec<u8>,
    ) -> Result<(), BarrierError> {
        self.check_stage(
            NextCapture::ProviderState,
            BarrierCategory::ProviderState,
            self.provider
                .as_ref()
                .map(|_| BarrierCategory::ProviderState),
        )?;
        let events = self
            .events
            .as_ref()
            .ok_or(BarrierError::MissingCapture(BarrierCategory::Events))?;
        let expected_cursor = events.segment.coverage.to;
        if meta.schema_version != 1 {
            return Err(BarrierError::ProviderState(
                PackageValidationError::UnsupportedPayloadSchema {
                    category: PackageCategory::ProviderState,
                    version: meta.schema_version,
                },
            ));
        }
        match meta.provider_event_cursor.cmp(&expected_cursor) {
            std::cmp::Ordering::Less => {
                return Err(BarrierError::ProviderStateStale {
                    observed: meta.provider_event_cursor,
                    expected: expected_cursor,
                });
            }
            std::cmp::Ordering::Greater => {
                return Err(BarrierError::ProviderStateAhead {
                    observed: meta.provider_event_cursor,
                    expected: expected_cursor,
                });
            }
            std::cmp::Ordering::Equal => {}
        }
        let meta_bytes = serde_json::to_vec(&meta).map_err(|error| {
            BarrierError::ProviderState(PackageValidationError::InvalidCategoryPayload {
                category: PackageCategory::ProviderState,
                path: PROVIDER_META_PATH.to_string(),
                detail: error.to_string(),
            })
        })?;
        if meta_bytes.len() as u64 > MAX_CATEGORY_METADATA_BYTES {
            return Err(BarrierError::MetadataTooLarge {
                path: PROVIDER_META_PATH,
                size: meta_bytes.len() as u64,
                limit: MAX_CATEGORY_METADATA_BYTES,
            });
        }
        if meta_bytes.len() as u64 > self.limits.max_file_size {
            return Err(BarrierError::ProviderState(
                PackageValidationError::Manifest(ValidationError::FileTooLarge {
                    path: PROVIDER_META_PATH.to_string(),
                    actual: meta_bytes.len() as u64,
                    limit: self.limits.max_file_size,
                }),
            ));
        }
        let checkpoint_size = checkpoint.len() as u64;
        if checkpoint_size > self.limits.max_file_size {
            return Err(BarrierError::ProviderState(
                PackageValidationError::Manifest(ValidationError::FileTooLarge {
                    path: PROVIDER_CHECKPOINT_PATH.to_string(),
                    actual: checkpoint_size,
                    limit: self.limits.max_file_size,
                }),
            ));
        }
        if meta_bytes.len() as u64 + checkpoint_size > self.limits.max_total_size {
            return Err(BarrierError::ProviderState(
                PackageValidationError::Manifest(ValidationError::PackageTooLarge {
                    actual: meta_bytes.len() as u64 + checkpoint_size,
                    limit: self.limits.max_total_size,
                }),
            ));
        }
        let mut files = vec![
            file_entry(PROVIDER_META_PATH, &meta_bytes, false),
            file_entry(PROVIDER_CHECKPOINT_PATH, &checkpoint, false),
        ];
        files.sort_by(|a, b| a.path.cmp(&b.path));
        let digest = category_digest(PackageCategory::ProviderState, &files, &[]);
        self.provider = Some(CapturedProvider {
            meta,
            meta_bytes,
            checkpoint,
            files,
            digest,
        });
        self.next = NextCapture::Workspace;
        Ok(())
    }

    /// Captures the workspace snapshot after quiescence. File identities are
    /// snapshotted now; the packer must reopen the same objects and re-verify
    /// content, so a workspace changed after capture cannot be packaged under
    /// this barrier label.
    pub fn capture_workspace(
        &mut self,
        root: &Path,
        deleted_paths: Vec<String>,
    ) -> Result<(), BarrierError> {
        self.check_stage(
            NextCapture::Workspace,
            BarrierCategory::Workspace,
            self.workspace.as_ref().map(|_| BarrierCategory::Workspace),
        )?;
        for path in &deleted_paths {
            validate_logical_path(path)
                .map_err(|_| BarrierError::InvalidDeletedPath(path.clone()))?;
        }
        let files =
            collect_file_entries(root, self.limits).map_err(BarrierError::WorkspaceCollection)?;
        for entry in &files {
            if let Some(form) = unsupported_workspace_path_form(&entry.path) {
                return Err(BarrierError::UnsupportedWorkspaceForm {
                    path: entry.path.clone(),
                    form,
                });
            }
        }
        let manifest = HandoffManifest {
            schema_version: SCHEMA_VERSION,
            task_id: "workspace".to_string(),
            execution_id: "workspace".to_string(),
            migration_id: "workspace".to_string(),
            source_platform: "workspace".to_string(),
            image_digest: format!("sha256:{}", "0".repeat(64)),
            agent_id: "workspace".to_string(),
            agent_version: "workspace".to_string(),
            files: files.clone(),
            deleted_paths: deleted_paths.clone(),
        };
        manifest
            .validate(self.limits)
            .map_err(BarrierError::WorkspaceInvalid)?;
        let mut identities = HashMap::new();
        for entry in &files {
            let path = workspace_path(root, &entry.path);
            let mut file = open_source_file(&path).map_err(|source| BarrierError::Io {
                path: path.clone(),
                source,
            })?;
            let metadata = file.metadata().map_err(|source| BarrierError::Io {
                path: path.clone(),
                source,
            })?;
            if !metadata.is_file() {
                return Err(BarrierError::SourceChanged(path));
            }
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt as _;
                if metadata.permissions().mode() & 0o7000 != 0 {
                    return Err(BarrierError::UnsupportedWorkspaceForm {
                        path: entry.path.clone(),
                        form: "special permission bits (setuid/setgid/sticky)",
                    });
                }
            }
            if metadata_nlink(&metadata) > 1 || metadata.len() != entry.size {
                return Err(BarrierError::SourceChanged(path));
            }
            let mut prefix = [0u8; 64];
            let read = file.read(&mut prefix).map_err(|source| BarrierError::Io {
                path: path.clone(),
                source,
            })?;
            if prefix[..read].starts_with(LFS_POINTER_PREFIX) {
                return Err(BarrierError::UnsupportedWorkspaceForm {
                    path: entry.path.clone(),
                    form: "git-lfs pointer",
                });
            }
            let identity = object_identity_of(&metadata, Some(&file));
            identities.insert(entry.path.clone(), identity);
        }
        let digest = category_digest(PackageCategory::Workspace, &files, &deleted_paths);
        self.workspace = Some(CapturedWorkspace {
            root: root.to_path_buf(),
            files,
            deleted_paths,
            identities,
            digest,
        });
        self.next = NextCapture::Sealed;
        Ok(())
    }

    pub fn seal(self) -> Result<SealedBarrier, BarrierError> {
        let events = self
            .events
            .ok_or(BarrierError::MissingCapture(BarrierCategory::Events))?;
        let provider = self
            .provider
            .ok_or(BarrierError::MissingCapture(BarrierCategory::ProviderState))?;
        let workspace = self
            .workspace
            .ok_or(BarrierError::MissingCapture(BarrierCategory::Workspace))?;
        let record = BarrierRecord {
            capture_id: self.capture_id.clone(),
            events: EventsBinding {
                capture_id: self.capture_id.clone(),
                capture_seq: 0,
                content_sha256: events.digest.clone(),
                coverage: events.segment.coverage,
            },
            provider_state: ProviderStateBinding {
                capture_id: self.capture_id.clone(),
                capture_seq: 1,
                content_sha256: provider.digest.clone(),
                event_cursor: provider.meta.provider_event_cursor,
            },
            workspace: WorkspaceBinding {
                capture_id: self.capture_id.clone(),
                capture_seq: 2,
                content_sha256: workspace.digest.clone(),
            },
        };
        Ok(SealedBarrier {
            capture_id: self.capture_id,
            record,
            events_bytes: events.bytes,
            events_files: events.files,
            provider_meta_bytes: provider.meta_bytes,
            provider_checkpoint: provider.checkpoint,
            provider_files: provider.files,
            workspace_root: workspace.root,
            workspace_files: workspace.files,
            workspace_deleted_paths: workspace.deleted_paths,
            workspace_identities: workspace.identities,
            workspace_missing: Mutex::new(HashSet::new()),
        })
    }
}

const LFS_POINTER_PREFIX: &[u8] = b"version https://git-lfs.github.com/spec/v1";

fn unsupported_workspace_path_form(logical_path: &str) -> Option<&'static str> {
    let components: Vec<&str> = logical_path.split('/').collect();
    if components.iter().any(|component| *component == ".git") {
        return Some("git metadata / worktree or submodule .git entry");
    }
    if components.last() == Some(&".gitmodules") {
        return Some("git submodule configuration (.gitmodules)");
    }
    None
}

pub(crate) fn workspace_path(root: &Path, logical_path: &str) -> PathBuf {
    let mut path = root.to_path_buf();
    for component in logical_path.split('/') {
        path.push(component);
    }
    path
}

/// Result of a completed barrier. Only [`BarrierSession::seal`] produces this
/// type, so the archive writer never accepts caller-supplied labels.
pub struct SealedBarrier {
    capture_id: String,
    record: BarrierRecord,
    pub(crate) events_bytes: Vec<u8>,
    pub(crate) events_files: Vec<FileEntry>,
    pub(crate) provider_meta_bytes: Vec<u8>,
    pub(crate) provider_checkpoint: Vec<u8>,
    pub(crate) provider_files: Vec<FileEntry>,
    pub(crate) workspace_root: PathBuf,
    pub(crate) workspace_files: Vec<FileEntry>,
    pub(crate) workspace_deleted_paths: Vec<String>,
    pub(crate) workspace_identities: HashMap<String, ObjectIdentity>,
    pub(crate) workspace_missing: Mutex<HashSet<String>>,
}

impl SealedBarrier {
    pub fn capture_id(&self) -> &str {
        &self.capture_id
    }

    pub fn record(&self) -> &BarrierRecord {
        &self.record
    }

    pub(crate) fn workspace_was_missing(&self, logical_path: &str) -> bool {
        self.workspace_missing
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .contains(logical_path)
    }

    pub(crate) fn mark_workspace_missing(&self, logical_path: &str) {
        self.workspace_missing
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .insert(logical_path.to_string());
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::package::{
        category_digest, EventRecord, PackageValidationError, EVENTS_PATH, PROVIDER_CHECKPOINT_PATH,
    };
    use std::collections::HashSet;
    use std::sync::atomic::{AtomicUsize, Ordering};

    static TEMP_COUNTER: AtomicUsize = AtomicUsize::new(0);

    struct TempRoot {
        path: PathBuf,
    }

    impl TempRoot {
        fn new(tag: &str) -> Self {
            let id = TEMP_COUNTER.fetch_add(1, Ordering::SeqCst);
            let path = std::env::temp_dir().join(format!(
                "eb-handoff-e1-barrier-{tag}-{}-{id}",
                std::process::id()
            ));
            let _ = std::fs::remove_dir_all(&path);
            std::fs::create_dir_all(&path).unwrap();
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

    fn events(from: u64, to: u64) -> EventsSegment {
        let mut records = Vec::new();
        for seq in from..to {
            records.push(EventRecord {
                seq,
                kind: if seq % 2 == 0 {
                    "tool_call".to_string()
                } else {
                    "user_message".to_string()
                },
                tool_call_id: (seq % 2 == 0).then(|| format!("call-{seq}")),
                tool_class: (seq % 2 == 0).then(|| "read".to_string()),
                exit_status: (seq % 2 == 0).then(|| "ok".to_string()),
                effect_confirmed: (seq % 2 == 0).then_some(true),
                retry_allowed: (seq % 2 == 0).then_some(true),
            });
        }
        EventsSegment {
            schema_version: 1,
            coverage: EventCoverage { from, to },
            explicit_empty: false,
            events: records,
        }
    }

    fn meta(cursor: u64) -> ProviderStateMeta {
        ProviderStateMeta {
            schema_version: 1,
            provider_event_cursor: cursor,
            provider_revision: 3,
        }
    }

    fn issue_capture_id() -> CaptureId {
        CaptureIdIssuer::issue().unwrap()
    }

    fn capture_events_and_provider(session: &mut BarrierSession, coverage_to: u64) {
        session.capture_events(events(0, coverage_to)).unwrap();
        session
            .capture_provider_state(meta(coverage_to), b"checkpoint".to_vec())
            .unwrap();
    }

    #[test]
    fn capture_id_format_uniqueness_and_validation() {
        let mut seen = HashSet::new();
        for _ in 0..64 {
            let issued = CaptureIdIssuer::issue().unwrap();
            let id = issued.as_str();
            assert!(is_valid_capture_id(id), "{id}");
            assert_eq!(id.len(), 36);
            assert!(id.starts_with("cap_"));
            assert_eq!(CaptureId::parse(id).unwrap(), issued);
            assert!(seen.insert(id.to_string()));
        }
        for invalid in [
            "",
            "cap_",
            "cap_ABCDEF",
            "not-a-cap",
            "cap_0000000000000000000000000000000g",
        ] {
            assert!(matches!(
                CaptureId::parse(invalid),
                Err(BarrierError::InvalidCaptureId(value)) if value == invalid
            ));
        }
        assert!(is_valid_capture_id(&format!("cap_{}", "0".repeat(32))));
        for bad in [
            String::new(),
            "cap_".to_string(),
            format!("cap_{}", "A".repeat(32)),
            format!("cap_{}", "0".repeat(31)),
            format!("cap_{}", "0".repeat(33)),
            format!("cap_{}g", "0".repeat(31)),
            format!("xyz_{}", "0".repeat(32)),
            format!("cap_{} ", "0".repeat(31)),
        ] {
            assert!(!is_valid_capture_id(&bad), "{bad:?}");
        }
    }

    #[test]
    fn session_enforces_fixed_capture_order_and_duplicates() {
        let root = TempRoot::new("order");
        let mut session = BarrierSession::begin(issue_capture_id(), ValidationLimits::default());
        let id = session.capture_id().to_string();
        assert!(is_valid_capture_id(&id));
        assert!(matches!(
            session.capture_provider_state(meta(1), b"cp".to_vec()),
            Err(BarrierError::OutOfOrder {
                expected: BarrierCategory::Events,
                actual: BarrierCategory::ProviderState
            })
        ));
        assert!(matches!(
            session.capture_workspace(root.path(), Vec::new()),
            Err(BarrierError::OutOfOrder {
                expected: BarrierCategory::Events,
                actual: BarrierCategory::Workspace
            })
        ));

        session.capture_events(events(0, 1)).unwrap();
        assert!(matches!(
            session.capture_events(events(0, 1)),
            Err(BarrierError::AlreadyCaptured(BarrierCategory::Events))
        ));
        assert!(matches!(
            session.capture_workspace(root.path(), Vec::new()),
            Err(BarrierError::OutOfOrder {
                expected: BarrierCategory::ProviderState,
                actual: BarrierCategory::Workspace
            })
        ));
        session
            .capture_provider_state(meta(1), b"cp".to_vec())
            .unwrap();
        assert!(matches!(
            session.capture_provider_state(meta(1), b"cp".to_vec()),
            Err(BarrierError::AlreadyCaptured(
                BarrierCategory::ProviderState
            ))
        ));
        assert!(matches!(
            session.capture_events(events(0, 1)),
            Err(BarrierError::AlreadyCaptured(BarrierCategory::Events))
        ));
        session.capture_workspace(root.path(), Vec::new()).unwrap();
        assert!(matches!(
            session.capture_workspace(root.path(), Vec::new()),
            Err(BarrierError::AlreadyCaptured(BarrierCategory::Workspace))
        ));
        let sealed = session.seal().unwrap();
        assert_eq!(sealed.capture_id(), id);
        let record = sealed.record();
        assert_eq!(record.capture_id, id);
        assert_eq!(record.events.capture_id, id);
        assert_eq!(record.provider_state.capture_id, id);
        assert_eq!(record.workspace.capture_id, id);
        assert_eq!(record.events.capture_seq, 0);
        assert_eq!(record.provider_state.capture_seq, 1);
        assert_eq!(record.workspace.capture_seq, 2);
        assert_eq!(record.events.coverage, EventCoverage { from: 0, to: 1 });
        assert_eq!(record.provider_state.event_cursor, 1);
        assert_eq!(
            record.events.content_sha256,
            category_digest(PackageCategory::Events, &sealed.events_files, &[])
        );
        assert_eq!(
            record.provider_state.content_sha256,
            category_digest(PackageCategory::ProviderState, &sealed.provider_files, &[])
        );
        assert_eq!(
            record.workspace.content_sha256,
            category_digest(PackageCategory::Workspace, &sealed.workspace_files, &[])
        );

        let early = BarrierSession::begin(issue_capture_id(), ValidationLimits::default());
        assert!(matches!(
            early.seal(),
            Err(BarrierError::MissingCapture(BarrierCategory::Events))
        ));
    }

    #[test]
    fn stale_provider_blocks_capture_and_retries_with_same_capture_id() {
        let root = TempRoot::new("stale");
        std::fs::write(root.path().join("a.txt"), b"a").unwrap();
        let mut session = BarrierSession::begin(issue_capture_id(), ValidationLimits::default());
        let id = session.capture_id().to_string();
        session.capture_events(events(0, 2)).unwrap();
        let stale = session.capture_provider_state(meta(1), b"checkpoint".to_vec());
        assert!(matches!(
            stale,
            Err(BarrierError::ProviderStateStale {
                observed: 1,
                expected: 2
            })
        ));
        assert_eq!(session.capture_id(), id);
        assert!(matches!(
            session.capture_workspace(root.path(), Vec::new()),
            Err(BarrierError::OutOfOrder {
                expected: BarrierCategory::ProviderState,
                actual: BarrierCategory::Workspace
            })
        ));
        session
            .capture_provider_state(meta(2), b"checkpoint".to_vec())
            .unwrap();
        session.capture_workspace(root.path(), Vec::new()).unwrap();
        let sealed = session.seal().unwrap();
        assert_eq!(sealed.capture_id(), id);
        assert_eq!(sealed.record().provider_state.event_cursor, 2);
        assert_eq!(
            sealed.record().events.coverage,
            EventCoverage { from: 0, to: 2 }
        );
        assert_eq!(sealed.workspace_files.len(), 1);

        let mut ahead = BarrierSession::begin(issue_capture_id(), ValidationLimits::default());
        ahead.capture_events(events(0, 1)).unwrap();
        assert!(matches!(
            ahead.capture_provider_state(meta(2), b"cp".to_vec()),
            Err(BarrierError::ProviderStateAhead {
                observed: 2,
                expected: 1
            })
        ));
        let mut bad_schema = meta(1);
        bad_schema.schema_version = 2;
        assert!(matches!(
            ahead.capture_provider_state(bad_schema, b"cp".to_vec()),
            Err(BarrierError::ProviderState(
                PackageValidationError::UnsupportedPayloadSchema { version: 2, .. }
            ))
        ));
        ahead
            .capture_provider_state(meta(1), b"cp".to_vec())
            .unwrap();
    }

    #[test]
    fn explicit_empty_events_are_bound_to_the_same_barrier() {
        let root = TempRoot::new("empty");
        let mut session = BarrierSession::begin(issue_capture_id(), ValidationLimits::default());
        let id = session.capture_id().to_string();
        let empty = EventsSegment {
            schema_version: 1,
            coverage: EventCoverage { from: 7, to: 7 },
            explicit_empty: true,
            events: Vec::new(),
        };
        let undeclared = EventsSegment {
            schema_version: 1,
            coverage: EventCoverage { from: 0, to: 0 },
            explicit_empty: false,
            events: Vec::new(),
        };
        assert!(matches!(
            session.capture_events(undeclared),
            Err(BarrierError::Events(
                PackageValidationError::MissingExplicitEmptyDeclaration
            ))
        ));
        assert_eq!(session.capture_id(), id);
        let mut bad_empty = empty.clone();
        bad_empty.events.push(EventRecord {
            seq: 7,
            kind: "user_message".to_string(),
            tool_call_id: None,
            tool_class: None,
            exit_status: None,
            effect_confirmed: None,
            retry_allowed: None,
        });
        assert!(matches!(
            session.capture_events(bad_empty),
            Err(BarrierError::Events(
                PackageValidationError::UnexpectedExplicitEmpty
            ))
        ));
        session.capture_events(empty).unwrap();
        session
            .capture_provider_state(meta(7), b"cp".to_vec())
            .unwrap();
        session.capture_workspace(root.path(), Vec::new()).unwrap();
        let sealed = session.seal().unwrap();
        assert_eq!(sealed.capture_id(), id);
        let record = sealed.record();
        assert_eq!(record.events.coverage, EventCoverage { from: 7, to: 7 });
        assert_eq!(record.provider_state.event_cursor, 7);
        assert_eq!(record.events.capture_id, id);
        assert_eq!(record.workspace.capture_id, id);
        assert_eq!(sealed.events_files.len(), 1);
        assert_eq!(sealed.events_files[0].path, EVENTS_PATH);
        let segment: EventsSegment = serde_json::from_slice(&sealed.events_bytes).unwrap();
        assert!(segment.explicit_empty);
        assert!(segment.events.is_empty());
        assert_eq!(
            record.events.content_sha256,
            category_digest(PackageCategory::Events, &sealed.events_files, &[])
        );
    }

    #[test]
    fn workspace_capture_validates_deleted_paths_and_symlinks() {
        let root = TempRoot::new("workspace");
        std::fs::create_dir_all(root.path().join("dir")).unwrap();
        std::fs::write(root.path().join("keep.txt"), b"data").unwrap();
        std::fs::write(root.path().join("dir/f.txt"), b"nested").unwrap();
        let mut session = BarrierSession::begin(issue_capture_id(), ValidationLimits::default());
        capture_events_and_provider(&mut session, 1);

        for bad in ["../escape", "/abs", "a\\b", "a//b"] {
            assert!(
                matches!(
                    session.capture_workspace(root.path(), vec![bad.to_string()]),
                    Err(BarrierError::InvalidDeletedPath(_))
                ),
                "{bad}"
            );
        }
        assert!(matches!(
            session.capture_workspace(root.path(), vec!["keep.txt".to_string()],),
            Err(BarrierError::WorkspaceInvalid(
                ValidationError::DuplicatePath(_)
            ))
        ));
        assert!(matches!(
            session.capture_workspace(root.path(), vec!["keep.txt/sub".to_string()],),
            Err(BarrierError::WorkspaceInvalid(
                ValidationError::ConflictingDeletedPath { .. }
            ))
        ));
        assert!(matches!(
            session.capture_workspace(
                root.path(),
                vec!["gone.txt".to_string(), "gone.txt".to_string()],
            ),
            Err(BarrierError::WorkspaceInvalid(
                ValidationError::DuplicatePath(_)
            ))
        ));

        #[cfg(unix)]
        {
            let link = root.path().join("link");
            std::os::unix::fs::symlink(root.path().join("keep.txt"), &link).unwrap();
            assert!(matches!(
                session.capture_workspace(root.path(), Vec::new()),
                Err(BarrierError::WorkspaceCollection(
                    CollectionError::UnsupportedEntry(_)
                ))
            ));
            std::fs::remove_file(link).unwrap();
        }

        session
            .capture_workspace(root.path(), vec!["gone.txt".to_string()])
            .unwrap();
        let sealed = session.seal().unwrap();
        let paths: Vec<&str> = sealed
            .workspace_files
            .iter()
            .map(|entry| entry.path.as_str())
            .collect();
        assert_eq!(paths, vec!["dir/f.txt", "keep.txt"]);
        assert_eq!(sealed.workspace_deleted_paths, vec!["gone.txt"]);
        assert!(sealed.workspace_identities.contains_key("keep.txt"));
        assert!(sealed.workspace_identities.contains_key("dir/f.txt"));
        assert_eq!(
            sealed.record().workspace.content_sha256,
            category_digest(
                PackageCategory::Workspace,
                &sealed.workspace_files,
                &sealed.workspace_deleted_paths
            )
        );
        assert_eq!(sealed.provider_files.len(), 2);
        assert!(sealed
            .provider_files
            .iter()
            .any(|entry| entry.path == PROVIDER_CHECKPOINT_PATH));
    }

    #[test]
    fn workspace_capture_rejects_invalid_root_limits_and_metadata_caps() {
        let root = TempRoot::new("rooterrors");
        let missing = root.path().join("missing");
        let mut session = BarrierSession::begin(issue_capture_id(), ValidationLimits::default());
        capture_events_and_provider(&mut session, 1);
        assert!(matches!(
            session.capture_workspace(&missing, Vec::new()),
            Err(BarrierError::WorkspaceCollection(_))
        ));
        let file_root = root.path().join("notadir");
        std::fs::write(&file_root, b"x").unwrap();
        assert!(matches!(
            session.capture_workspace(&file_root, Vec::new()),
            Err(BarrierError::WorkspaceCollection(
                CollectionError::InvalidRoot(_)
            ))
        ));

        let tiny_limits = ValidationLimits {
            max_file_size: 16,
            ..ValidationLimits::default()
        };
        let mut tiny = BarrierSession::begin(issue_capture_id(), tiny_limits);
        assert!(matches!(
            tiny.capture_events(events(0, 1)),
            Err(BarrierError::Events(PackageValidationError::Manifest(
                ValidationError::FileTooLarge { .. }
            )))
        ));

        std::fs::write(root.path().join("big"), vec![b'x'; 400]).unwrap();
        let limits = ValidationLimits {
            max_file_size: 300,
            ..ValidationLimits::default()
        };
        let mut small = BarrierSession::begin(issue_capture_id(), limits);
        small.capture_events(events(0, 1)).unwrap();
        assert!(matches!(
            small.capture_provider_state(meta(1), vec![b'c'; 301]),
            Err(BarrierError::ProviderState(
                PackageValidationError::Manifest(ValidationError::FileTooLarge { .. })
            ))
        ));
        small
            .capture_provider_state(meta(1), b"checkpoint".to_vec())
            .unwrap();
        assert!(matches!(
            small.capture_workspace(root.path(), Vec::new()),
            Err(BarrierError::WorkspaceCollection(
                CollectionError::Validation(ValidationError::FileTooLarge { .. })
            ))
        ));
    }

    #[test]
    fn orchestrator_supplied_capture_id_is_used_verbatim() {
        let root = TempRoot::new("supplied");
        let supplied = "cap_0123456789abcdef0123456789abcdef";
        let id = CaptureId::parse(supplied).unwrap();
        assert_eq!(id.as_str(), supplied);
        assert_eq!(id.to_string(), supplied);
        let mut session = BarrierSession::begin(id.clone(), ValidationLimits::default());
        assert_eq!(session.capture_id(), supplied);
        capture_events_and_provider(&mut session, 1);
        session.capture_workspace(root.path(), Vec::new()).unwrap();
        let sealed = session.seal().unwrap();
        assert_eq!(sealed.capture_id(), supplied);
        let record = sealed.record();
        assert_eq!(record.capture_id, supplied);
        assert_eq!(record.events.capture_id, supplied);
        assert_eq!(record.provider_state.capture_id, supplied);
        assert_eq!(record.workspace.capture_id, supplied);
    }

    #[test]
    fn workspace_capture_preflight_rejects_unsupported_forms() {
        let reject = |root: &Path, expected: &str| {
            let mut session =
                BarrierSession::begin(issue_capture_id(), ValidationLimits::default());
            capture_events_and_provider(&mut session, 1);
            match session.capture_workspace(root, Vec::new()) {
                Err(BarrierError::UnsupportedWorkspaceForm { form, .. }) => {
                    assert!(form.contains(expected), "form {form:?} lacks {expected:?}");
                }
                other => panic!("expected UnsupportedWorkspaceForm, got {other:?}"),
            }
        };

        let git_dir = TempRoot::new("gitdir");
        std::fs::create_dir_all(git_dir.path().join(".git")).unwrap();
        std::fs::write(git_dir.path().join(".git/HEAD"), b"ref: refs/heads/main\n").unwrap();
        reject(git_dir.path(), "git metadata");

        let nested_git = TempRoot::new("nestedgit");
        std::fs::create_dir_all(nested_git.path().join("sub")).unwrap();
        std::fs::write(
            nested_git.path().join("sub/.git"),
            b"gitdir: ../.git/modules/sub\n",
        )
        .unwrap();
        reject(nested_git.path(), "git metadata");

        let gitmodules = TempRoot::new("gitmodules");
        std::fs::write(
            gitmodules.path().join(".gitmodules"),
            b"[submodule \"sub\"]\n\tpath = sub\n",
        )
        .unwrap();
        reject(gitmodules.path(), "submodule");

        let lfs = TempRoot::new("lfs");
        std::fs::write(
            lfs.path().join("model.bin"),
            b"version https://git-lfs.github.com/spec/v1\noid sha256:abc\nsize 3\n",
        )
        .unwrap();
        reject(lfs.path(), "git-lfs");

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            let special = TempRoot::new("specialmode");
            let path = special.path().join("setuid");
            std::fs::write(&path, b"x").unwrap();
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o4755)).unwrap();
            reject(special.path(), "permission bits");
        }
    }
}
