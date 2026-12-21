use crate::barrier::{is_valid_capture_id, BarrierRecord};
use crate::{
    ancestor_keys, nfc_normalized, portable_path_key, sha256_hex, validate_logical_path,
    validate_sha256, FileEntry, HandoffManifest, ValidationError, ValidationLimits,
    MAX_MANIFEST_BYTES,
};
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::fmt;
use std::path::PathBuf;

pub const PACKAGE_SCHEMA_VERSION: u32 = 1;

/// Ceiling on any single metadata payload file that is parsed into memory.
pub const MAX_CATEGORY_METADATA_BYTES: u64 = 16 * 1024 * 1024;

pub const TASK_STATE_PATH: &str = "task_state/task.json";
pub const PROVIDER_META_PATH: &str = "provider_state/meta.json";
pub const PROVIDER_CHECKPOINT_PATH: &str = "provider_state/checkpoint.bin";
pub const POLICY_PATH: &str = "policy/policy.json";
pub const EVENTS_PATH: &str = "events/segment.json";
pub const SECRET_REFS_PATH: &str = "secret_refs/secret_refs.json";
pub const ARTIFACTS_PATH: &str = "artifacts/artifacts.json";

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PackageCategory {
    TaskState,
    ProviderState,
    Workspace,
    Policy,
    SecretRefs,
    Artifacts,
    Events,
    // v1 rejected categories (docs/01 §5.2 exclusion list).
    ProcessHandles,
    ApprovalResponder,
    OpenSocket,
    Home,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CategoryDisposition {
    Required,
    Optional,
    Rejected,
}

impl CategoryDisposition {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Required => "required",
            Self::Optional => "optional",
            Self::Rejected => "rejected",
        }
    }
}

impl PackageCategory {
    pub fn all() -> &'static [PackageCategory] {
        &[
            Self::TaskState,
            Self::ProviderState,
            Self::Workspace,
            Self::Policy,
            Self::SecretRefs,
            Self::Artifacts,
            Self::Events,
            Self::ProcessHandles,
            Self::ApprovalResponder,
            Self::OpenSocket,
            Self::Home,
        ]
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::TaskState => "task_state",
            Self::ProviderState => "provider_state",
            Self::Workspace => "workspace",
            Self::Policy => "policy",
            Self::SecretRefs => "secret_refs",
            Self::Artifacts => "artifacts",
            Self::Events => "events",
            Self::ProcessHandles => "process_handles",
            Self::ApprovalResponder => "approval_responder",
            Self::OpenSocket => "open_socket",
            Self::Home => "home",
        }
    }

    /// v1 category table (EvoRemote docs/14 §2 gap 4).
    pub fn disposition(self) -> CategoryDisposition {
        match self {
            Self::TaskState
            | Self::ProviderState
            | Self::Workspace
            | Self::Policy
            | Self::Events => CategoryDisposition::Required,
            Self::SecretRefs | Self::Artifacts => CategoryDisposition::Optional,
            Self::ProcessHandles | Self::ApprovalResponder | Self::OpenSocket | Self::Home => {
                CategoryDisposition::Rejected
            }
        }
    }

    pub fn is_rejected(self) -> bool {
        self.disposition() == CategoryDisposition::Rejected
    }

    pub(crate) fn canonical_order(self) -> u8 {
        match self {
            Self::TaskState => 0,
            Self::ProviderState => 1,
            Self::Workspace => 2,
            Self::Policy => 3,
            Self::SecretRefs => 4,
            Self::Artifacts => 5,
            Self::Events => 6,
            Self::ProcessHandles => 7,
            Self::ApprovalResponder => 8,
            Self::OpenSocket => 9,
            Self::Home => 10,
        }
    }
}

impl fmt::Display for PackageCategory {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

fn required_paths(category: PackageCategory) -> &'static [&'static str] {
    match category {
        PackageCategory::TaskState => &[TASK_STATE_PATH],
        PackageCategory::ProviderState => &[PROVIDER_META_PATH, PROVIDER_CHECKPOINT_PATH],
        PackageCategory::Policy => &[POLICY_PATH],
        PackageCategory::Events => &[EVENTS_PATH],
        PackageCategory::SecretRefs => &[SECRET_REFS_PATH],
        PackageCategory::Artifacts => &[ARTIFACTS_PATH],
        PackageCategory::Workspace => &[],
        _ => &[],
    }
}

pub fn metadata_paths() -> &'static [&'static str] {
    &[
        TASK_STATE_PATH,
        PROVIDER_META_PATH,
        POLICY_PATH,
        EVENTS_PATH,
        SECRET_REFS_PATH,
        ARTIFACTS_PATH,
    ]
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CategoryRecord {
    pub category: PackageCategory,
    pub digest: String,
    pub files: Vec<FileEntry>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TaskState {
    pub goal: String,
    pub constraints: Vec<String>,
    pub plan: Vec<String>,
    pub current_stage: String,
    pub completed_work: Vec<String>,
    pub remaining_work: Vec<String>,
    pub recent_user_instruction: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ResourceLimits {
    pub max_file_bytes: u64,
    pub max_total_bytes: u64,
    pub max_duration_secs: u64,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TaskPolicy {
    pub tool_class_allowlist: Vec<String>,
    pub path_prefixes: Vec<String>,
    pub resource_limits: ResourceLimits,
    pub network_egress_allowlist: Vec<String>,
    pub reapproval_scopes: Vec<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SecretRef {
    pub name: String,
    pub provider: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ArtifactEntry {
    pub logical_path: String,
    pub size: u64,
    pub sha256: String,
    pub source: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct EventCoverage {
    pub from: u64,
    pub to: u64,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct EventsSegment {
    pub schema_version: u32,
    pub coverage: EventCoverage,
    pub explicit_empty: bool,
    pub events: Vec<EventRecord>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct EventRecord {
    pub seq: u64,
    pub kind: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool_call_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool_class: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub exit_status: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub effect_confirmed: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub retry_allowed: Option<bool>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProviderStateMeta {
    pub schema_version: u32,
    pub provider_event_cursor: u64,
    pub provider_revision: u64,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ReviewNotice {
    EffectUnconfirmed { tool_call_id: String },
    RetryDisallowed { tool_call_id: String },
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct PackageReview {
    pub notices: Vec<ReviewNotice>,
}

impl PackageReview {
    pub fn requires_review(&self) -> bool {
        !self.notices.is_empty()
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PackageManifest {
    pub schema_version: u32,
    pub handoff: HandoffManifest,
    pub categories: Vec<CategoryRecord>,
    pub barrier: BarrierRecord,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PackageValidationError {
    UnsupportedSchema(u32),
    Manifest(ValidationError),
    InvalidCaptureId(String),
    BarrierCaptureIdMismatch {
        category: &'static str,
        expected: String,
        actual: String,
    },
    BarrierCaptureOrder {
        category: &'static str,
        expected: u32,
        actual: u32,
    },
    BarrierCoverageInvalid {
        from: u64,
        to: u64,
        reason: &'static str,
    },
    BarrierCoverageMismatch {
        expected_from: u64,
        expected_to: u64,
        actual_from: u64,
        actual_to: u64,
    },
    BarrierHashMismatch {
        category: &'static str,
        expected: String,
        actual: String,
    },
    ProviderStateStale {
        observed: u64,
        expected: u64,
    },
    ProviderStateAhead {
        observed: u64,
        expected: u64,
    },
    EventSequenceMismatch {
        expected: u64,
        actual: u64,
    },
    MissingExplicitEmptyDeclaration,
    UnexpectedExplicitEmpty,
    MissingRequiredCategory(PackageCategory),
    RejectedCategory(PackageCategory),
    DuplicateCategory(PackageCategory),
    CategoryDigestMismatch {
        category: PackageCategory,
        expected: String,
        actual: String,
    },
    InvalidCategoryFile {
        path: String,
        reason: String,
    },
    MissingCategoryFile {
        category: PackageCategory,
        path: &'static str,
    },
    InvalidCategoryPayload {
        category: PackageCategory,
        path: String,
        detail: String,
    },
    UnsupportedPayloadSchema {
        category: PackageCategory,
        version: u32,
    },
    InvalidEvent {
        index: usize,
        detail: String,
    },
    InvalidPolicy {
        detail: String,
    },
    InvalidSecretRef {
        index: usize,
        detail: String,
    },
    InvalidArtifact {
        index: usize,
        detail: String,
    },
}

impl fmt::Display for PackageValidationError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::UnsupportedSchema(version) => {
                write!(f, "unsupported package schema version {version}")
            }
            Self::Manifest(error) => error.fmt(f),
            Self::InvalidCaptureId(id) => write!(f, "invalid capture_id {id:?}"),
            Self::BarrierCaptureIdMismatch {
                category,
                expected,
                actual,
            } => write!(
                f,
                "barrier binding {category} capture_id {actual:?} does not match {expected:?}"
            ),
            Self::BarrierCaptureOrder {
                category,
                expected,
                actual,
            } => write!(
                f,
                "barrier binding {category} capture_seq {actual} violates fixed order (expected {expected})"
            ),
            Self::BarrierCoverageInvalid { from, to, reason } => {
                write!(f, "invalid event coverage [{from},{to}): {reason}")
            }
            Self::BarrierCoverageMismatch {
                expected_from,
                expected_to,
                actual_from,
                actual_to,
            } => write!(
                f,
                "event coverage [{actual_from},{actual_to}) does not match barrier [{expected_from},{expected_to})"
            ),
            Self::BarrierHashMismatch {
                category,
                expected,
                actual,
            } => write!(
                f,
                "barrier hash for {category} {actual:?} does not match category digest {expected:?}"
            ),
            Self::ProviderStateStale { observed, expected } => write!(
                f,
                "provider state is stale/misaligned: provider_event_cursor {observed} does not cover barrier event cursor {expected}"
            ),
            Self::ProviderStateAhead { observed, expected } => write!(
                f,
                "provider state is ahead of event coverage: provider_event_cursor {observed} exceeds {expected}"
            ),
            Self::EventSequenceMismatch { expected, actual } => write!(
                f,
                "event sequence/coverage mismatch: expected {expected}, got {actual}"
            ),
            Self::MissingExplicitEmptyDeclaration => f.write_str(
                "empty event segment requires an explicit_empty declaration",
            ),
            Self::UnexpectedExplicitEmpty => {
                f.write_str("explicit_empty event segment must not carry events")
            }
            Self::MissingRequiredCategory(category) => {
                write!(f, "missing required package category {category}")
            }
            Self::RejectedCategory(category) => {
                write!(f, "rejected package category {category} is present")
            }
            Self::DuplicateCategory(category) => {
                write!(f, "duplicate package category {category}")
            }
            Self::CategoryDigestMismatch {
                category,
                expected,
                actual,
            } => write!(
                f,
                "category {category} digest {actual:?} does not match content digest {expected:?}"
            ),
            Self::InvalidCategoryFile { path, reason } => {
                write!(f, "invalid category file {path:?}: {reason}")
            }
            Self::MissingCategoryFile { category, path } => {
                write!(f, "category {category} is missing required file {path:?}")
            }
            Self::InvalidCategoryPayload {
                category,
                path,
                detail,
            } => write!(f, "invalid {category} payload {path:?}: {detail}"),
            Self::UnsupportedPayloadSchema { category, version } => {
                write!(f, "unsupported {category} payload schema version {version}")
            }
            Self::InvalidEvent { index, detail } => {
                write!(f, "invalid event at index {index}: {detail}")
            }
            Self::InvalidPolicy { detail } => write!(f, "invalid policy: {detail}"),
            Self::InvalidSecretRef { index, detail } => {
                write!(f, "invalid secret ref at index {index}: {detail}")
            }
            Self::InvalidArtifact { index, detail } => {
                write!(f, "invalid artifact at index {index}: {detail}")
            }
        }
    }
}

impl std::error::Error for PackageValidationError {}

#[derive(Debug)]
pub enum PackageError {
    Io {
        path: PathBuf,
        source: std::io::Error,
    },
    DestinationExists(PathBuf),
    InvalidDestination(PathBuf),
    StagingNotEmpty(PathBuf),
    StagingSymlink(PathBuf),
    SymlinkDestination(PathBuf),
    UnsafeExtractionPath(String),
    ArchiveCorrupt(&'static str),
    UnsupportedArchiveFormat(u32),
    ManifestTooLarge {
        actual: usize,
        limit: usize,
    },
    ManifestParse(serde_json::Error),
    Validation(PackageValidationError),
    Truncated {
        path: String,
    },
    TrailingData,
    ContentSizeMismatch {
        path: String,
        expected: u64,
        actual: u64,
    },
    ContentHashMismatch {
        path: String,
    },
    SourceChanged(PathBuf),
    WorkspaceChanged {
        detail: String,
    },
    RandomSource(String),
    WorkspaceCollection(crate::CollectionError),
}

impl fmt::Display for PackageError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io { path, source } => write!(f, "io error at {}: {source}", path.display()),
            Self::DestinationExists(path) => {
                write!(f, "destination {} already exists", path.display())
            }
            Self::InvalidDestination(path) => {
                write!(f, "invalid destination {}", path.display())
            }
            Self::StagingNotEmpty(path) => {
                write!(f, "staging directory {} is not empty", path.display())
            }
            Self::StagingSymlink(path) => {
                write!(f, "staging path {} is a symlink", path.display())
            }
            Self::SymlinkDestination(path) => write!(
                f,
                "extraction destination component {} is a symlink or non-directory",
                path.display()
            ),
            Self::UnsafeExtractionPath(path) => {
                write!(f, "unsafe extraction path {path:?}")
            }
            Self::ArchiveCorrupt(detail) => write!(f, "corrupt handoff archive: {detail}"),
            Self::UnsupportedArchiveFormat(version) => {
                write!(f, "unsupported archive format version {version}")
            }
            Self::ManifestTooLarge { actual, limit } => {
                write!(f, "manifest input of {actual} bytes exceeds limit {limit}")
            }
            Self::ManifestParse(error) => write!(f, "parsing package manifest: {error}"),
            Self::Validation(error) => error.fmt(f),
            Self::Truncated { path } => write!(f, "archive truncated while reading {path:?}"),
            Self::TrailingData => f.write_str("archive has trailing bytes after the last entry"),
            Self::ContentSizeMismatch {
                path,
                expected,
                actual,
            } => write!(
                f,
                "archive entry {path:?} size mismatch: expected {expected}, got {actual}"
            ),
            Self::ContentHashMismatch { path } => {
                write!(f, "archive entry {path:?} sha256 mismatch")
            }
            Self::SourceChanged(path) => {
                write!(
                    f,
                    "workspace source changed after barrier capture: {}",
                    path.display()
                )
            }
            Self::WorkspaceChanged { detail } => {
                write!(f, "workspace changed after barrier capture: {detail}")
            }
            Self::RandomSource(error) => write!(f, "capture id random source failed: {error}"),
            Self::WorkspaceCollection(error) => error.fmt(f),
        }
    }
}

impl std::error::Error for PackageError {}

/// Canonical content digest for one category: NFC-normalized, sorted entries
/// plus (for workspace) sorted deleted paths, prefixed with the category name.
pub fn category_digest(
    category: PackageCategory,
    files: &[FileEntry],
    deleted_paths: &[String],
) -> String {
    #[derive(Serialize)]
    struct CategoryDigestInput<'a> {
        category: &'a str,
        files: &'a [FileEntry],
        deleted_paths: &'a [String],
    }
    let mut entries: Vec<FileEntry> = files
        .iter()
        .map(|file| FileEntry {
            path: nfc_normalized(&file.path),
            size: file.size,
            sha256: file.sha256.clone(),
            executable: file.executable,
        })
        .collect();
    entries.sort_by(|a, b| {
        (&a.path, &a.sha256, a.size, a.executable).cmp(&(&b.path, &b.sha256, b.size, b.executable))
    });
    let mut deleted: Vec<String> = deleted_paths
        .iter()
        .map(|path| nfc_normalized(path))
        .collect();
    deleted.sort();
    let input = CategoryDigestInput {
        category: category.as_str(),
        files: &entries,
        deleted_paths: &deleted,
    };
    let bytes =
        serde_json::to_vec(&input).expect("category digest input serialization cannot fail");
    format!("sha256:{}", sha256_hex(&bytes))
}

fn parse_metadata<T: serde::de::DeserializeOwned>(
    category: PackageCategory,
    path: &str,
    bytes: &[u8],
) -> Result<T, PackageValidationError> {
    serde_json::from_slice(bytes).map_err(|error| PackageValidationError::InvalidCategoryPayload {
        category,
        path: path.to_string(),
        detail: error.to_string(),
    })
}

fn reject_empty_items(
    category: PackageCategory,
    path: &str,
    field: &str,
    items: &[String],
) -> Result<(), PackageValidationError> {
    for (index, item) in items.iter().enumerate() {
        if item.trim().is_empty() || item.chars().any(char::is_control) {
            return Err(PackageValidationError::InvalidCategoryPayload {
                category,
                path: path.to_string(),
                detail: format!("{field}[{index}] must be non-empty without control characters"),
            });
        }
    }
    Ok(())
}

fn validate_task_state(task: &TaskState) -> Result<(), PackageValidationError> {
    for (field, value) in [
        ("goal", task.goal.as_str()),
        ("current_stage", task.current_stage.as_str()),
        (
            "recent_user_instruction",
            task.recent_user_instruction.as_str(),
        ),
    ] {
        if value.trim().is_empty() {
            return Err(PackageValidationError::InvalidCategoryPayload {
                category: PackageCategory::TaskState,
                path: TASK_STATE_PATH.to_string(),
                detail: format!("{field} must not be empty"),
            });
        }
    }
    for (field, items) in [
        ("constraints", &task.constraints),
        ("plan", &task.plan),
        ("completed_work", &task.completed_work),
        ("remaining_work", &task.remaining_work),
    ] {
        reject_empty_items(PackageCategory::TaskState, TASK_STATE_PATH, field, items)?;
    }
    Ok(())
}

fn validate_policy(policy: &TaskPolicy) -> Result<(), PackageValidationError> {
    for (field, items) in [
        ("tool_class_allowlist", &policy.tool_class_allowlist),
        ("network_egress_allowlist", &policy.network_egress_allowlist),
        ("reapproval_scopes", &policy.reapproval_scopes),
    ] {
        reject_empty_items(PackageCategory::Policy, POLICY_PATH, field, items)?;
    }
    for (index, prefix) in policy.path_prefixes.iter().enumerate() {
        let valid = prefix == "." || validate_logical_path(prefix).is_ok();
        if !valid {
            return Err(PackageValidationError::InvalidCategoryPayload {
                category: PackageCategory::Policy,
                path: POLICY_PATH.to_string(),
                detail: format!("path_prefixes[{index}] is not a valid logical prefix"),
            });
        }
    }
    let limits = &policy.resource_limits;
    if limits.max_file_bytes == 0
        || limits.max_total_bytes < limits.max_file_bytes
        || limits.max_duration_secs == 0
    {
        return Err(PackageValidationError::InvalidPolicy {
            detail:
                "resource_limits require max_file_bytes > 0, max_total_bytes >= max_file_bytes and max_duration_secs > 0"
                    .to_string(),
        });
    }
    Ok(())
}

fn validate_secret_refs(refs: &[SecretRef]) -> Result<(), PackageValidationError> {
    for (index, reference) in refs.iter().enumerate() {
        let clean = |value: &str| !value.trim().is_empty() && !value.chars().any(char::is_control);
        if !clean(&reference.name) || !clean(&reference.provider) {
            return Err(PackageValidationError::InvalidSecretRef {
                index,
                detail: "name/provider must be non-empty without control characters".to_string(),
            });
        }
    }
    Ok(())
}

fn validate_artifacts(artifacts: &[ArtifactEntry]) -> Result<(), PackageValidationError> {
    let mut seen = HashSet::new();
    for (index, artifact) in artifacts.iter().enumerate() {
        if validate_logical_path(&artifact.logical_path).is_err() {
            return Err(PackageValidationError::InvalidArtifact {
                index,
                detail: "logical_path is not a valid logical path".to_string(),
            });
        }
        if validate_sha256(&artifact.sha256).is_err() {
            return Err(PackageValidationError::InvalidArtifact {
                index,
                detail: "invalid sha256 digest".to_string(),
            });
        }
        if artifact.source.trim().is_empty() || artifact.source.chars().any(char::is_control) {
            return Err(PackageValidationError::InvalidArtifact {
                index,
                detail: "source must be non-empty without control characters".to_string(),
            });
        }
        if !seen.insert(portable_path_key(&artifact.logical_path)) {
            return Err(PackageValidationError::InvalidArtifact {
                index,
                detail: "duplicate or portable-case-colliding logical_path".to_string(),
            });
        }
    }
    Ok(())
}

pub fn validate_events_segment(
    segment: &EventsSegment,
    expected_coverage: Option<EventCoverage>,
) -> Result<PackageReview, PackageValidationError> {
    if segment.schema_version != 1 {
        return Err(PackageValidationError::UnsupportedPayloadSchema {
            category: PackageCategory::Events,
            version: segment.schema_version,
        });
    }
    let coverage = segment.coverage;
    if coverage.from > coverage.to {
        return Err(PackageValidationError::BarrierCoverageInvalid {
            from: coverage.from,
            to: coverage.to,
            reason: "from exceeds to",
        });
    }
    if let Some(expected) = expected_coverage {
        if expected != coverage {
            return Err(PackageValidationError::BarrierCoverageMismatch {
                expected_from: expected.from,
                expected_to: expected.to,
                actual_from: coverage.from,
                actual_to: coverage.to,
            });
        }
    }
    let mut review = PackageReview::default();
    if segment.explicit_empty {
        if coverage.from != coverage.to {
            return Err(PackageValidationError::BarrierCoverageInvalid {
                from: coverage.from,
                to: coverage.to,
                reason: "explicit empty segment requires from == to",
            });
        }
        if !segment.events.is_empty() {
            return Err(PackageValidationError::UnexpectedExplicitEmpty);
        }
        return Ok(review);
    }
    if segment.events.is_empty() {
        return Err(PackageValidationError::MissingExplicitEmptyDeclaration);
    }
    let mut next_expected = coverage.from;
    for (index, event) in segment.events.iter().enumerate() {
        if event.seq != next_expected {
            return Err(PackageValidationError::EventSequenceMismatch {
                expected: next_expected,
                actual: event.seq,
            });
        }
        if event.kind.trim().is_empty() || event.kind.chars().any(char::is_control) {
            return Err(PackageValidationError::InvalidEvent {
                index,
                detail: "kind must be non-empty without control characters".to_string(),
            });
        }
        if event.kind == "tool_call" {
            let id = event.tool_call_id.as_deref().unwrap_or("");
            let class = event.tool_class.as_deref().unwrap_or("");
            let exit = event.exit_status.as_deref().unwrap_or("");
            let clean =
                |value: &str| !value.trim().is_empty() && !value.chars().any(char::is_control);
            if !clean(id) || !clean(class) || !clean(exit) {
                return Err(PackageValidationError::InvalidEvent {
                    index,
                    detail:
                        "tool_call events require non-empty tool_call_id, tool_class and exit_status"
                            .to_string(),
                });
            }
            let Some(effect_confirmed) = event.effect_confirmed else {
                return Err(PackageValidationError::InvalidEvent {
                    index,
                    detail: "tool_call events require effect_confirmed".to_string(),
                });
            };
            let Some(retry_allowed) = event.retry_allowed else {
                return Err(PackageValidationError::InvalidEvent {
                    index,
                    detail: "tool_call events require retry_allowed".to_string(),
                });
            };
            if !effect_confirmed {
                review.notices.push(ReviewNotice::EffectUnconfirmed {
                    tool_call_id: id.to_string(),
                });
            }
            if !retry_allowed {
                review.notices.push(ReviewNotice::RetryDisallowed {
                    tool_call_id: id.to_string(),
                });
            }
        } else if event.tool_call_id.is_some()
            || event.tool_class.is_some()
            || event.exit_status.is_some()
            || event.effect_confirmed.is_some()
            || event.retry_allowed.is_some()
        {
            return Err(PackageValidationError::InvalidEvent {
                index,
                detail: "tool_call fields are only valid on kind=tool_call events".to_string(),
            });
        }
        next_expected =
            next_expected
                .checked_add(1)
                .ok_or(PackageValidationError::BarrierCoverageInvalid {
                    from: coverage.from,
                    to: coverage.to,
                    reason: "event sequence overflow",
                })?;
    }
    if next_expected != coverage.to {
        return Err(PackageValidationError::EventSequenceMismatch {
            expected: coverage.to,
            actual: next_expected,
        });
    }
    Ok(review)
}

pub fn validate_provider_state_meta(
    meta: &ProviderStateMeta,
    expected_cursor: u64,
) -> Result<(), PackageValidationError> {
    if meta.schema_version != 1 {
        return Err(PackageValidationError::UnsupportedPayloadSchema {
            category: PackageCategory::ProviderState,
            version: meta.schema_version,
        });
    }
    if meta.provider_event_cursor < expected_cursor {
        return Err(PackageValidationError::ProviderStateStale {
            observed: meta.provider_event_cursor,
            expected: expected_cursor,
        });
    }
    if meta.provider_event_cursor > expected_cursor {
        return Err(PackageValidationError::ProviderStateAhead {
            observed: meta.provider_event_cursor,
            expected: expected_cursor,
        });
    }
    Ok(())
}

fn validate_barrier_shape(barrier: &BarrierRecord) -> Result<(), PackageValidationError> {
    if !is_valid_capture_id(&barrier.capture_id) {
        return Err(PackageValidationError::InvalidCaptureId(
            barrier.capture_id.clone(),
        ));
    }
    for (name, binding_id) in [
        ("events", barrier.events.capture_id.as_str()),
        ("provider_state", barrier.provider_state.capture_id.as_str()),
        ("workspace", barrier.workspace.capture_id.as_str()),
    ] {
        if !is_valid_capture_id(binding_id) {
            return Err(PackageValidationError::InvalidCaptureId(
                binding_id.to_string(),
            ));
        }
        if binding_id != barrier.capture_id {
            return Err(PackageValidationError::BarrierCaptureIdMismatch {
                category: name,
                expected: barrier.capture_id.clone(),
                actual: binding_id.to_string(),
            });
        }
    }
    for (name, expected, actual) in [
        ("events", 0u32, barrier.events.capture_seq),
        ("provider_state", 1u32, barrier.provider_state.capture_seq),
        ("workspace", 2u32, barrier.workspace.capture_seq),
    ] {
        if expected != actual {
            return Err(PackageValidationError::BarrierCaptureOrder {
                category: name,
                expected,
                actual,
            });
        }
    }
    let coverage = barrier.events.coverage;
    if coverage.from > coverage.to {
        return Err(PackageValidationError::BarrierCoverageInvalid {
            from: coverage.from,
            to: coverage.to,
            reason: "from exceeds to",
        });
    }
    let expected_cursor = coverage.to;
    match barrier.provider_state.event_cursor.cmp(&expected_cursor) {
        std::cmp::Ordering::Less => {
            return Err(PackageValidationError::ProviderStateStale {
                observed: barrier.provider_state.event_cursor,
                expected: expected_cursor,
            });
        }
        std::cmp::Ordering::Greater => {
            return Err(PackageValidationError::ProviderStateAhead {
                observed: barrier.provider_state.event_cursor,
                expected: expected_cursor,
            });
        }
        std::cmp::Ordering::Equal => {}
    }
    Ok(())
}

impl PackageManifest {
    pub fn canonicalized(&self) -> Self {
        let mut canonical = self.clone();
        canonical.handoff.canonicalize();
        canonical
            .categories
            .sort_by_key(|record| record.category.canonical_order());
        for record in &mut canonical.categories {
            record.files.sort_by(|a, b| {
                (&a.path, &a.sha256, a.size, a.executable).cmp(&(
                    &b.path,
                    &b.sha256,
                    b.size,
                    b.executable,
                ))
            });
        }
        canonical
    }

    pub fn digest(&self) -> String {
        let canonical = self.canonicalized();
        let bytes =
            serde_json::to_vec(&canonical).expect("package manifest serialization cannot fail");
        format!("sha256:{}", sha256_hex(&bytes))
    }

    pub fn from_json_bytes(bytes: &[u8], limits: ValidationLimits) -> Result<Self, PackageError> {
        if bytes.len() > MAX_MANIFEST_BYTES {
            return Err(PackageError::ManifestTooLarge {
                actual: bytes.len(),
                limit: MAX_MANIFEST_BYTES,
            });
        }
        let manifest: PackageManifest =
            serde_json::from_slice(bytes).map_err(PackageError::ManifestParse)?;
        manifest
            .validate(limits)
            .map_err(PackageError::Validation)?;
        Ok(manifest)
    }

    /// Archive-relative payload paths paired with their manifest entry, sorted
    /// by path. Workspace files live under `workspace/`; category files keep
    /// their category-prefixed logical path.
    pub(crate) fn archive_files(&self) -> Vec<(String, FileEntry)> {
        let mut entries = Vec::new();
        for file in &self.handoff.files {
            entries.push((format!("workspace/{}", file.path), file.clone()));
        }
        for record in &self.categories {
            if record.category == PackageCategory::Workspace {
                continue;
            }
            for file in &record.files {
                entries.push((file.path.clone(), file.clone()));
            }
        }
        entries.sort_by(|a, b| a.0.cmp(&b.0));
        entries
    }

    fn record<'a>(
        records: &'a HashMap<PackageCategory, &'a CategoryRecord>,
        category: PackageCategory,
    ) -> Result<&'a CategoryRecord, PackageValidationError> {
        records
            .get(&category)
            .copied()
            .ok_or(PackageValidationError::MissingRequiredCategory(category))
    }

    pub fn validate(&self, limits: ValidationLimits) -> Result<(), PackageValidationError> {
        if self.schema_version != PACKAGE_SCHEMA_VERSION {
            return Err(PackageValidationError::UnsupportedSchema(
                self.schema_version,
            ));
        }
        self.handoff
            .validate(limits)
            .map_err(PackageValidationError::Manifest)?;
        validate_barrier_shape(&self.barrier)?;

        let mut seen = HashSet::new();
        let mut records: HashMap<PackageCategory, &CategoryRecord> = HashMap::new();
        for record in &self.categories {
            if record.category.is_rejected() {
                return Err(PackageValidationError::RejectedCategory(record.category));
            }
            if !seen.insert(record.category) {
                return Err(PackageValidationError::DuplicateCategory(record.category));
            }
            records.insert(record.category, record);
        }
        for required in [
            PackageCategory::TaskState,
            PackageCategory::ProviderState,
            PackageCategory::Workspace,
            PackageCategory::Policy,
            PackageCategory::Events,
        ] {
            if !records.contains_key(&required) {
                return Err(PackageValidationError::MissingRequiredCategory(required));
            }
        }

        let mut archive_keys = HashSet::new();
        let mut entry_count = self
            .handoff
            .files
            .len()
            .saturating_add(self.handoff.deleted_paths.len());
        let mut total_size = 0u64;
        for file in &self.handoff.files {
            let archive_path = format!("workspace/{}", file.path);
            if !archive_keys.insert(portable_path_key(&archive_path)) {
                return Err(PackageValidationError::Manifest(
                    ValidationError::DuplicatePath(archive_path),
                ));
            }
            total_size =
                total_size
                    .checked_add(file.size)
                    .ok_or(PackageValidationError::Manifest(
                        ValidationError::SizeOverflow,
                    ))?;
        }

        let ordered: Vec<&CategoryRecord> = {
            let mut values: Vec<&CategoryRecord> = records.values().copied().collect();
            values.sort_by_key(|record| record.category.canonical_order());
            values
        };
        for record in ordered {
            let category = record.category;
            if validate_sha256(&record.digest).is_err() {
                return Err(PackageValidationError::CategoryDigestMismatch {
                    category,
                    expected: "<well-formed sha256>".to_string(),
                    actual: record.digest.clone(),
                });
            }
            if category == PackageCategory::Workspace {
                if !record.files.is_empty() {
                    return Err(PackageValidationError::InvalidCategoryFile {
                        path: record
                            .files
                            .first()
                            .map(|file| file.path.clone())
                            .unwrap_or_default(),
                        reason:
                            "workspace files live in the embedded handoff manifest, not category files"
                                .to_string(),
                    });
                }
                let expected = category_digest(
                    PackageCategory::Workspace,
                    &self.handoff.files,
                    &self.handoff.deleted_paths,
                );
                if record.digest != expected {
                    return Err(PackageValidationError::CategoryDigestMismatch {
                        category,
                        expected,
                        actual: record.digest.clone(),
                    });
                }
                continue;
            }

            let expected_prefix = format!("{}/", category.as_str());
            let mut category_paths = HashSet::new();
            for file in &record.files {
                if validate_logical_path(&file.path).is_err() {
                    return Err(PackageValidationError::InvalidCategoryFile {
                        path: file.path.clone(),
                        reason: "invalid logical path".to_string(),
                    });
                }
                if !file.path.starts_with(&expected_prefix) {
                    return Err(PackageValidationError::InvalidCategoryFile {
                        path: file.path.clone(),
                        reason: format!("path is outside {expected_prefix} category namespace"),
                    });
                }
                if validate_sha256(&file.sha256).is_err() {
                    return Err(PackageValidationError::InvalidCategoryFile {
                        path: file.path.clone(),
                        reason: "invalid sha256 digest".to_string(),
                    });
                }
                if file.size > limits.max_file_size {
                    return Err(PackageValidationError::Manifest(
                        ValidationError::FileTooLarge {
                            path: file.path.clone(),
                            actual: file.size,
                            limit: limits.max_file_size,
                        },
                    ));
                }
                if metadata_paths().contains(&file.path.as_str())
                    && file.size > MAX_CATEGORY_METADATA_BYTES
                {
                    return Err(PackageValidationError::InvalidCategoryFile {
                        path: file.path.clone(),
                        reason: format!(
                            "metadata file exceeds {MAX_CATEGORY_METADATA_BYTES} byte ceiling"
                        ),
                    });
                }
                if !category_paths.insert(portable_path_key(&file.path)) {
                    return Err(PackageValidationError::Manifest(
                        ValidationError::DuplicatePath(file.path.clone()),
                    ));
                }
                if !archive_keys.insert(portable_path_key(&file.path)) {
                    return Err(PackageValidationError::Manifest(
                        ValidationError::DuplicatePath(file.path.clone()),
                    ));
                }
                entry_count += 1;
                if entry_count > limits.max_files {
                    return Err(PackageValidationError::Manifest(
                        ValidationError::TooManyFiles {
                            actual: entry_count,
                            limit: limits.max_files,
                        },
                    ));
                }
                total_size =
                    total_size
                        .checked_add(file.size)
                        .ok_or(PackageValidationError::Manifest(
                            ValidationError::SizeOverflow,
                        ))?;
                if total_size > limits.max_total_size {
                    return Err(PackageValidationError::Manifest(
                        ValidationError::PackageTooLarge {
                            actual: total_size,
                            limit: limits.max_total_size,
                        },
                    ));
                }
            }
            for key in &category_paths {
                for parent in ancestor_keys(key) {
                    if category_paths.contains(&parent) {
                        let file_path = record
                            .files
                            .iter()
                            .find(|file| portable_path_key(&file.path) == *key)
                            .map(|file| file.path.clone())
                            .unwrap_or_else(|| key.clone());
                        return Err(PackageValidationError::Manifest(
                            ValidationError::DuplicatePath(file_path),
                        ));
                    }
                }
            }
            for path in required_paths(category) {
                if !record.files.iter().any(|file| file.path == *path) {
                    return Err(PackageValidationError::MissingCategoryFile { category, path });
                }
            }
            let expected = category_digest(category, &record.files, &[]);
            if record.digest != expected {
                return Err(PackageValidationError::CategoryDigestMismatch {
                    category,
                    expected,
                    actual: record.digest.clone(),
                });
            }
        }

        let workspace = Self::record(&records, PackageCategory::Workspace)?;
        let provider_state = Self::record(&records, PackageCategory::ProviderState)?;
        let events = Self::record(&records, PackageCategory::Events)?;
        for (name, expected, actual) in [
            (
                "workspace",
                workspace.digest.as_str(),
                self.barrier.workspace.content_sha256.as_str(),
            ),
            (
                "provider_state",
                provider_state.digest.as_str(),
                self.barrier.provider_state.content_sha256.as_str(),
            ),
            (
                "events",
                events.digest.as_str(),
                self.barrier.events.content_sha256.as_str(),
            ),
        ] {
            if expected != actual {
                return Err(PackageValidationError::BarrierHashMismatch {
                    category: name,
                    expected: expected.to_string(),
                    actual: actual.to_string(),
                });
            }
        }
        Ok(())
    }

    /// Validates parsed metadata payloads against the sealed barrier record.
    /// Must run after archive payload hashes have been verified.
    pub fn validate_payload_metadata(
        &self,
        metadata: &HashMap<String, Vec<u8>>,
    ) -> Result<PackageReview, PackageValidationError> {
        let mut review = PackageReview::default();
        let categories: HashMap<PackageCategory, &CategoryRecord> = self
            .categories
            .iter()
            .map(|record| (record.category, record))
            .collect();

        let task_bytes =
            metadata
                .get(TASK_STATE_PATH)
                .ok_or(PackageValidationError::MissingCategoryFile {
                    category: PackageCategory::TaskState,
                    path: TASK_STATE_PATH,
                })?;
        let task: TaskState =
            parse_metadata(PackageCategory::TaskState, TASK_STATE_PATH, task_bytes)?;
        validate_task_state(&task)?;

        let policy_bytes =
            metadata
                .get(POLICY_PATH)
                .ok_or(PackageValidationError::MissingCategoryFile {
                    category: PackageCategory::Policy,
                    path: POLICY_PATH,
                })?;
        let policy: TaskPolicy =
            parse_metadata(PackageCategory::Policy, POLICY_PATH, policy_bytes)?;
        validate_policy(&policy)?;

        let events_bytes =
            metadata
                .get(EVENTS_PATH)
                .ok_or(PackageValidationError::MissingCategoryFile {
                    category: PackageCategory::Events,
                    path: EVENTS_PATH,
                })?;
        let segment: EventsSegment =
            parse_metadata(PackageCategory::Events, EVENTS_PATH, events_bytes)?;
        let events_review = validate_events_segment(&segment, Some(self.barrier.events.coverage))?;
        review.notices.extend(events_review.notices);

        let meta_bytes = metadata.get(PROVIDER_META_PATH).ok_or(
            PackageValidationError::MissingCategoryFile {
                category: PackageCategory::ProviderState,
                path: PROVIDER_META_PATH,
            },
        )?;
        let meta: ProviderStateMeta = parse_metadata(
            PackageCategory::ProviderState,
            PROVIDER_META_PATH,
            meta_bytes,
        )?;
        validate_provider_state_meta(&meta, self.barrier.provider_state.event_cursor)?;

        if let Some(_record) = categories.get(&PackageCategory::SecretRefs) {
            let bytes = metadata.get(SECRET_REFS_PATH).ok_or(
                PackageValidationError::MissingCategoryFile {
                    category: PackageCategory::SecretRefs,
                    path: SECRET_REFS_PATH,
                },
            )?;
            let refs: Vec<SecretRef> =
                parse_metadata(PackageCategory::SecretRefs, SECRET_REFS_PATH, bytes)?;
            validate_secret_refs(&refs)?;
        }
        if let Some(_record) = categories.get(&PackageCategory::Artifacts) {
            let bytes = metadata.get(ARTIFACTS_PATH).ok_or(
                PackageValidationError::MissingCategoryFile {
                    category: PackageCategory::Artifacts,
                    path: ARTIFACTS_PATH,
                },
            )?;
            let artifacts: Vec<ArtifactEntry> =
                parse_metadata(PackageCategory::Artifacts, ARTIFACTS_PATH, bytes)?;
            validate_artifacts(&artifacts)?;
        }
        Ok(review)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::barrier::{
        is_valid_capture_id, BarrierRecord, EventsBinding, ProviderStateBinding, WorkspaceBinding,
    };
    use crate::file_entry;
    use crate::SCHEMA_VERSION;

    fn capture_id(ch: char) -> String {
        format!("cap_{}", ch.to_string().repeat(32))
    }

    fn sample_task_state() -> TaskState {
        TaskState {
            goal: "finish handoff pipeline".to_string(),
            constraints: vec!["no kernel wire change".to_string()],
            plan: vec!["write".to_string(), "verify".to_string()],
            current_stage: "verification".to_string(),
            completed_work: vec!["writer".to_string()],
            remaining_work: vec!["unpacker tests".to_string()],
            recent_user_instruction: "do not push".to_string(),
        }
    }

    fn sample_policy() -> TaskPolicy {
        TaskPolicy {
            tool_class_allowlist: vec!["read".to_string(), "write".to_string()],
            path_prefixes: vec!["src".to_string(), ".".to_string()],
            resource_limits: ResourceLimits {
                max_file_bytes: 1024,
                max_total_bytes: 4096,
                max_duration_secs: 600,
            },
            network_egress_allowlist: vec!["api.example.com:443".to_string()],
            reapproval_scopes: vec!["write".to_string()],
        }
    }

    fn sample_event(seq: u64) -> EventRecord {
        EventRecord {
            seq,
            kind: "tool_call".to_string(),
            tool_call_id: Some(format!("call-{seq}")),
            tool_class: Some("read".to_string()),
            exit_status: Some("ok".to_string()),
            effect_confirmed: Some(true),
            retry_allowed: Some(true),
        }
    }

    fn sample_events() -> EventsSegment {
        EventsSegment {
            schema_version: 1,
            coverage: EventCoverage { from: 0, to: 1 },
            explicit_empty: false,
            events: vec![sample_event(0)],
        }
    }

    fn sample_provider_meta() -> ProviderStateMeta {
        ProviderStateMeta {
            schema_version: 1,
            provider_event_cursor: 1,
            provider_revision: 7,
        }
    }

    fn fixture() -> (PackageManifest, HashMap<String, Vec<u8>>) {
        let task_bytes = serde_json::to_vec(&sample_task_state()).unwrap();
        let policy_bytes = serde_json::to_vec(&sample_policy()).unwrap();
        let events_bytes = serde_json::to_vec(&sample_events()).unwrap();
        let meta_bytes = serde_json::to_vec(&sample_provider_meta()).unwrap();
        let checkpoint = b"provider-checkpoint".to_vec();

        let mut metadata = HashMap::new();
        metadata.insert(TASK_STATE_PATH.to_string(), task_bytes.clone());
        metadata.insert(POLICY_PATH.to_string(), policy_bytes.clone());
        metadata.insert(EVENTS_PATH.to_string(), events_bytes.clone());
        metadata.insert(PROVIDER_META_PATH.to_string(), meta_bytes.clone());

        let task_files = vec![file_entry(TASK_STATE_PATH, &task_bytes, false)];
        let policy_files = vec![file_entry(POLICY_PATH, &policy_bytes, false)];
        let events_files = vec![file_entry(EVENTS_PATH, &events_bytes, false)];
        let provider_files = vec![
            file_entry(PROVIDER_META_PATH, &meta_bytes, false),
            file_entry(PROVIDER_CHECKPOINT_PATH, &checkpoint, false),
        ];
        let workspace_files = vec![file_entry("src/main.rs", b"hello", false)];
        let deleted_paths = vec!["stale.txt".to_string()];

        let task_digest = category_digest(PackageCategory::TaskState, &task_files, &[]);
        let policy_digest = category_digest(PackageCategory::Policy, &policy_files, &[]);
        let events_digest = category_digest(PackageCategory::Events, &events_files, &[]);
        let provider_digest = category_digest(PackageCategory::ProviderState, &provider_files, &[]);
        let workspace_digest =
            category_digest(PackageCategory::Workspace, &workspace_files, &deleted_paths);

        let categories = vec![
            CategoryRecord {
                category: PackageCategory::TaskState,
                digest: task_digest,
                files: task_files,
            },
            CategoryRecord {
                category: PackageCategory::ProviderState,
                digest: provider_digest.clone(),
                files: provider_files,
            },
            CategoryRecord {
                category: PackageCategory::Workspace,
                digest: workspace_digest.clone(),
                files: Vec::new(),
            },
            CategoryRecord {
                category: PackageCategory::Policy,
                digest: policy_digest,
                files: policy_files,
            },
            CategoryRecord {
                category: PackageCategory::Events,
                digest: events_digest.clone(),
                files: events_files,
            },
        ];
        let id = capture_id('a');
        let barrier = BarrierRecord {
            capture_id: id.clone(),
            events: EventsBinding {
                capture_id: id.clone(),
                capture_seq: 0,
                content_sha256: events_digest,
                coverage: EventCoverage { from: 0, to: 1 },
            },
            provider_state: ProviderStateBinding {
                capture_id: id.clone(),
                capture_seq: 1,
                content_sha256: provider_digest,
                event_cursor: 1,
            },
            workspace: WorkspaceBinding {
                capture_id: id,
                capture_seq: 2,
                content_sha256: workspace_digest,
            },
        };
        let handoff = HandoffManifest {
            schema_version: SCHEMA_VERSION,
            task_id: "task-1".to_string(),
            execution_id: "exec-1".to_string(),
            migration_id: "migration-1".to_string(),
            source_platform: "linux-x86_64".to_string(),
            image_digest: format!("sha256:{}", "a".repeat(64)),
            agent_id: "opencode".to_string(),
            agent_version: "2.5.1".to_string(),
            files: workspace_files,
            deleted_paths,
        };
        (
            PackageManifest {
                schema_version: PACKAGE_SCHEMA_VERSION,
                handoff,
                categories,
                barrier,
            },
            metadata,
        )
    }

    fn record_mut(
        manifest: &mut PackageManifest,
        category: PackageCategory,
    ) -> &mut CategoryRecord {
        manifest
            .categories
            .iter_mut()
            .find(|record| record.category == category)
            .expect("fixture category present")
    }

    #[test]
    fn category_table_matches_v1_contract() {
        let expected = [
            (
                PackageCategory::TaskState,
                CategoryDisposition::Required,
                "task_state",
            ),
            (
                PackageCategory::ProviderState,
                CategoryDisposition::Required,
                "provider_state",
            ),
            (
                PackageCategory::Workspace,
                CategoryDisposition::Required,
                "workspace",
            ),
            (
                PackageCategory::Policy,
                CategoryDisposition::Required,
                "policy",
            ),
            (
                PackageCategory::SecretRefs,
                CategoryDisposition::Optional,
                "secret_refs",
            ),
            (
                PackageCategory::Artifacts,
                CategoryDisposition::Optional,
                "artifacts",
            ),
            (
                PackageCategory::Events,
                CategoryDisposition::Required,
                "events",
            ),
            (
                PackageCategory::ProcessHandles,
                CategoryDisposition::Rejected,
                "process_handles",
            ),
            (
                PackageCategory::ApprovalResponder,
                CategoryDisposition::Rejected,
                "approval_responder",
            ),
            (
                PackageCategory::OpenSocket,
                CategoryDisposition::Rejected,
                "open_socket",
            ),
            (PackageCategory::Home, CategoryDisposition::Rejected, "home"),
        ];
        assert_eq!(PackageCategory::all().len(), expected.len());
        for (category, disposition, name) in expected {
            assert_eq!(category.disposition(), disposition, "{name}");
            assert_eq!(category.as_str(), name);
            assert_eq!(
                category.is_rejected(),
                disposition == CategoryDisposition::Rejected
            );
            assert_eq!(
                disposition.as_str(),
                match disposition {
                    CategoryDisposition::Required => "required",
                    CategoryDisposition::Optional => "optional",
                    CategoryDisposition::Rejected => "rejected",
                }
            );
            let roundtrip: PackageCategory =
                serde_json::from_value(serde_json::to_value(category).unwrap()).unwrap();
            assert_eq!(roundtrip, category);
        }
        let unknown: Result<PackageCategory, _> = serde_json::from_str("\"pid\"");
        assert!(unknown.is_err());
        assert!(required_paths(PackageCategory::TaskState).contains(&TASK_STATE_PATH));
        assert!(required_paths(PackageCategory::ProviderState).contains(&PROVIDER_META_PATH));
        assert!(required_paths(PackageCategory::ProviderState).contains(&PROVIDER_CHECKPOINT_PATH));
        assert!(required_paths(PackageCategory::Events).contains(&EVENTS_PATH));
        assert_eq!(metadata_paths().len(), 6);
    }

    #[test]
    fn valid_manifest_and_metadata_validate() {
        let (manifest, metadata) = fixture();
        manifest.validate(ValidationLimits::default()).unwrap();
        let review = manifest.validate_payload_metadata(&metadata).unwrap();
        assert!(!review.requires_review());
        assert_eq!(manifest.digest(), manifest.canonicalized().digest());
    }

    #[test]
    fn rejects_unsupported_schema_unknown_fields_and_bad_manifest_json() {
        let (mut manifest, _) = fixture();
        manifest.schema_version = 2;
        assert!(matches!(
            manifest.validate(ValidationLimits::default()),
            Err(PackageValidationError::UnsupportedSchema(2))
        ));

        let (manifest, _) = fixture();
        let mut value = serde_json::to_value(&manifest).unwrap();
        value["unexpected"] = serde_json::json!(true);
        let bytes = serde_json::to_vec(&value).unwrap();
        assert!(matches!(
            PackageManifest::from_json_bytes(&bytes, ValidationLimits::default()),
            Err(PackageError::ManifestParse(_))
        ));

        let mut value = serde_json::to_value(&manifest).unwrap();
        value["categories"][0]["category"] = serde_json::json!("pid");
        let bytes = serde_json::to_vec(&value).unwrap();
        assert!(matches!(
            PackageManifest::from_json_bytes(&bytes, ValidationLimits::default()),
            Err(PackageError::ManifestParse(_))
        ));
        assert!(matches!(
            PackageManifest::from_json_bytes(b"{not json", ValidationLimits::default()),
            Err(PackageError::ManifestParse(_))
        ));
    }

    #[test]
    fn enforces_required_optional_rejected_and_duplicate_categories() {
        let (mut manifest, _) = fixture();
        manifest
            .categories
            .retain(|record| record.category != PackageCategory::TaskState);
        assert!(matches!(
            manifest.validate(ValidationLimits::default()),
            Err(PackageValidationError::MissingRequiredCategory(
                PackageCategory::TaskState
            ))
        ));

        for rejected in [
            PackageCategory::ProcessHandles,
            PackageCategory::ApprovalResponder,
            PackageCategory::OpenSocket,
            PackageCategory::Home,
        ] {
            let (mut manifest, _) = fixture();
            manifest.categories.push(CategoryRecord {
                category: rejected,
                digest: format!("sha256:{}", "b".repeat(64)),
                files: Vec::new(),
            });
            assert!(matches!(
                manifest.validate(ValidationLimits::default()),
                Err(PackageValidationError::RejectedCategory(category)) if category == rejected
            ));
        }

        let (mut manifest, _) = fixture();
        let duplicate = manifest.categories[0].clone();
        manifest.categories.push(duplicate);
        assert!(matches!(
            manifest.validate(ValidationLimits::default()),
            Err(PackageValidationError::DuplicateCategory(
                PackageCategory::TaskState
            ))
        ));

        let (mut manifest, mut metadata) = fixture();
        let refs_bytes = br#"[{"name":"API_KEY","provider":"vault"}]"#.to_vec();
        let refs_files = vec![file_entry(SECRET_REFS_PATH, &refs_bytes, false)];
        let refs_digest = category_digest(PackageCategory::SecretRefs, &refs_files, &[]);
        metadata.insert(SECRET_REFS_PATH.to_string(), refs_bytes);
        manifest.categories.push(CategoryRecord {
            category: PackageCategory::SecretRefs,
            digest: refs_digest,
            files: refs_files,
        });
        manifest.validate(ValidationLimits::default()).unwrap();
        manifest.validate_payload_metadata(&metadata).unwrap();
    }

    #[test]
    fn rejects_category_digest_path_and_limit_violations() {
        let (mut manifest, _) = fixture();
        let task = record_mut(&mut manifest, PackageCategory::TaskState);
        task.files[0].sha256 = format!("sha256:{}", "b".repeat(64));
        assert!(matches!(
            manifest.validate(ValidationLimits::default()),
            Err(PackageValidationError::CategoryDigestMismatch {
                category: PackageCategory::TaskState,
                ..
            })
        ));

        let (mut manifest, _) = fixture();
        let task = record_mut(&mut manifest, PackageCategory::TaskState);
        task.files[0].path = "../evil".to_string();
        assert!(matches!(
            manifest.validate(ValidationLimits::default()),
            Err(PackageValidationError::InvalidCategoryFile { .. })
        ));

        let (mut manifest, _) = fixture();
        let task = record_mut(&mut manifest, PackageCategory::TaskState);
        task.files[0].path = "policy/policy.json".to_string();
        assert!(matches!(
            manifest.validate(ValidationLimits::default()),
            Err(PackageValidationError::InvalidCategoryFile { .. })
        ));

        let (mut manifest, _) = fixture();
        let workspace = record_mut(&mut manifest, PackageCategory::Workspace);
        workspace.files.push(file_entry("workspace/x", b"x", false));
        assert!(matches!(
            manifest.validate(ValidationLimits::default()),
            Err(PackageValidationError::InvalidCategoryFile { .. })
        ));

        let (mut manifest, _) = fixture();
        let task = record_mut(&mut manifest, PackageCategory::TaskState);
        task.files
            .push(file_entry("task_state/task.json/child", b"x", false));
        task.digest = category_digest(PackageCategory::TaskState, &task.files, &[]);
        assert!(matches!(
            manifest.validate(ValidationLimits::default()),
            Err(PackageValidationError::Manifest(
                ValidationError::DuplicatePath(_)
            ))
        ));

        let (mut manifest, _) = fixture();
        let task = record_mut(&mut manifest, PackageCategory::TaskState);
        task.files.clear();
        task.digest = category_digest(PackageCategory::TaskState, &[], &[]);
        assert!(matches!(
            manifest.validate(ValidationLimits::default()),
            Err(PackageValidationError::MissingCategoryFile {
                category: PackageCategory::TaskState,
                path: TASK_STATE_PATH
            })
        ));

        let (mut manifest, _) = fixture();
        let workspace = record_mut(&mut manifest, PackageCategory::Workspace);
        workspace.digest = format!("sha256:{}", "c".repeat(64));
        assert!(matches!(
            manifest.validate(ValidationLimits::default()),
            Err(PackageValidationError::CategoryDigestMismatch {
                category: PackageCategory::Workspace,
                ..
            })
        ));

        let (mut manifest, _) = fixture();
        let task = record_mut(&mut manifest, PackageCategory::TaskState);
        task.files[0].size = MAX_CATEGORY_METADATA_BYTES + 1;
        task.digest = category_digest(PackageCategory::TaskState, &task.files, &[]);
        assert!(matches!(
            manifest.validate(ValidationLimits::default()),
            Err(PackageValidationError::InvalidCategoryFile { .. })
        ));

        let (manifest, _) = fixture();
        let tiny_files = ValidationLimits {
            max_files: 2,
            ..ValidationLimits::default()
        };
        assert!(matches!(
            manifest.validate(tiny_files),
            Err(PackageValidationError::Manifest(
                ValidationError::TooManyFiles { .. }
            ))
        ));
        let tiny_size = ValidationLimits {
            max_total_size: 8,
            ..ValidationLimits::default()
        };
        assert!(matches!(
            manifest.validate(tiny_size),
            Err(PackageValidationError::Manifest(
                ValidationError::PackageTooLarge { .. }
            ))
        ));
    }

    #[test]
    fn rejects_barrier_binding_order_hash_and_cursor_tampering() {
        let (mut manifest, _) = fixture();
        manifest.barrier.events.capture_id = "cap_bad".to_string();
        assert!(matches!(
            manifest.validate(ValidationLimits::default()),
            Err(PackageValidationError::InvalidCaptureId(_))
        ));

        let (mut manifest, _) = fixture();
        manifest.barrier.capture_id = capture_id('b');
        assert!(matches!(
            manifest.validate(ValidationLimits::default()),
            Err(PackageValidationError::BarrierCaptureIdMismatch {
                category: "events",
                ..
            })
        ));

        let (mut manifest, _) = fixture();
        manifest.barrier.events.capture_id = capture_id('b');
        assert!(matches!(
            manifest.validate(ValidationLimits::default()),
            Err(PackageValidationError::BarrierCaptureIdMismatch {
                category: "events",
                ..
            })
        ));

        let (mut manifest, _) = fixture();
        manifest.barrier.provider_state.capture_seq = 2;
        assert!(matches!(
            manifest.validate(ValidationLimits::default()),
            Err(PackageValidationError::BarrierCaptureOrder {
                category: "provider_state",
                expected: 1,
                actual: 2
            })
        ));

        let (mut manifest, _) = fixture();
        manifest.barrier.workspace.capture_seq = 1;
        assert!(matches!(
            manifest.validate(ValidationLimits::default()),
            Err(PackageValidationError::BarrierCaptureOrder {
                category: "workspace",
                expected: 2,
                actual: 1
            })
        ));

        let (mut manifest, _) = fixture();
        manifest.barrier.events.content_sha256 = format!("sha256:{}", "d".repeat(64));
        assert!(matches!(
            manifest.validate(ValidationLimits::default()),
            Err(PackageValidationError::BarrierHashMismatch {
                category: "events",
                ..
            })
        ));

        let (mut manifest, _) = fixture();
        manifest.barrier.provider_state.event_cursor = 0;
        assert!(matches!(
            manifest.validate(ValidationLimits::default()),
            Err(PackageValidationError::ProviderStateStale {
                observed: 0,
                expected: 1
            })
        ));

        let (mut manifest, _) = fixture();
        manifest.barrier.provider_state.event_cursor = 2;
        assert!(matches!(
            manifest.validate(ValidationLimits::default()),
            Err(PackageValidationError::ProviderStateAhead {
                observed: 2,
                expected: 1
            })
        ));

        let (mut manifest, _) = fixture();
        manifest.barrier.events.coverage = EventCoverage { from: 2, to: 1 };
        assert!(matches!(
            manifest.validate(ValidationLimits::default()),
            Err(PackageValidationError::BarrierCoverageInvalid { .. })
        ));
    }

    #[test]
    fn events_segment_validation_rules_and_review_notices() {
        let valid = sample_events();
        let review =
            validate_events_segment(&valid, Some(EventCoverage { from: 0, to: 1 })).unwrap();
        assert!(!review.requires_review());

        let mut needs_review = valid.clone();
        needs_review.events[0].effect_confirmed = Some(false);
        needs_review.events[0].retry_allowed = Some(false);
        let review = validate_events_segment(&needs_review, None).unwrap();
        assert_eq!(
            review.notices,
            vec![
                ReviewNotice::EffectUnconfirmed {
                    tool_call_id: "call-0".to_string()
                },
                ReviewNotice::RetryDisallowed {
                    tool_call_id: "call-0".to_string()
                },
            ]
        );

        let mut missing_id = valid.clone();
        missing_id.events[0].tool_call_id = None;
        assert!(matches!(
            validate_events_segment(&missing_id, None),
            Err(PackageValidationError::InvalidEvent { index: 0, .. })
        ));

        let mut missing_effect = valid.clone();
        missing_effect.events[0].effect_confirmed = None;
        assert!(matches!(
            validate_events_segment(&missing_effect, None),
            Err(PackageValidationError::InvalidEvent { .. })
        ));

        let mut non_tool_fields = valid.clone();
        non_tool_fields.events[0].kind = "user_message".to_string();
        assert!(matches!(
            validate_events_segment(&non_tool_fields, None),
            Err(PackageValidationError::InvalidEvent { .. })
        ));

        let mut non_tool_ok = EventsSegment {
            schema_version: 1,
            coverage: EventCoverage { from: 0, to: 1 },
            explicit_empty: false,
            events: vec![EventRecord {
                seq: 0,
                kind: "user_message".to_string(),
                tool_call_id: None,
                tool_class: None,
                exit_status: None,
                effect_confirmed: None,
                retry_allowed: None,
            }],
        };
        validate_events_segment(&non_tool_ok, None).unwrap();
        non_tool_ok.events[0].seq = 1;
        assert!(matches!(
            validate_events_segment(&non_tool_ok, None),
            Err(PackageValidationError::EventSequenceMismatch {
                expected: 0,
                actual: 1
            })
        ));

        let mut gap = sample_events();
        gap.coverage = EventCoverage { from: 0, to: 2 };
        gap.events = vec![sample_event(0), sample_event(2)];
        assert!(matches!(
            validate_events_segment(&gap, None),
            Err(PackageValidationError::EventSequenceMismatch {
                expected: 1,
                actual: 2
            })
        ));

        let mut short = sample_events();
        short.coverage = EventCoverage { from: 0, to: 2 };
        assert!(matches!(
            validate_events_segment(&short, None),
            Err(PackageValidationError::EventSequenceMismatch {
                expected: 2,
                actual: 1
            })
        ));

        let mismatch = validate_events_segment(&valid, Some(EventCoverage { from: 0, to: 2 }));
        assert!(matches!(
            mismatch,
            Err(PackageValidationError::BarrierCoverageMismatch {
                expected_from: 0,
                expected_to: 2,
                actual_from: 0,
                actual_to: 1
            })
        ));

        let empty_ok = EventsSegment {
            schema_version: 1,
            coverage: EventCoverage { from: 3, to: 3 },
            explicit_empty: true,
            events: Vec::new(),
        };
        validate_events_segment(&empty_ok, Some(EventCoverage { from: 3, to: 3 })).unwrap();

        let mut empty_bad_interval = empty_ok.clone();
        empty_bad_interval.coverage = EventCoverage { from: 3, to: 4 };
        assert!(matches!(
            validate_events_segment(&empty_bad_interval, None),
            Err(PackageValidationError::BarrierCoverageInvalid { .. })
        ));

        let mut empty_with_events = empty_ok.clone();
        empty_with_events.events = vec![sample_event(3)];
        assert!(matches!(
            validate_events_segment(&empty_with_events, None),
            Err(PackageValidationError::UnexpectedExplicitEmpty)
        ));

        let undeclared_empty = EventsSegment {
            schema_version: 1,
            coverage: EventCoverage { from: 0, to: 0 },
            explicit_empty: false,
            events: Vec::new(),
        };
        assert!(matches!(
            validate_events_segment(&undeclared_empty, None),
            Err(PackageValidationError::MissingExplicitEmptyDeclaration)
        ));

        let mut bad_schema = valid.clone();
        bad_schema.schema_version = 2;
        assert!(matches!(
            validate_events_segment(&bad_schema, None),
            Err(PackageValidationError::UnsupportedPayloadSchema {
                category: PackageCategory::Events,
                version: 2
            })
        ));

        let mut bad_interval = valid.clone();
        bad_interval.coverage = EventCoverage { from: 2, to: 1 };
        assert!(matches!(
            validate_events_segment(&bad_interval, None),
            Err(PackageValidationError::BarrierCoverageInvalid { .. })
        ));

        let mut bad_kind = valid;
        bad_kind.events[0].kind = " ".to_string();
        bad_kind.events[0].tool_call_id = None;
        bad_kind.events[0].tool_class = None;
        bad_kind.events[0].exit_status = None;
        bad_kind.events[0].effect_confirmed = None;
        bad_kind.events[0].retry_allowed = None;
        assert!(matches!(
            validate_events_segment(&bad_kind, None),
            Err(PackageValidationError::InvalidEvent { index: 0, .. })
        ));
    }

    #[test]
    fn provider_state_meta_validation_rules() {
        let meta = sample_provider_meta();
        validate_provider_state_meta(&meta, 1).unwrap();
        assert!(matches!(
            validate_provider_state_meta(&meta, 2),
            Err(PackageValidationError::ProviderStateStale {
                observed: 1,
                expected: 2
            })
        ));
        assert!(matches!(
            validate_provider_state_meta(&meta, 0),
            Err(PackageValidationError::ProviderStateAhead {
                observed: 1,
                expected: 0
            })
        ));
        let mut bad_schema = meta.clone();
        bad_schema.schema_version = 2;
        assert!(matches!(
            validate_provider_state_meta(&bad_schema, 1),
            Err(PackageValidationError::UnsupportedPayloadSchema {
                category: PackageCategory::ProviderState,
                version: 2
            })
        ));
    }

    #[test]
    fn payload_semantic_validation_rejects_invalid_and_reports_review() {
        let (manifest, metadata) = fixture();

        let mut bad_task = metadata.clone();
        let mut task = sample_task_state();
        task.goal = "   ".to_string();
        bad_task.insert(
            TASK_STATE_PATH.to_string(),
            serde_json::to_vec(&task).unwrap(),
        );
        assert!(matches!(
            manifest.validate_payload_metadata(&bad_task),
            Err(PackageValidationError::InvalidCategoryPayload {
                category: PackageCategory::TaskState,
                ..
            })
        ));

        let mut bad_policy = metadata.clone();
        let mut policy = sample_policy();
        policy.resource_limits.max_total_bytes = 1;
        bad_policy.insert(
            POLICY_PATH.to_string(),
            serde_json::to_vec(&policy).unwrap(),
        );
        assert!(matches!(
            manifest.validate_payload_metadata(&bad_policy),
            Err(PackageValidationError::InvalidPolicy { .. })
        ));

        let mut bad_prefix = metadata.clone();
        let mut policy = sample_policy();
        policy.path_prefixes = vec!["../escape".to_string()];
        bad_prefix.insert(
            POLICY_PATH.to_string(),
            serde_json::to_vec(&policy).unwrap(),
        );
        assert!(matches!(
            manifest.validate_payload_metadata(&bad_prefix),
            Err(PackageValidationError::InvalidCategoryPayload {
                category: PackageCategory::Policy,
                ..
            })
        ));

        let mut bad_events = metadata.clone();
        bad_events.insert(EVENTS_PATH.to_string(), b"not-json".to_vec());
        assert!(matches!(
            manifest.validate_payload_metadata(&bad_events),
            Err(PackageValidationError::InvalidCategoryPayload {
                category: PackageCategory::Events,
                ..
            })
        ));

        let mut stale_provider = metadata.clone();
        let mut meta = sample_provider_meta();
        meta.provider_event_cursor = 0;
        stale_provider.insert(
            PROVIDER_META_PATH.to_string(),
            serde_json::to_vec(&meta).unwrap(),
        );
        assert!(matches!(
            manifest.validate_payload_metadata(&stale_provider),
            Err(PackageValidationError::ProviderStateStale {
                observed: 0,
                expected: 1
            })
        ));

        let mut missing_provider = metadata.clone();
        missing_provider.remove(PROVIDER_META_PATH);
        assert!(matches!(
            manifest.validate_payload_metadata(&missing_provider),
            Err(PackageValidationError::MissingCategoryFile {
                category: PackageCategory::ProviderState,
                path: PROVIDER_META_PATH
            })
        ));

        let mut review_meta = metadata;
        review_meta.insert(
            EVENTS_PATH.to_string(),
            serde_json::to_vec(&EventsSegment {
                schema_version: 1,
                coverage: EventCoverage { from: 0, to: 1 },
                explicit_empty: false,
                events: vec![EventRecord {
                    seq: 0,
                    kind: "tool_call".to_string(),
                    tool_call_id: Some("c1".to_string()),
                    tool_class: Some("write".to_string()),
                    exit_status: Some("ok".to_string()),
                    effect_confirmed: Some(false),
                    retry_allowed: Some(false),
                }],
            })
            .unwrap(),
        );
        let review = manifest.validate_payload_metadata(&review_meta).unwrap();
        assert!(review.requires_review());
        assert_eq!(review.notices.len(), 2);
    }

    #[test]
    fn optional_categories_validate_and_secret_values_are_rejected() {
        let (mut manifest, mut metadata) = fixture();
        let refs_bytes = br#"[{"name":"API_KEY","provider":"vault"}]"#.to_vec();
        let refs_files = vec![file_entry(SECRET_REFS_PATH, &refs_bytes, false)];
        let refs_digest = category_digest(PackageCategory::SecretRefs, &refs_files, &[]);
        metadata.insert(SECRET_REFS_PATH.to_string(), refs_bytes);
        manifest.categories.push(CategoryRecord {
            category: PackageCategory::SecretRefs,
            digest: refs_digest,
            files: refs_files,
        });

        let artifact_bytes = serde_json::to_vec(&vec![ArtifactEntry {
            logical_path: "out/result.log".to_string(),
            size: 3,
            sha256: format!("sha256:{}", "e".repeat(64)),
            source: "workspace".to_string(),
        }])
        .unwrap();
        let artifact_files = vec![file_entry(ARTIFACTS_PATH, &artifact_bytes, false)];
        let artifact_digest = category_digest(PackageCategory::Artifacts, &artifact_files, &[]);
        metadata.insert(ARTIFACTS_PATH.to_string(), artifact_bytes);
        manifest.categories.push(CategoryRecord {
            category: PackageCategory::Artifacts,
            digest: artifact_digest,
            files: artifact_files,
        });
        manifest.validate(ValidationLimits::default()).unwrap();
        manifest.validate_payload_metadata(&metadata).unwrap();

        let mut with_value = metadata.clone();
        with_value.insert(
            SECRET_REFS_PATH.to_string(),
            br#"[{"name":"API_KEY","provider":"vault","value":"secret"}]"#.to_vec(),
        );
        assert!(matches!(
            manifest.validate_payload_metadata(&with_value),
            Err(PackageValidationError::InvalidCategoryPayload {
                category: PackageCategory::SecretRefs,
                ..
            })
        ));

        let mut empty_name = metadata.clone();
        empty_name.insert(
            SECRET_REFS_PATH.to_string(),
            br#"[{"name":"","provider":"vault"}]"#.to_vec(),
        );
        assert!(matches!(
            manifest.validate_payload_metadata(&empty_name),
            Err(PackageValidationError::InvalidSecretRef { index: 0, .. })
        ));

        let mut bad_artifact = metadata;
        bad_artifact.insert(
            ARTIFACTS_PATH.to_string(),
            serde_json::to_vec(&vec![ArtifactEntry {
                logical_path: "../escape".to_string(),
                size: 3,
                sha256: format!("sha256:{}", "e".repeat(64)),
                source: "workspace".to_string(),
            }])
            .unwrap(),
        );
        assert!(matches!(
            manifest.validate_payload_metadata(&bad_artifact),
            Err(PackageValidationError::InvalidArtifact { index: 0, .. })
        ));
    }

    #[test]
    fn contract_json_matches_code_constants() {
        let raw = include_str!("../../../docs/contracts/handoff-package-v1-barrier.json");
        let doc: serde_json::Value = serde_json::from_str(raw).unwrap();
        assert_eq!(doc["contract"], "eb-handoff.package.v1");
        assert_eq!(doc["contract_version"], 1);
        assert_eq!(doc["package_schema_version"], PACKAGE_SCHEMA_VERSION);
        assert_eq!(
            doc["archive"]["magic_ascii"],
            String::from_utf8(crate::archive::ARCHIVE_MAGIC.to_vec()).unwrap()
        );
        assert_eq!(
            doc["archive"]["format_version"],
            crate::archive::ARCHIVE_FORMAT_VERSION
        );
        assert_eq!(
            doc["archive"]["limits"]["manifest_bytes"],
            MAX_MANIFEST_BYTES
        );
        assert_eq!(
            doc["archive"]["limits"]["category_metadata_bytes"],
            MAX_CATEGORY_METADATA_BYTES
        );
        assert_eq!(
            doc["archive"]["limits"]["stream_chunk_bytes"],
            crate::READ_CHUNK_BYTES
        );
        assert_eq!(
            doc["archive"]["limits"]["default_validation_limits"]["max_files"],
            ValidationLimits::default().max_files
        );
        assert_eq!(
            doc["archive"]["limits"]["default_validation_limits"]["max_file_size"],
            ValidationLimits::default().max_file_size
        );
        assert_eq!(
            doc["archive"]["limits"]["default_validation_limits"]["max_total_size"],
            ValidationLimits::default().max_total_size
        );
        assert_eq!(doc["capture_id"]["regex"], "^cap_[0-9a-f]{32}$");
        assert_eq!(
            doc["capture_id"]["issuance_api"]["internal_generation_public"],
            false
        );
        let session_binding = doc["capture_id"]["issuance_api"]["session_binding"]
            .as_str()
            .unwrap();
        assert!(session_binding.contains("BarrierSession::begin"));
        assert!(session_binding.contains("CaptureId"));
        let workspace_identity = &doc["barrier_record"]["workspace_identity"];
        let identity_fields = workspace_identity["identity_fields"]
            .as_array()
            .unwrap()
            .iter()
            .map(|value| value.as_str().unwrap())
            .collect::<Vec<_>>();
        assert!(identity_fields.iter().any(|field| field.starts_with("dev")));
        assert!(identity_fields.iter().any(|field| field.starts_with("ino")));
        assert!(identity_fields
            .iter()
            .any(|field| field.contains("created")));
        assert!(identity_fields
            .iter()
            .any(|field| field.contains("generation")));
        let excluded = workspace_identity["excluded_from_identity"]
            .as_array()
            .unwrap()
            .iter()
            .map(|value| value.as_str().unwrap())
            .collect::<Vec<_>>();
        assert!(excluded.contains(&"size"));
        assert!(excluded.contains(&"mtime"));

        let workspace_forms = &doc["workspace_forms"];
        assert!(!workspace_forms["accepted"].as_array().unwrap().is_empty());
        let rejected_forms: Vec<&str> = workspace_forms["rejected_preflight"]
            .as_array()
            .unwrap()
            .iter()
            .map(|entry| entry["form"].as_str().unwrap())
            .collect();
        assert!(rejected_forms
            .iter()
            .any(|form| form.contains("Git worktree")));
        assert!(rejected_forms.iter().any(|form| form.contains("LFS")));
        assert!(rejected_forms.iter().any(|form| form.contains("symlink")));
        assert!(rejected_forms
            .iter()
            .any(|form| form.contains("permission bits")));
        assert!(!workspace_forms["not_encoded_in_v1"]
            .as_array()
            .unwrap()
            .is_empty());

        let phases = &doc["validation_phases"];
        assert!(phases["structural_pre_materialization"]["when"]
            .as_str()
            .unwrap()
            .contains("before consuming payload bytes"));
        let semantic_caveat = phases["payload_semantic_post_stream"]["staging_caveat"]
            .as_str()
            .unwrap();
        assert!(semantic_caveat.contains("discard"));
        assert!(semantic_caveat.contains("staging"));
        let import_checks = doc["import_checks"].as_array().unwrap();
        assert!(import_checks
            .iter()
            .any(|check| check.as_str().unwrap().contains("O_NOFOLLOW")));

        let issued = crate::barrier::CaptureIdIssuer::issue().unwrap();
        let id = issued.as_str();
        assert!(is_valid_capture_id(id));
        assert_eq!(crate::barrier::CaptureId::parse(id).unwrap(), issued);
        assert!(is_valid_capture_id(&capture_id('f')));
        assert!(!is_valid_capture_id("cap_abc"));
        assert!(!is_valid_capture_id(&format!("cap_{}", "A".repeat(32))));
        assert!(!is_valid_capture_id("cap_0000000000000000000000000000000g"));

        let categories = doc["categories"].as_array().unwrap();
        assert_eq!(categories.len(), PackageCategory::all().len());
        for category in PackageCategory::all() {
            let entry = categories
                .iter()
                .find(|entry| entry["name"] == category.as_str())
                .unwrap_or_else(|| panic!("contract missing category {}", category.as_str()));
            assert_eq!(entry["disposition"], category.disposition().as_str());
            for path in required_paths(*category) {
                let listed = entry["payload"].as_str() == Some(*path)
                    || entry["payloads"]
                        .as_array()
                        .map(|paths| paths.iter().any(|value| value == *path))
                        .unwrap_or(false);
                assert!(listed, "contract missing payload {path} for {category}");
            }
        }
        let order = doc["capture_order"].as_array().unwrap();
        assert_eq!(order.len(), 3);
        assert_eq!(order[0]["category"], "events");
        assert_eq!(order[0]["capture_seq"], 0);
        assert_eq!(order[1]["category"], "provider_state");
        assert_eq!(order[1]["capture_seq"], 1);
        assert_eq!(order[2]["category"], "workspace");
        assert_eq!(order[2]["capture_seq"], 2);
        assert!(doc["misalignment_probes"]
            .as_array()
            .unwrap()
            .iter()
            .any(|probe| probe["name"] == "all_hashes_valid_provider_data_stale_at_capture"));
        assert!(!doc["anchors"].as_array().unwrap().is_empty());
    }
}
