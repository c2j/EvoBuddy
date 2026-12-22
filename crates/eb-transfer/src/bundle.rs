//! E1 handoff packaging plus the strict E2 `HandoffPackageV1` JSON bridge.
//! The bridge reuses E1 barrier/category digests and real transcript events;
//! it rejects explicit-empty event segments because the E2 Controller requires
//! a non-empty closed event interval.

use crate::events::{exit_status_to_wire, task_events_segment};
use crate::{is_valid_sha256, is_valid_wire_id, random_hex, sha256_bytes, sha256_file, Result, TransferError};
use eb_handoff::{
    is_valid_capture_id, validate_provider_state_meta, verify_package, write_package, ArtifactEntry,
    BarrierSession, CaptureId, CaptureIdIssuer, CategoryRecord, EventRecord, EventsSegment,
    PackageCategory, PackageIdentity, PackageInputs, PackageManifest, ProviderStateMeta, SecretRef,
    TaskPolicy, TaskState, ValidationLimits,
};
use serde::{Deserialize, Serialize};
use std::fs::OpenOptions;
use std::io::Write;
use std::path::{Path, PathBuf};

pub const E2_AUTHORITY_MANIFEST: &str = "eb-handoff-packager";
pub const E2_AUTHORITY_TASK_STATE: &str = "desktop-task-state-whitelist";
pub const E2_AUTHORITY_PROVIDER_STATE: &str = "session-portability-adapter";
pub const E2_AUTHORITY_WORKSPACE: &str = "quiescent-snapshot";
pub const E2_AUTHORITY_POLICY: &str = "desktop-policy-export";
pub const E2_AUTHORITY_SECRET_REFS: &str = "source-packager-secret-refs";
pub const E2_AUTHORITY_ARTIFACTS: &str = "session-portability-artifacts";
pub const E2_AUTHORITY_EVENTS: &str = "source-event-stream";

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct E2CategoryDigest {
    pub authority: String,
    pub digest: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct E2ScopedCategory {
    pub authority: String,
    pub capture_id: String,
    pub digest: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct E2Barrier {
    pub workspace_digest: String,
    pub provider_digest: String,
    pub events_digest: String,
    pub events_from: u64,
    pub events_to: u64,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct E2ManifestCategory {
    pub authority: String,
    pub digest: String,
    pub capture_id: String,
    pub barrier: E2Barrier,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct E2HostInvokeRequest {
    pub service: String,
    pub method: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct E2PolicyCategory {
    pub authority: String,
    pub digest: String,
    pub policy_version: u64,
    pub requested_host_invoke: Vec<E2HostInvokeRequest>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct E2SecretRefEntry {
    pub name: String,
    pub reference: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct E2SecretRefsCategory {
    pub authority: String,
    pub entries: Vec<E2SecretRefEntry>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct E2ArtifactEntry {
    pub logical_path: String,
    pub sha256: String,
    pub source: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct E2ArtifactsCategory {
    pub authority: String,
    pub entries: Vec<E2ArtifactEntry>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct E2ToolCallEvent {
    pub tool_call_id: String,
    pub tool_class: String,
    pub exit_status: Option<i32>,
    pub effect_confirmed: bool,
    pub retry_allowed: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct E2EventsCategory {
    pub authority: String,
    pub capture_id: String,
    pub digest: String,
    pub from_sequence: u64,
    pub to_sequence: u64,
    pub tool_call_segment: bool,
    pub tool_calls: Vec<E2ToolCallEvent>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct E2HandoffPackage {
    pub schema_version: u32,
    pub capture_id: String,
    pub manifest: E2ManifestCategory,
    pub task_state: E2CategoryDigest,
    pub provider_state: E2ScopedCategory,
    pub workspace: E2ScopedCategory,
    pub policy: E2PolicyCategory,
    pub secret_refs: Option<E2SecretRefsCategory>,
    pub artifacts: Option<E2ArtifactsCategory>,
    pub events: E2EventsCategory,
}

impl E2HandoffPackage {
    /// Local mirror of the E2 controller's strict validation, used before
    /// shipping bytes so packaging failures surface at the source.
    pub fn validate(&self) -> Result<()> {
        let fail = |message: String| Err(TransferError::E2(message));
        if self.schema_version != 1 {
            return fail(format!(
                "unsupported E2 schema version {}",
                self.schema_version
            ));
        }
        if !is_valid_capture_id(&self.capture_id) {
            return fail("E2 capture_id is not a valid E1 capture id".into());
        }
        for (category, authority, expected) in [
            ("manifest", self.manifest.authority.as_str(), E2_AUTHORITY_MANIFEST),
            ("task_state", self.task_state.authority.as_str(), E2_AUTHORITY_TASK_STATE),
            ("provider_state", self.provider_state.authority.as_str(), E2_AUTHORITY_PROVIDER_STATE),
            ("workspace", self.workspace.authority.as_str(), E2_AUTHORITY_WORKSPACE),
            ("policy", self.policy.authority.as_str(), E2_AUTHORITY_POLICY),
            ("events", self.events.authority.as_str(), E2_AUTHORITY_EVENTS),
        ] {
            if authority != expected {
                return fail(format!(
                    "E2 {category} authority {authority:?} != {expected:?}"
                ));
            }
        }
        if let Some(secret_refs) = &self.secret_refs {
            if secret_refs.authority != E2_AUTHORITY_SECRET_REFS {
                return fail("E2 secret_refs authority mismatch".into());
            }
        }
        if let Some(artifacts) = &self.artifacts {
            if artifacts.authority != E2_AUTHORITY_ARTIFACTS {
                return fail("E2 artifacts authority mismatch".into());
            }
        }
        for (category, digest) in [
            ("manifest", self.manifest.digest.as_str()),
            ("task_state", self.task_state.digest.as_str()),
            ("provider_state", self.provider_state.digest.as_str()),
            ("workspace", self.workspace.digest.as_str()),
            ("policy", self.policy.digest.as_str()),
            ("events", self.events.digest.as_str()),
            ("manifest.barrier.workspace", self.manifest.barrier.workspace_digest.as_str()),
            ("manifest.barrier.provider", self.manifest.barrier.provider_digest.as_str()),
            ("manifest.barrier.events", self.manifest.barrier.events_digest.as_str()),
        ] {
            if !is_valid_sha256(digest) {
                return fail(format!("E2 {category} digest {digest:?} is not a valid sha256"));
            }
        }
        if self.manifest.capture_id != self.capture_id
            || self.provider_state.capture_id != self.capture_id
            || self.workspace.capture_id != self.capture_id
            || self.events.capture_id != self.capture_id
        {
            return fail("E2 capture_id mismatch across categories".into());
        }
        let barrier = &self.manifest.barrier;
        if barrier.workspace_digest != self.workspace.digest
            || barrier.provider_digest != self.provider_state.digest
            || barrier.events_digest != self.events.digest
        {
            return fail("E2 barrier digests disagree with category digests".into());
        }
        if barrier.events_from != self.events.from_sequence
            || barrier.events_to != self.events.to_sequence
        {
            return fail("E2 barrier event range disagrees with events category".into());
        }
        if self.events.from_sequence >= self.events.to_sequence {
            return fail(format!(
                "E2 event interval [{}, {}) is empty or inverted",
                self.events.from_sequence, self.events.to_sequence
            ));
        }
        if !self.events.tool_call_segment {
            return fail("E2 events must declare tool_call_segment=true".into());
        }
        for call in &self.events.tool_calls {
            if !is_valid_wire_id(&call.tool_call_id) {
                return fail(format!(
                    "E2 tool_call_id {:?} is not a valid wire id",
                    call.tool_call_id
                ));
            }
            if !is_valid_wire_id(&call.tool_class) {
                return fail(format!(
                    "E2 tool_class {:?} is not a valid wire id",
                    call.tool_class
                ));
            }
        }
        if !self.policy.requested_host_invoke.is_empty() {
            return fail(
                "E2 policy requests host.invoke, which is gated until the registry opens it".into(),
            );
        }
        for secret in self
            .secret_refs
            .iter()
            .flat_map(|category| category.entries.iter())
        {
            if secret.name.is_empty()
                || secret.name.len() > 128
                || secret.reference.is_empty()
                || secret.reference.len() > 1024
            {
                return fail("E2 secret reference entry is malformed".into());
            }
        }
        for artifact in self
            .artifacts
            .iter()
            .flat_map(|category| category.entries.iter())
        {
            if artifact.logical_path.is_empty()
                || artifact.logical_path.starts_with('/')
                || artifact.logical_path
                    .split('/')
                    .any(|part| part == ".." || part.is_empty())
            {
                return fail(format!(
                    "E2 artifact logical_path {:?} must be relative without '..'",
                    artifact.logical_path
                ));
            }
            if !is_valid_sha256(&artifact.sha256) {
                return fail(format!(
                    "E2 artifact sha256 {:?} is not valid",
                    artifact.sha256
                ));
            }
        }
        Ok(())
    }

    /// True when any tool call has `effect_confirmed=false`, matching the
    /// Controller's `NeedsReview` decision.
    pub fn needs_review(&self) -> bool {
        self.events
            .tool_calls
            .iter()
            .any(|call| !call.effect_confirmed)
    }
}

/// Builds an E2 package from a sealed E1 manifest + the exact event segment
/// captured under the same barrier.
#[derive(Clone, Debug)]
pub struct E2PackageBuilder {
    pub manifest: PackageManifest,
    pub events: EventsSegment,
    pub policy_version: u64,
    pub secret_refs: Option<Vec<SecretRef>>,
    pub artifacts: Option<Vec<ArtifactEntry>>,
}

impl E2PackageBuilder {
    pub fn from_e1(
        manifest: PackageManifest,
        events: EventsSegment,
        policy_version: u64,
        secret_refs: Option<Vec<SecretRef>>,
        artifacts: Option<Vec<ArtifactEntry>>,
    ) -> Result<Self> {
        Ok(Self {
            manifest,
            events,
            policy_version,
            secret_refs,
            artifacts,
        })
    }

    fn find_category(manifest: &PackageManifest, category: PackageCategory) -> Result<&CategoryRecord> {
        manifest
            .categories
            .iter()
            .find(|record| record.category == category)
            .ok_or_else(|| {
                TransferError::E2(format!(
                    "E1 manifest has no {} category record",
                    category.as_str()
                ))
            })
    }

    pub fn build(&self) -> Result<E2HandoffPackage> {
        let manifest = &self.manifest;
        if self.events.explicit_empty
            || self.events.events.is_empty()
            || self.events.coverage.from >= self.events.coverage.to
        {
            return Err(TransferError::E2(
                "E2 requires a non-empty closed event interval; explicit-empty segments are rejected"
                    .into(),
            ));
        }
        let barrier = &manifest.barrier;
        if self.events.coverage.from != barrier.events.coverage.from
            || self.events.coverage.to != barrier.events.coverage.to
        {
            return Err(TransferError::E2(
                "event segment coverage disagrees with sealed barrier coverage".into(),
            ));
        }
        let capture_id = manifest.barrier.capture_id.clone();
        if !is_valid_capture_id(&capture_id) {
            return Err(TransferError::E2(
                "E1 barrier capture_id is not valid".into(),
            ));
        }
        let task_state = Self::find_category(manifest, PackageCategory::TaskState)?;
        let provider_state = Self::find_category(manifest, PackageCategory::ProviderState)?;
        let workspace = Self::find_category(manifest, PackageCategory::Workspace)?;
        let policy = Self::find_category(manifest, PackageCategory::Policy)?;
        let events_category = Self::find_category(manifest, PackageCategory::Events)?;
        if barrier.events.content_sha256 != events_category.digest
            || barrier.provider_state.content_sha256 != provider_state.digest
            || barrier.workspace.content_sha256 != workspace.digest
        {
            return Err(TransferError::E2(
                "E1 barriers disagree with category digests".into(),
            ));
        }
        let mut tool_calls = Vec::new();
        for event in &self.events.events {
            if event.kind == "tool_call" {
                tool_calls.push(tool_call_from_event(event)?);
            }
        }
        let package = E2HandoffPackage {
            schema_version: 1,
            capture_id: capture_id.clone(),
            manifest: E2ManifestCategory {
                authority: E2_AUTHORITY_MANIFEST.into(),
                digest: manifest.digest(),
                capture_id: capture_id.clone(),
                barrier: E2Barrier {
                    workspace_digest: workspace.digest.clone(),
                    provider_digest: provider_state.digest.clone(),
                    events_digest: events_category.digest.clone(),
                    events_from: barrier.events.coverage.from,
                    events_to: barrier.events.coverage.to,
                },
            },
            task_state: E2CategoryDigest {
                authority: E2_AUTHORITY_TASK_STATE.into(),
                digest: task_state.digest.clone(),
            },
            provider_state: E2ScopedCategory {
                authority: E2_AUTHORITY_PROVIDER_STATE.into(),
                capture_id: capture_id.clone(),
                digest: provider_state.digest.clone(),
            },
            workspace: E2ScopedCategory {
                authority: E2_AUTHORITY_WORKSPACE.into(),
                capture_id: capture_id.clone(),
                digest: workspace.digest.clone(),
            },
            policy: E2PolicyCategory {
                authority: E2_AUTHORITY_POLICY.into(),
                digest: policy.digest.clone(),
                policy_version: self.policy_version,
                requested_host_invoke: Vec::new(),
            },
            secret_refs: self.secret_refs.as_ref().map(|refs| E2SecretRefsCategory {
                authority: E2_AUTHORITY_SECRET_REFS.into(),
                entries: refs
                    .iter()
                    .map(|secret| E2SecretRefEntry {
                        name: secret.name.clone(),
                        reference: secret.provider.clone(),
                    })
                    .collect(),
            }),
            artifacts: self.artifacts.as_ref().map(|entries| E2ArtifactsCategory {
                authority: E2_AUTHORITY_ARTIFACTS.into(),
                entries: entries
                    .iter()
                    .map(|artifact| E2ArtifactEntry {
                        logical_path: artifact.logical_path.clone(),
                        sha256: artifact.sha256.clone(),
                        source: artifact.source.clone(),
                    })
                    .collect(),
            }),
            events: E2EventsCategory {
                authority: E2_AUTHORITY_EVENTS.into(),
                capture_id,
                digest: events_category.digest.clone(),
                from_sequence: self.events.coverage.from,
                to_sequence: self.events.coverage.to,
                tool_call_segment: true,
                tool_calls,
            },
        };
        package.validate()?;
        Ok(package)
    }

    pub fn to_bytes(&self) -> Result<Vec<u8>> {
        let package = self.build()?;
        serde_json::to_vec(&package)
            .map_err(|error| TransferError::E2(format!("serialize E2 package: {error}")))
    }
}

fn tool_call_from_event(event: &EventRecord) -> Result<E2ToolCallEvent> {
    let tool_call_id = event.tool_call_id.clone().ok_or_else(|| {
        TransferError::E2(format!("tool_call event {} lacks tool_call_id", event.seq))
    })?;
    let tool_class = event.tool_class.clone().ok_or_else(|| {
        TransferError::E2(format!("tool_call event {} lacks tool_class", event.seq))
    })?;
    let exit_text = event.exit_status.as_deref().ok_or_else(|| {
        TransferError::E2(format!("tool_call event {} lacks exit_status", event.seq))
    })?;
    let exit_status = exit_status_to_wire(exit_text)?;
    let effect_confirmed = event.effect_confirmed.ok_or_else(|| {
        TransferError::E2(format!(
            "tool_call event {} lacks effect_confirmed",
            event.seq
        ))
    })?;
    let retry_allowed = event.retry_allowed.ok_or_else(|| {
        TransferError::E2(format!(
            "tool_call event {} lacks retry_allowed",
            event.seq
        ))
    })?;
    Ok(E2ToolCallEvent {
        tool_call_id,
        tool_class,
        exit_status,
        effect_confirmed,
        retry_allowed,
    })
}

#[derive(Clone, Debug)]
pub struct PackRequest {
    pub task_id: String,
    pub execution_id: String,
    pub migration_id: String,
    pub source_platform: String,
    pub image_digest: String,
    pub agent_id: String,
    pub agent_version: String,
    pub workspace_root: PathBuf,
    pub turns: Vec<crate::events::TranscriptTurn>,
    pub provider_state_meta: ProviderStateMeta,
    pub provider_checkpoint: Vec<u8>,
    pub task_state: TaskState,
    pub policy: TaskPolicy,
    pub secret_refs: Option<Vec<SecretRef>>,
    pub artifacts: Option<Vec<ArtifactEntry>>,
    pub policy_version: u64,
    pub dest_dir: PathBuf,
    pub limits: ValidationLimits,
    /// Optional externally issued capture id (used to resume a barrier rather
    /// than minting a fresh label for already captured data).
    pub capture_id: Option<String>,
}

impl PackRequest {
    pub fn validate(&self) -> Result<()> {
        for (name, value) in [
            ("task_id", self.task_id.as_str()),
            ("execution_id", self.execution_id.as_str()),
            ("migration_id", self.migration_id.as_str()),
            ("source_platform", self.source_platform.as_str()),
            ("agent_id", self.agent_id.as_str()),
            ("agent_version", self.agent_version.as_str()),
        ] {
            if value.trim().is_empty() {
                return Err(TransferError::InvalidInput(format!(
                    "{name} must be non-empty"
                )));
            }
        }
        if !is_valid_wire_id(&self.task_id)
            || !is_valid_wire_id(&self.execution_id)
            || !is_valid_wire_id(&self.migration_id)
        {
            return Err(TransferError::InvalidInput(
                "task_id, execution_id and migration_id must be valid wire ids".into(),
            ));
        }
        if !is_valid_sha256(&self.image_digest) {
            return Err(TransferError::InvalidInput(format!(
                "image_digest {:?} must be a pinned sha256",
                self.image_digest
            )));
        }
        if self.policy_version == 0 {
            return Err(TransferError::InvalidInput(
                "policy_version must be non-zero".into(),
            ));
        }
        let root = std::fs::symlink_metadata(&self.workspace_root).map_err(|error| {
            TransferError::InvalidInput(format!(
                "workspace_root {} unavailable: {error}",
                self.workspace_root.display()
            ))
        })?;
        if root.file_type().is_symlink() || !root.is_dir() {
            return Err(TransferError::InvalidInput(format!(
                "workspace_root {} must be a real directory",
                self.workspace_root.display()
            )));
        }
        Ok(())
    }

    pub fn archive_path(&self) -> PathBuf {
        self.dest_dir.join(format!("{}.ebhoff", self.migration_id))
    }

    pub fn e2_package_path(&self) -> PathBuf {
        self.dest_dir
            .join(format!("{}.e2package.json", self.migration_id))
    }
}

#[derive(Clone, Debug)]
pub struct PackedTransfer {
    pub capture_id: String,
    pub archive_path: PathBuf,
    pub archive_size: u64,
    pub archive_sha256: String,
    pub manifest_digest: String,
    pub e2_package_path: PathBuf,
    pub e2_package_sha256: String,
    pub e2_package_size: u64,
    pub e1_manifest: PackageManifest,
    pub e2_package: E2HandoffPackage,
    pub events: EventsSegment,
}

/// Run the full E1 barrier + package write + verification, then emit and
/// validate the E2 package JSON next to it.
pub fn pack_task(request: &PackRequest) -> Result<PackedTransfer> {
    request.validate()?;
    if is_within(&request.dest_dir, &request.workspace_root)? {
        return Err(TransferError::InvalidInput(
            "package destination must not be inside the workspace snapshot root".into(),
        ));
    }
    ensure_private_dir(&request.dest_dir)?;
    let archive_path = request.archive_path();
    let e2_path = request.e2_package_path();
    if archive_path.exists() || e2_path.exists() {
        return Err(TransferError::Package(format!(
            "package destination already exists: {} / {}",
            archive_path.display(),
            e2_path.display()
        )));
    }
    let events = task_events_segment(&request.turns)?;
    validate_provider_state_meta(
        &request.provider_state_meta,
        events.coverage.to,
    )
    .map_err(|error| TransferError::Barrier(error.to_string()))?;
    let capture_id = match &request.capture_id {
        Some(text) => CaptureId::parse(text.clone())
            .map_err(|error| TransferError::Barrier(format!("invalid capture_id: {error}")))?,
        None => CaptureIdIssuer::issue()
            .map_err(|error| TransferError::Barrier(format!("issue capture_id: {error}")))?,
    };
    let mut session = BarrierSession::begin(capture_id, request.limits);
    session
        .capture_events(events.clone())
        .map_err(|error| TransferError::Barrier(format!("capture events: {error}")))?;
    session
        .capture_provider_state(
            request.provider_state_meta.clone(),
            request.provider_checkpoint.clone(),
        )
        .map_err(|error| TransferError::Barrier(format!("capture provider state: {error}")))?;
    session
        .capture_workspace(&request.workspace_root, Vec::new())
        .map_err(|error| TransferError::Barrier(format!("capture workspace: {error}")))?;
    let sealed = session
        .seal()
        .map_err(|error| TransferError::Barrier(format!("seal barrier: {error}")))?;
    let identity = PackageIdentity {
        task_id: request.task_id.clone(),
        execution_id: request.execution_id.clone(),
        migration_id: request.migration_id.clone(),
        source_platform: request.source_platform.clone(),
        image_digest: request.image_digest.clone(),
        agent_id: request.agent_id.clone(),
        agent_version: request.agent_version.clone(),
    };
    let inputs = PackageInputs {
        task_state: request.task_state.clone(),
        policy: request.policy.clone(),
        secret_refs: request.secret_refs.clone(),
        artifacts: request.artifacts.clone(),
    };
    let packaged = write_package(
        &archive_path,
        identity,
        &sealed,
        &inputs,
        request.limits,
    )
    .map_err(|error| TransferError::Package(error.to_string()))?;

    let result = (|| -> Result<PackedTransfer> {
        let file = std::fs::File::open(&archive_path).map_err(|error| {
            TransferError::Package(format!(
                "cannot reopen archive {}: {error}",
                archive_path.display()
            ))
        })?;
        let unpacked = verify_package(file, request.limits)
            .map_err(|error| TransferError::Package(format!("verify archive: {error}")))?;
        if unpacked.manifest_digest != packaged.manifest_digest {
            return Err(TransferError::Package(format!(
                "verified manifest digest {} != written {}",
                unpacked.manifest_digest, packaged.manifest_digest
            )));
        }
        if unpacked.manifest != packaged.manifest {
            return Err(TransferError::Package(
                "verified manifest differs from written manifest".into(),
            ));
        }
        let (archive_size, archive_sha256) = sha256_file(&archive_path)?;
        if archive_size != packaged.archive_bytes {
            return Err(TransferError::Package(format!(
                "archive size {} != packaged size {}",
                archive_size, packaged.archive_bytes
            )));
        }
        let builder = E2PackageBuilder {
            manifest: unpacked.manifest.clone(),
            events: events.clone(),
            policy_version: request.policy_version,
            secret_refs: request.secret_refs.clone(),
            artifacts: request.artifacts.clone(),
        };
        let e2_bytes = builder.to_bytes()?;
        let e2_package = builder.build()?;
        let e2_package_sha256 = sha256_bytes(&e2_bytes);
        write_private_new(&e2_path, &e2_bytes)?;
        let (_, e2_disk_sha) = sha256_file(&e2_path)?;
        if e2_disk_sha != e2_package_sha256 {
            return Err(TransferError::E2(
                "E2 package on-disk digest does not match written bytes".into(),
            ));
        }
        Ok(PackedTransfer {
            capture_id: unpacked.manifest.barrier.capture_id.clone(),
            archive_path: archive_path.clone(),
            archive_size,
            archive_sha256,
            manifest_digest: unpacked.manifest_digest.clone(),
            e2_package_path: e2_path.clone(),
            e2_package_sha256,
            e2_package_size: e2_bytes.len() as u64,
            e1_manifest: unpacked.manifest,
            e2_package,
            events: events.clone(),
        })
    })();

    if result.is_err() {
        let _ = std::fs::remove_file(&archive_path);
        let _ = std::fs::remove_file(&e2_path);
    }
    result
}

pub(crate) fn ensure_private_dir(dir: &Path) -> Result<()> {
    match std::fs::symlink_metadata(dir) {
        Ok(metadata) => {
            if metadata.file_type().is_symlink() || !metadata.is_dir() {
                return Err(TransferError::InvalidInput(format!(
                    "{} must be a real directory",
                    dir.display()
                )));
            }
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                if metadata.permissions().mode() & 0o077 != 0 {
                    std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700))
                        .map_err(|error| {
                            TransferError::Io(format!(
                                "cannot restrict {} to 0700: {error}",
                                dir.display()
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
            builder.create(dir).map_err(|error| {
                TransferError::Io(format!(
                    "cannot create directory {}: {error}",
                    dir.display()
                ))
            })
        }
        Err(error) => Err(TransferError::Io(format!(
            "cannot inspect directory {}: {error}",
            dir.display()
        ))),
    }
}

pub(crate) fn is_within(candidate: &Path, ancestor: &Path) -> Result<bool> {
    let candidate = resolve_existing_ancestor(candidate)?;
    let ancestor = std::fs::canonicalize(ancestor).map_err(|error| {
        TransferError::Io(format!(
            "cannot resolve workspace root {}: {error}",
            ancestor.display()
        ))
    })?;
    Ok(candidate.starts_with(&ancestor))
}

/// Resolve the longest existing ancestor so a not-yet-created destination can
/// still be compared against the workspace root.
pub(crate) fn resolve_existing_ancestor(path: &Path) -> Result<PathBuf> {
    let mut current = path.to_path_buf();
    let mut tail: Vec<std::ffi::OsString> = Vec::new();
    loop {
        if let Ok(canonical) = std::fs::canonicalize(&current) {
            let mut resolved = canonical;
            for component in tail.iter().rev() {
                resolved.push(component);
            }
            return Ok(resolved);
        }
        match current.file_name() {
            Some(name) => {
                tail.push(name.to_os_string());
                if !current.pop() {
                    return Ok(path.to_path_buf());
                }
            }
            None => return Ok(path.to_path_buf()),
        }
    }
}

/// Exclusive private file write with fsync; fails if the destination exists.
pub(crate) fn write_private_new(path: &Path, bytes: &[u8]) -> Result<()> {
    let parent = path.parent().unwrap_or_else(|| Path::new("."));
    let name = path
        .file_name()
        .and_then(|name| name.to_str())
        .ok_or_else(|| TransferError::InvalidInput(format!("bad file path {}", path.display())))?;
    let temp_path = parent.join(format!(".{name}.tmp-{}", random_hex(12)?));
    let write_result = (|| -> Result<()> {
        let mut options = OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let mut file = options.open(&temp_path).map_err(|error| {
            TransferError::Io(format!("cannot create {}: {error}", temp_path.display()))
        })?;
        file.write_all(bytes).map_err(|error| {
            TransferError::Io(format!("cannot write {}: {error}", temp_path.display()))
        })?;
        file.sync_all().map_err(|error| {
            TransferError::Io(format!("cannot sync {}: {error}", temp_path.display()))
        })?;
        std::fs::hard_link(&temp_path, path).map_err(|error| {
            TransferError::Io(format!("cannot publish {}: {error}", path.display()))
        })?;
        if let Ok(dir) = std::fs::File::open(parent) {
            let _ = dir.sync_all();
        }
        Ok(())
    })();
    let _ = std::fs::remove_file(&temp_path);
    write_result
}
