//! Journaled one-click transfer orchestration:
//! quiesce -> pack -> fence (durable marker + O_RDONLY source handle) ->
//! Controller upload/validate/source-release/commit -> confirmation.
//!
//! The journal and the durable fence marker make duplicate clicks and
//! restarts idempotent against the same work directory: files are re-verified
//! by digest, the fence marker is never overwritten, and Controller state is
//! reconciled through authoritative GET before any mutation is retried.

use crate::bundle::{ensure_private_dir, is_within, pack_task, PackRequest};
use crate::client::{
    view_phase, ControllerClient, ControllerConfig, ReadyCredential, TransferConfirmation,
    TransferIdentity,
};
use crate::events::{task_events_segment, TranscriptTurn};
use crate::evidence::{FreezeWindowEvidence, QuiescenceEvidence};
use crate::fence::{
    FenceMarker, FenceStore, ReadOnlySourceHandle, FENCE_SCHEMA_VERSION, FENCE_STATE,
};
use crate::gate::{assert_no_manual_steps, FlowPlan, FlowStep, TransferStage};
use crate::{now_unix_ms, sha256_bytes, Result, TransferError};
use eb_handoff::{
    verify_package, ArtifactEntry, ProviderStateMeta, SecretRef, TaskPolicy, TaskState,
    ValidationLimits,
};
use serde::{Deserialize, Serialize};
use std::collections::HashSet;
use std::fs::{File, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};

pub const JOURNAL_SCHEMA_VERSION: u32 = 1;

pub trait QuiesceSource {
    /// Enter the held source freeze before quiescence starts. The window stays
    /// active until [`Self::end_held_freeze`], blocking new turns, child spawns
    /// and host state writes while the workspace is packaged and fenced.
    fn begin_held_freeze(&mut self, workspace_root: &Path) -> Result<FreezeWindowEvidence>;
    /// Stop the source while the held freeze is active and gather evidence with
    /// zero in-flight turns, a completed flush, verified stopped process trees,
    /// no external writers and the held-freeze window evidence.
    fn quiesce(&mut self, workspace_root: &Path) -> Result<QuiescenceEvidence>;
    /// Recheck the held freeze, workspace tree digest, external writers and
    /// persisted state inside the pre-commit critical section.
    fn verify_held_freeze(
        &mut self,
        workspace_root: &Path,
        evidence: &QuiescenceEvidence,
    ) -> Result<()>;
    /// Release the held freeze on every outcome (success or failure).
    fn end_held_freeze(&mut self, workspace_root: &Path);
    /// Visible transcript turns from which real handoff events are derived.
    fn transcript(&self) -> Result<Vec<TranscriptTurn>>;
    /// Provider state checkpoint aligned to the covered event cursor.
    fn provider_state(&self, event_cursor: u64) -> Result<(ProviderStateMeta, Vec<u8>)>;
    fn task_state(&self) -> Result<TaskState>;
    fn policy(&self) -> Result<TaskPolicy>;
    fn secret_refs(&self) -> Option<Vec<SecretRef>> {
        None
    }
    fn artifacts(&self) -> Option<Vec<ArtifactEntry>> {
        None
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TransferSettings {
    pub task_id: String,
    pub execution_id: String,
    pub migration_id: String,
    pub source_platform: String,
    pub image_digest: String,
    pub agent_id: String,
    pub agent_version: String,
    pub source_runner_id: String,
    pub source_attempt_id: String,
    pub source_epoch: u64,
    pub target_runner_id: String,
    pub target_attempt_id: String,
    pub platform_instance_id: String,
    pub policy_version: u64,
    pub workspace_root: String,
    pub work_dir: String,
    pub controller_url: String,
    pub auth_token: Option<String>,
    pub target_pairing_token: Option<String>,
    pub controller_timeout_ms: u64,
}

impl TransferSettings {
    pub fn validate(&self) -> Result<()> {
        self.identity()?.validate()?;
        for (name, value) in [
            ("source_platform", self.source_platform.as_str()),
            ("agent_id", self.agent_id.as_str()),
            ("agent_version", self.agent_version.as_str()),
            ("workspace_root", self.workspace_root.as_str()),
            ("work_dir", self.work_dir.as_str()),
            ("controller_url", self.controller_url.as_str()),
        ] {
            if value.trim().is_empty() {
                return Err(TransferError::InvalidInput(format!(
                    "{name} must be non-empty"
                )));
            }
        }
        if !crate::is_valid_sha256(&self.image_digest) {
            return Err(TransferError::InvalidInput(
                "image_digest must be a pinned sha256".into(),
            ));
        }
        if self.controller_timeout_ms == 0 {
            return Err(TransferError::InvalidInput(
                "controller_timeout_ms must be > 0".into(),
            ));
        }
        let Some(pairing) = self.target_pairing_token.as_deref() else {
            return Err(TransferError::InvalidInput(
                "target_pairing_token is required so the target runner can confirm Resumed".into(),
            ));
        };
        if pairing.trim().is_empty() || pairing.contains('\r') || pairing.contains('\n') {
            return Err(TransferError::InvalidInput(
                "target_pairing_token must be non-empty without CR/LF".into(),
            ));
        }
        let workspace = Path::new(&self.workspace_root);
        let metadata = std::fs::symlink_metadata(workspace).map_err(|error| {
            TransferError::InvalidInput(format!(
                "workspace_root {} unavailable: {error}",
                workspace.display()
            ))
        })?;
        if metadata.file_type().is_symlink() || !metadata.is_dir() {
            return Err(TransferError::InvalidInput(format!(
                "workspace_root {} must be a real directory",
                workspace.display()
            )));
        }
        let work_dir = Path::new(&self.work_dir);
        if is_within(work_dir, workspace)? {
            return Err(TransferError::InvalidInput(
                "work_dir must be outside the workspace snapshot root".into(),
            ));
        }
        Ok(())
    }

    pub fn identity(&self) -> Result<TransferIdentity> {
        Ok(TransferIdentity {
            task_id: self.task_id.clone(),
            execution_id: self.execution_id.clone(),
            migration_id: self.migration_id.clone(),
            source_runner_id: self.source_runner_id.clone(),
            source_attempt_id: self.source_attempt_id.clone(),
            source_epoch: self.source_epoch,
            target_runner_id: self.target_runner_id.clone(),
            target_attempt_id: self.target_attempt_id.clone(),
            platform_instance_id: self.platform_instance_id.clone(),
            image_digest: self.image_digest.clone(),
            policy_version: self.policy_version,
        })
    }

    pub fn controller_config(&self) -> ControllerConfig {
        ControllerConfig {
            base_url: self.controller_url.clone(),
            auth_token: self.auth_token.clone(),
            target_pairing_token: self.target_pairing_token.clone(),
            timeout_ms: self.controller_timeout_ms,
        }
    }

    pub fn work_path(&self) -> &Path {
        Path::new(&self.work_dir)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum JournalStage {
    Started,
    Quiesced,
    Packed,
    Fenced,
    Uploaded,
    Credentialed,
    SourceReleased,
    Confirmed,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TransferJournal {
    pub schema_version: u32,
    pub task_id: String,
    pub execution_id: String,
    pub migration_id: String,
    pub stage: JournalStage,
    pub capture_id: Option<String>,
    pub evidence_path: Option<String>,
    pub stop_proof_digest: Option<String>,
    pub archive_path: Option<String>,
    pub archive_sha256: Option<String>,
    pub archive_size: Option<u64>,
    pub manifest_digest: Option<String>,
    pub e2_package_path: Option<String>,
    pub e2_package_sha256: Option<String>,
    pub e2_package_size: Option<u64>,
    pub fence_path: Option<String>,
    pub fence_marker_digest: Option<String>,
    pub upload_id: Option<String>,
    pub ready_credential: Option<ReadyCredential>,
    pub confirmation: Option<TransferConfirmation>,
    pub last_error: Option<String>,
    pub updated_at_unix_ms: u64,
}

impl TransferJournal {
    fn new(settings: &TransferSettings) -> Self {
        Self {
            schema_version: JOURNAL_SCHEMA_VERSION,
            task_id: settings.task_id.clone(),
            execution_id: settings.execution_id.clone(),
            migration_id: settings.migration_id.clone(),
            stage: JournalStage::Started,
            capture_id: None,
            evidence_path: None,
            stop_proof_digest: None,
            archive_path: None,
            archive_sha256: None,
            archive_size: None,
            manifest_digest: None,
            e2_package_path: None,
            e2_package_sha256: None,
            e2_package_size: None,
            fence_path: None,
            fence_marker_digest: None,
            upload_id: None,
            ready_credential: None,
            confirmation: None,
            last_error: None,
            updated_at_unix_ms: now_unix_ms(),
        }
    }

    pub fn journal_path(work_dir: &Path, migration_id: &str) -> PathBuf {
        work_dir.join(format!("{migration_id}.transfer-journal.json"))
    }

    pub fn report_path(work_dir: &Path, migration_id: &str) -> PathBuf {
        work_dir.join(format!("{migration_id}.transfer-report.json"))
    }

    pub fn report_json_path(work_dir: &Path, migration_id: &str) -> PathBuf {
        work_dir.join(format!("{migration_id}.transfer-report-summary.json"))
    }

    pub fn load(path: &Path) -> Result<Option<Self>> {
        let bytes = match crate::secure_fs::read_regular_nofollow(
            path,
            16 * 1024 * 1024,
            "transfer journal",
        ) {
            Ok(bytes) => bytes,
            Err(error) if error.is_not_found() => return Ok(None),
            Err(error)
                if matches!(
                    error,
                    crate::secure_fs::SecureReadError::Symlink(_)
                        | crate::secure_fs::SecureReadError::NotRegular(_)
                ) =>
            {
                return Err(TransferError::InvalidInput(format!(
                    "journal {} must be a regular file: {error}",
                    path.display()
                )));
            }
            Err(error) => {
                return Err(TransferError::Io(format!(
                    "cannot read journal {}: {error}",
                    path.display()
                )));
            }
        };
        let journal: Self = serde_json::from_slice(&bytes).map_err(|error| {
            TransferError::InvalidInput(format!("cannot parse journal {}: {error}", path.display()))
        })?;
        journal.validate_shape()?;
        Ok(Some(journal))
    }

    pub fn validate_shape(&self) -> Result<()> {
        if self.schema_version != JOURNAL_SCHEMA_VERSION {
            return Err(TransferError::InvalidInput(format!(
                "unsupported journal schema {}",
                self.schema_version
            )));
        }
        for (name, value) in [
            ("task_id", self.task_id.as_str()),
            ("execution_id", self.execution_id.as_str()),
            ("migration_id", self.migration_id.as_str()),
        ] {
            if !crate::is_valid_wire_id(value) {
                return Err(TransferError::InvalidInput(format!(
                    "journal {name} is not a valid wire id"
                )));
            }
        }
        let stage = self.stage;
        let require_str = |value: &Option<String>, name: &str| -> Result<()> {
            if value.as_deref().is_none_or(str::is_empty) {
                return Err(TransferError::InvalidInput(format!(
                    "journal stage {:?} requires {name}",
                    stage
                )));
            }
            Ok(())
        };
        let require_u64 = |value: Option<u64>, name: &str| -> Result<()> {
            if value.unwrap_or(0) == 0 {
                return Err(TransferError::InvalidInput(format!(
                    "journal stage {:?} requires {name}",
                    stage
                )));
            }
            Ok(())
        };
        let require_sha = |value: &Option<String>, name: &str| -> Result<()> {
            if !value.as_deref().is_some_and(crate::is_valid_sha256) {
                return Err(TransferError::InvalidInput(format!(
                    "journal stage {:?} requires valid {name}",
                    stage
                )));
            }
            Ok(())
        };
        if stage >= JournalStage::Quiesced {
            require_str(&self.evidence_path, "evidence_path")?;
            require_sha(&self.stop_proof_digest, "stop_proof_digest")?;
        }
        if stage >= JournalStage::Packed {
            if !self
                .capture_id
                .as_deref()
                .is_some_and(eb_handoff::is_valid_capture_id)
            {
                return Err(TransferError::InvalidInput(
                    "journal Packed requires valid capture_id".into(),
                ));
            }
            require_str(&self.archive_path, "archive_path")?;
            require_sha(&self.archive_sha256, "archive_sha256")?;
            require_u64(self.archive_size, "archive_size")?;
            require_sha(&self.manifest_digest, "manifest_digest")?;
            require_str(&self.e2_package_path, "e2_package_path")?;
            require_sha(&self.e2_package_sha256, "e2_package_sha256")?;
            require_u64(self.e2_package_size, "e2_package_size")?;
        }
        if stage >= JournalStage::Fenced {
            require_str(&self.fence_path, "fence_path")?;
            require_sha(&self.fence_marker_digest, "fence_marker_digest")?;
        }
        if stage >= JournalStage::Credentialed {
            let Some(credential) = &self.ready_credential else {
                return Err(TransferError::InvalidInput(
                    "journal Credentialed requires ready_credential".into(),
                ));
            };
            if credential.migration_id != self.migration_id
                || credential.task_id != self.task_id
                || self.e2_package_sha256.as_deref() != Some(credential.manifest_digest.as_str())
            {
                return Err(TransferError::InvalidInput(
                    "journal ready_credential bindings disagree with journal".into(),
                ));
            }
        }
        if stage == JournalStage::Confirmed {
            let Some(confirmation) = &self.confirmation else {
                return Err(TransferError::InvalidInput(
                    "journal Confirmed requires confirmation".into(),
                ));
            };
            if confirmation.migration_id != self.migration_id
                || confirmation.task_id != self.task_id
                || confirmation.execution_id != self.execution_id
                || self.e2_package_sha256.as_deref() != Some(confirmation.manifest_digest.as_str())
                || confirmation.phase != "resumed"
                || confirmation.start_state != "confirmed"
                || confirmation.start_claimed_at_unix_ms == 0
                || confirmation.start_confirmed_at_unix_ms < confirmation.start_claimed_at_unix_ms
            {
                return Err(TransferError::InvalidInput(
                    "journal confirmation bindings or target-resumed evidence disagree with journal"
                        .into(),
                ));
            }
        }
        Ok(())
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TransferStageEvent {
    pub stage: TransferStage,
    pub detail: String,
    pub timestamp_unix_ms: u64,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TransferReport {
    pub schema_version: u32,
    pub task_id: String,
    pub execution_id: String,
    pub migration_id: String,
    pub completed: bool,
    pub capture_id: String,
    pub e1_manifest_digest: String,
    pub package_digest: String,
    pub stop_proof_digest: String,
    pub quiescence_evidence_path: String,
    pub journal_path: String,
    pub report_path: String,
    pub archive_path: String,
    pub archive_sha256: String,
    pub archive_size: u64,
    pub e2_package_path: String,
    pub e2_package_sha256: String,
    pub e2_package_size: u64,
    pub fence_path: String,
    pub fence_marker_digest: String,
    pub flow_plan: FlowPlan,
    pub gate_passed: bool,
    pub quiescence: QuiescenceEvidence,
    pub ready_credential: ReadyCredential,
    pub confirmation: TransferConfirmation,
    pub completed_at_unix_ms: u64,
}

static ACTIVE_TRANSFERS: OnceLock<Mutex<HashSet<String>>> = OnceLock::new();

struct TransferGuard {
    migration_id: String,
    _lock_file: Option<File>,
    _work_dir: PathBuf,
    _lock_path: PathBuf,
}

impl TransferGuard {
    fn acquire(work_dir: &Path, migration_id: &str) -> Result<Self> {
        let active = ACTIVE_TRANSFERS.get_or_init(|| Mutex::new(HashSet::new()));
        let scope = std::fs::canonicalize(work_dir).unwrap_or_else(|_| work_dir.to_path_buf());
        let key = format!("{}/{}", scope.display(), migration_id);
        {
            let mut set = active
                .lock()
                .map_err(|_| TransferError::Busy("transfer lock poisoned".into()))?;
            if !set.insert(key.clone()) {
                return Err(TransferError::Busy(format!(
                    "transfer {migration_id} is already running in this process"
                )));
            }
        }
        let lock_path = work_dir.join(format!("{migration_id}.lock"));
        let lock_result = (|| -> Result<File> {
            let mut options = OpenOptions::new();
            options.read(true).write(true).create(true);
            #[cfg(unix)]
            {
                use std::os::unix::fs::OpenOptionsExt;
                options.mode(0o600).custom_flags(libc::O_NOFOLLOW);
            }
            let file = options.open(&lock_path).map_err(|error| {
                TransferError::Io(format!(
                    "cannot open transfer lock {}: {error}",
                    lock_path.display()
                ))
            })?;
            #[cfg(unix)]
            {
                use std::os::unix::io::AsRawFd;
                let rc = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
                if rc != 0 {
                    let error = std::io::Error::last_os_error();
                    if error.kind() == std::io::ErrorKind::WouldBlock {
                        return Err(TransferError::Busy(format!(
                            "transfer {migration_id} is already running (lock {})",
                            lock_path.display()
                        )));
                    }
                    return Err(TransferError::Io(format!(
                        "cannot lock transfer {}: {error}",
                        lock_path.display()
                    )));
                }
            }
            Ok(file)
        })();
        match lock_result {
            Ok(file) => Ok(Self {
                migration_id: key,
                _lock_file: Some(file),
                _work_dir: work_dir.to_path_buf(),
                _lock_path: lock_path,
            }),
            Err(error) => {
                if let Ok(mut set) = active.lock() {
                    set.remove(&key);
                }
                Err(error)
            }
        }
    }
}

impl Drop for TransferGuard {
    fn drop(&mut self) {
        if let Ok(mut set) = ACTIVE_TRANSFERS
            .get_or_init(|| Mutex::new(HashSet::new()))
            .lock()
        {
            set.remove(&self.migration_id);
        }
        if let Some(file) = self._lock_file.take() {
            #[cfg(unix)]
            {
                use std::os::unix::io::AsRawFd;
                unsafe {
                    libc::flock(file.as_raw_fd(), libc::LOCK_UN);
                }
            }
            drop(file);
        }
    }
}

pub struct TransferOrchestrator {
    settings: TransferSettings,
    limits: ValidationLimits,
    client: ControllerClient,
}

impl TransferOrchestrator {
    pub fn new(settings: TransferSettings) -> Result<Self> {
        Self::with_limits(settings, ValidationLimits::default())
    }

    pub fn with_limits(settings: TransferSettings, limits: ValidationLimits) -> Result<Self> {
        settings.validate()?;
        ensure_private_dir(settings.work_path())?;
        let client = ControllerClient::new(settings.controller_config())?;
        Ok(Self {
            settings,
            limits,
            client,
        })
    }

    pub fn settings(&self) -> &TransferSettings {
        &self.settings
    }

    pub fn run<S: QuiesceSource>(
        &self,
        source: &mut S,
        on_event: &mut dyn FnMut(TransferStageEvent),
    ) -> Result<TransferReport> {
        let _guard =
            TransferGuard::acquire(self.settings.work_path(), &self.settings.migration_id)?;
        let journal_path = TransferJournal::journal_path(
            self.settings.work_path(),
            &self.settings.migration_id,
        );
        let mut journal = match TransferJournal::load(&journal_path)? {
            Some(existing) => {
                if existing.task_id != self.settings.task_id
                    || existing.execution_id != self.settings.execution_id
                    || existing.migration_id != self.settings.migration_id
                {
                    return Err(TransferError::InvalidInput(format!(
                        "journal {} belongs to a different task/execution/migration identity",
                        journal_path.display()
                    )));
                }
                existing
            }
            None => {
                let journal = TransferJournal::new(&self.settings);
                save_journal(&journal_path, &journal)?;
                journal
            }
        };
        let mut plan = FlowPlan {
            steps: vec![FlowStep::Trigger],
        };
        let result = self.run_inner(source, &mut journal, &journal_path, &mut plan, on_event);
        source.end_held_freeze(Path::new(&self.settings.workspace_root));
        match result {
            Ok(mut report) => {
                assert_no_manual_steps(&report.flow_plan)
                    .map_err(|error| TransferError::Gate(error.to_string()))?;
                report.gate_passed = true;
                Ok(report)
            }
            Err(error) => {
                journal.last_error = Some(error.to_string());
                journal.updated_at_unix_ms = now_unix_ms();
                let _ = save_journal(&journal_path, &journal);
                Err(error)
            }
        }
    }

    fn run_inner<S: QuiesceSource>(
        &self,
        source: &mut S,
        journal: &mut TransferJournal,
        journal_path: &Path,
        plan: &mut FlowPlan,
        on_event: &mut dyn FnMut(TransferStageEvent),
    ) -> Result<TransferReport> {
        let settings = &self.settings;
        let identity = settings.identity()?;
        let workspace = Path::new(&settings.workspace_root);
        let canonical_workspace = std::fs::canonicalize(workspace).map_err(|error| {
            TransferError::InvalidInput(format!(
                "cannot resolve workspace_root {}: {error}",
                workspace.display()
            ))
        })?;
        let freeze_window = source.begin_held_freeze(workspace)?;
        freeze_window.validate()?;

        // ---- Stage 1: Quiesce --------------------------------------
        push_stage(plan, on_event, TransferStage::Quiesce, "quiesce source")?;
        let (evidence, evidence_path, stop_proof_digest) = if journal.stage
            >= JournalStage::Quiesced
        {
            let path = journal
                .evidence_path
                .clone()
                .expect("validated journal has evidence_path");
            let evidence = load_evidence(Path::new(&path))?;
            if evidence.task_id != settings.task_id
                || evidence.migration_id != settings.migration_id
                || evidence.execution_id != settings.execution_id
            {
                return Err(TransferError::Evidence(
                    "persisted quiescence evidence identity mismatch".into(),
                ));
            }
            verify_workspace_match(&evidence, &canonical_workspace)?;
            evidence.freeze_window.validate()?;
            if evidence.freeze_window.workspace_tree_digest != freeze_window.workspace_tree_digest {
                return Err(TransferError::Evidence(
                    "persisted quiescence evidence workspace digest disagrees with the held freeze"
                        .into(),
                ));
            }
            let digest = evidence.stop_proof_digest()?;
            if journal.stop_proof_digest.as_deref() != Some(digest.as_str()) {
                return Err(TransferError::Evidence(
                    "persisted quiescence evidence digest disagrees with journal".into(),
                ));
            }
            (evidence, path, digest)
        } else {
            let evidence = source.quiesce(workspace)?;
            if evidence.task_id != settings.task_id
                || evidence.migration_id != settings.migration_id
                || evidence.execution_id != settings.execution_id
            {
                return Err(TransferError::Evidence(format!(
                    "quiescence evidence identity ({}, {}, {}) disagrees with settings ({}, {}, {})",
                    evidence.task_id,
                    evidence.migration_id,
                    evidence.execution_id,
                    settings.task_id,
                    settings.migration_id,
                    settings.execution_id
                )));
            }
            verify_workspace_match(&evidence, &canonical_workspace)?;
            if evidence.freeze_window != freeze_window {
                return Err(TransferError::Evidence(
                    "quiescence evidence held-freeze window disagrees with the active freeze"
                        .into(),
                ));
            }
            evidence.validate_against_disk()?;
            let digest = evidence.stop_proof_digest()?;
            let path = settings
                .work_path()
                .join(format!("{}.quiescence.json", settings.migration_id));
            let bytes = serde_json::to_vec_pretty(&evidence).map_err(|error| {
                TransferError::Evidence(format!("serialize quiescence evidence: {error}"))
            })?;
            write_private_replace(&path, &bytes)?;
            let loaded = load_evidence(&path)?;
            if loaded != evidence {
                return Err(TransferError::Evidence(
                    "persisted quiescence evidence does not round-trip".into(),
                ));
            }
            journal.evidence_path = Some(path.to_string_lossy().into_owned());
            journal.stop_proof_digest = Some(digest.clone());
            journal.stage = JournalStage::Quiesced;
            journal.last_error = None;
            journal.updated_at_unix_ms = now_unix_ms();
            save_journal(journal_path, journal)?;
            (evidence, path.to_string_lossy().into_owned(), digest)
        };
        let _ = evidence_path.clone();
        let evidence_path = journal
            .evidence_path
            .clone()
            .expect("journal Quiesced has evidence_path");
        let stop_proof_digest = stop_proof_digest.clone();
        // Re-verify evidence against disk on every resume path.
        evidence.validate_against_disk()?;

        // ---- Stage 2: Pack -----------------------------------------
        push_stage(plan, on_event, TransferStage::Pack, "pack handoff")?;
        let packed = if journal.stage >= JournalStage::Packed {
            verify_packed_artifacts(journal, settings, &self.limits)?
        } else {
            let turns = source.transcript()?;
            let events = task_events_segment(&turns)?;
            let cursor = events.coverage.to;
            let (meta, checkpoint) = source.provider_state(cursor)?;
            if meta.provider_event_cursor != cursor {
                return Err(TransferError::Barrier(format!(
                    "provider state cursor {} does not match event coverage {}",
                    meta.provider_event_cursor, cursor
                )));
            }
            eb_handoff::validate_provider_state_meta(&meta, cursor)
                .map_err(|error| TransferError::Barrier(error.to_string()))?;
            let task_state = source.task_state()?;
            let policy = source.policy()?;
            let secret_refs = source.secret_refs();
            let artifacts = source.artifacts();
            let request = PackRequest {
                task_id: settings.task_id.clone(),
                execution_id: settings.execution_id.clone(),
                migration_id: settings.migration_id.clone(),
                source_platform: settings.source_platform.clone(),
                image_digest: settings.image_digest.clone(),
                agent_id: settings.agent_id.clone(),
                agent_version: settings.agent_version.clone(),
                workspace_root: workspace.to_path_buf(),
                turns,
                provider_state_meta: meta,
                provider_checkpoint: checkpoint,
                task_state,
                policy,
                secret_refs,
                artifacts,
                policy_version: settings.policy_version,
                dest_dir: settings.work_path().join("package"),
                limits: self.limits,
                capture_id: None,
            };
            let packed = pack_task(&request)?;
            journal.capture_id = Some(packed.capture_id.clone());
            journal.archive_path = Some(packed.archive_path.to_string_lossy().into_owned());
            journal.archive_sha256 = Some(packed.archive_sha256.clone());
            journal.archive_size = Some(packed.archive_size);
            journal.manifest_digest = Some(packed.manifest_digest.clone());
            journal.e2_package_path = Some(packed.e2_package_path.to_string_lossy().into_owned());
            journal.e2_package_sha256 = Some(packed.e2_package_sha256.clone());
            journal.e2_package_size = Some(packed.e2_package_size);
            journal.stage = JournalStage::Packed;
            journal.last_error = None;
            journal.updated_at_unix_ms = now_unix_ms();
            save_journal(journal_path, journal)?;
            VerifiedPackage {
                capture_id: packed.capture_id,
                archive_path: packed.archive_path.to_string_lossy().into_owned(),
                archive_sha256: packed.archive_sha256,
                archive_size: packed.archive_size,
                manifest_digest: packed.manifest_digest,
                e2_package_path: packed.e2_package_path.to_string_lossy().into_owned(),
                e2_package_sha256: packed.e2_package_sha256,
                e2_package_size: packed.e2_package_size,
            }
        };
        let package_digest = packed.e2_package_sha256.clone();
        let package_bytes = crate::secure_fs::read_regular_nofollow(
            Path::new(&packed.e2_package_path),
            16 * 1024 * 1024,
            "E2 package",
        )
        .map_err(|error| {
            TransferError::Package(format!(
                "cannot read E2 package {} safely: {error}",
                packed.e2_package_path
            ))
        })?;
        if package_bytes.len() as u64 != packed.e2_package_size
            || sha256_bytes(&package_bytes) != package_digest
        {
            return Err(TransferError::Package(
                "E2 package bytes no longer match journal digest".into(),
            ));
        }

        // ---- Stage 3: Fence ----------------------------------------
        push_stage(plan, on_event, TransferStage::Fence, "fence source")?;
        let fence_store = FenceStore::new(settings.work_path().join("fence"));
        let marker = if journal.stage >= JournalStage::Fenced {
            let expected_path = fence_store.marker_path(&settings.migration_id)?;
            if journal.fence_path.as_deref() != Some(expected_path.to_string_lossy().as_ref()) {
                return Err(TransferError::Fence(
                    "journal fence_path does not match the work-dir fence store".into(),
                ));
            }
            let marker = fence_store.load(&settings.migration_id)?;
            verify_fence_marker(
                &marker,
                settings,
                journal,
                &canonical_workspace,
                &stop_proof_digest,
                &packed.capture_id,
                &packed.manifest_digest,
            )?;
            if journal.fence_marker_digest.as_deref() != Some(marker.marker_digest.as_str()) {
                return Err(TransferError::Fence(
                    "persisted fence marker digest disagrees with journal".into(),
                ));
            }
            marker
        } else {
            let handle = ReadOnlySourceHandle::open(workspace)?;
            handle.verify()?;
            handle.verify_path_same_object(workspace)?;
            let mut marker = FenceMarker {
                schema_version: FENCE_SCHEMA_VERSION,
                migration_id: settings.migration_id.clone(),
                task_id: settings.task_id.clone(),
                execution_id: settings.execution_id.clone(),
                capture_id: packed.capture_id.clone(),
                workspace_root: handle.evidence().path.clone(),
                source_runner_id: settings.source_runner_id.clone(),
                source_attempt_id: settings.source_attempt_id.clone(),
                source_epoch: settings.source_epoch,
                fenced_epoch: settings.source_epoch,
                state: FENCE_STATE.into(),
                stop_proof_digest: stop_proof_digest.clone(),
                package_manifest_digest: packed.manifest_digest.clone(),
                read_only_handle: handle.evidence().clone(),
                created_at_unix_ms: now_unix_ms(),
                marker_digest: String::new(),
            };
            marker.seal()?;
            let placed = fence_store.place(&marker)?;
            if placed != marker {
                return Err(TransferError::Fence(
                    "fence store returned a different marker than placed".into(),
                ));
            }
            let fence_path = fence_store.marker_path(&settings.migration_id)?;
            journal.fence_path = Some(fence_path.to_string_lossy().into_owned());
            journal.fence_marker_digest = Some(marker.marker_digest.clone());
            journal.stage = JournalStage::Fenced;
            journal.last_error = None;
            journal.updated_at_unix_ms = now_unix_ms();
            save_journal(journal_path, journal)?;
            drop(handle);
            marker
        };
        // Hold a read-only handle pinned to the marker's dev/ino for the whole
        // transfer window; the source root must still be the same object.
        let handle = ReadOnlySourceHandle::open(Path::new(&marker.workspace_root))?;
        handle.verify()?;
        handle.verify_path_same_object(Path::new(&marker.workspace_root))?;
        if handle.evidence().dev != marker.read_only_handle.dev
            || handle.evidence().ino != marker.read_only_handle.ino
        {
            return Err(TransferError::Fence(format!(
                "source root object changed since fence: marker dev/ino {}/{}, current {}/{}",
                marker.read_only_handle.dev,
                marker.read_only_handle.ino,
                handle.evidence().dev,
                handle.evidence().ino
            )));
        }

        // ---- Stage 4: Transfer -------------------------------------
        push_stage(plan, on_event, TransferStage::Transfer, "upload and validate package")?;
        let view = self.client.ensure_migration(&identity)?;
        let view_phase_str = view_phase(&view).unwrap_or("").to_string();
        if view_phase_str == "needs_review" {
            return Err(TransferError::E2(format!(
                "controller requires review: {}",
                view.get("needs_review_reason")
                    .and_then(serde_json::Value::as_str)
                    .unwrap_or("unspecified")
            )));
        }
        let mut ready_credential: Option<ReadyCredential> = journal.ready_credential.clone();
        if matches!(view_phase_str.as_str(), "committed" | "resumed") {
            // Already committed (duplicate click / resume after lost reply).
        } else if view_phase_str == "source_released" {
            if ready_credential.is_none() {
                return Err(TransferError::Protocol(
                    "migration is already source-released but the journal has no ready credential"
                        .into(),
                ));
            }
        } else if view_phase_str == "ready" {
            let outcome = self.client.validate(&settings.migration_id)?;
            if outcome.needs_review {
                return Err(TransferError::E2(format!(
                    "controller requires review: {}",
                    outcome.reason.unwrap_or_else(|| "unspecified".into())
                )));
            }
            let credential = outcome.ready_credential.ok_or_else(|| {
                TransferError::Protocol("validate succeeded without ready credential".into())
            })?;
            verify_credential(&credential, settings, &package_digest)?;
            ready_credential = Some(credential);
            journal.ready_credential = ready_credential.clone();
            journal.stage = journal.stage.max(JournalStage::Credentialed);
            journal.last_error = None;
            journal.updated_at_unix_ms = now_unix_ms();
            save_journal(journal_path, journal)?;
        } else if matches!(
            view_phase_str.as_str(),
            "preparing" | "quiescing" | "exporting"
        ) {
            if journal.stage < JournalStage::Credentialed {
                let upload_id = self.client.create_upload(
                    &settings.migration_id,
                    &package_digest,
                    package_bytes.len() as u64,
                )?;
                journal.upload_id = Some(upload_id.clone());
                journal.stage = journal.stage.max(JournalStage::Uploaded);
                journal.last_error = None;
                journal.updated_at_unix_ms = now_unix_ms();
                save_journal(journal_path, journal)?;
                self.client.upload_package(
                    &settings.migration_id,
                    &upload_id,
                    &package_bytes,
                )?;
                self.client
                    .complete_upload(&settings.migration_id, &upload_id)?;
                let outcome = self.client.validate(&settings.migration_id)?;
                if outcome.needs_review {
                    return Err(TransferError::E2(format!(
                        "controller requires review: {}",
                        outcome.reason.unwrap_or_else(|| "unspecified".into())
                    )));
                }
                let credential = outcome.ready_credential.ok_or_else(|| {
                    TransferError::Protocol("validate succeeded without ready credential".into())
                })?;
                verify_credential(&credential, settings, &package_digest)?;
                ready_credential = Some(credential);
                journal.ready_credential = ready_credential.clone();
                journal.stage = journal.stage.max(JournalStage::Credentialed);
                journal.last_error = None;
                journal.updated_at_unix_ms = now_unix_ms();
                save_journal(journal_path, journal)?;
                }
        } else if view_phase_str == "validating" {
            let outcome = self.client.validate(&settings.migration_id)?;
            if outcome.needs_review {
                return Err(TransferError::E2(format!(
                    "controller requires review: {}",
                    outcome.reason.unwrap_or_else(|| "unspecified".into())
                )));
            }
            let credential = outcome.ready_credential.ok_or_else(|| {
                TransferError::Protocol("validate succeeded without ready credential".into())
            })?;
            verify_credential(&credential, settings, &package_digest)?;
            ready_credential = Some(credential);
            journal.ready_credential = ready_credential.clone();
            journal.stage = journal.stage.max(JournalStage::Credentialed);
            journal.last_error = None;
            journal.updated_at_unix_ms = now_unix_ms();
            save_journal(journal_path, journal)?;
        } else {
            return Err(TransferError::Protocol(format!(
                "migration {} is in phase {view_phase_str:?}; cannot transfer",
                settings.migration_id
            )));
        }
        let ready_credential = ready_credential.ok_or_else(|| {
            TransferError::Protocol(
                "transfer reached source-release/commit without a ready credential".into(),
            )
        })?;
        verify_credential(&ready_credential, settings, &package_digest)?;

        // ---- Stage 5: ControllerConfirm ----------------------------
        push_stage(
            plan,
            on_event,
            TransferStage::ControllerConfirm,
            "source release, commit, target Resumed confirmation",
        )?;
        let current = self.client.get_migration(&settings.migration_id)?;
        let current_phase = view_phase(&current).unwrap_or("").to_string();
        let target_pairing = settings
            .target_pairing_token
            .as_deref()
            .ok_or_else(|| {
                TransferError::InvalidInput(
                    "target_pairing_token is required for Resumed acceptance".into(),
                )
            })?;
        let mut activation_registration = None;
        let mut target_epoch = None;
        if matches!(current_phase.as_str(), "committed" | "resumed") {
            // Authority already moved in an earlier attempt: re-run local
            // validation before activating/confirming, never after.
            verify_local_precommit(
                source,
                workspace,
                settings,
                &evidence,
                &handle,
                &marker,
                &fence_store,
                journal,
                &self.limits,
                &package_digest,
            )?;
            if current_phase == "committed" {
                activation_registration = Some(
                    self.client
                        .register_runner(&identity.target_runner_id, target_pairing)?,
                );
                target_epoch = current
                    .pointer("/commit/new_epoch")
                    .and_then(serde_json::Value::as_u64)
                    .or(Some(settings.source_epoch.checked_add(1).ok_or_else(|| {
                        TransferError::InvalidInput("source epoch overflow".into())
                    })?));
            }
        } else {
            if current_phase != "ready" && current_phase != "source_released" {
                return Err(TransferError::Protocol(format!(
                    "migration {} is in phase {current_phase:?} before source release",
                    settings.migration_id
                )));
            }
            // Pairing/credential preflight happens before any Controller
            // mutation: authority is never moved if target registration fails.
            let registration = self
                .client
                .register_runner(&identity.target_runner_id, target_pairing)?;
            verify_local_precommit(
                source,
                workspace,
                settings,
                &evidence,
                &handle,
                &marker,
                &fence_store,
                journal,
                &self.limits,
                &package_digest,
            )?;
            if current_phase == "ready" {
                self.client.source_release(
                    &identity,
                    &package_digest,
                    &stop_proof_digest,
                )?;
                journal.stage = journal.stage.max(JournalStage::SourceReleased);
                journal.last_error = None;
                journal.updated_at_unix_ms = now_unix_ms();
                save_journal(journal_path, journal)?;
            }
            // Pre-commit critical section: recheck held freeze, workspace tree,
            // marker, handle, evidence and package in one block immediately
            // before authority moves. Nothing local is validated after commit.
            verify_local_precommit(
                source,
                workspace,
                settings,
                &evidence,
                &handle,
                &marker,
                &fence_store,
                journal,
                &self.limits,
                &package_digest,
            )?;
            let committed = self.client.commit(&identity, &ready_credential)?;
            target_epoch = Some(
                committed
                    .pointer("/commit/new_epoch")
                    .and_then(serde_json::Value::as_u64)
                    .ok_or_else(|| {
                        TransferError::Protocol(
                            "committed migration view lacks commit.new_epoch".into(),
                        )
                    })?,
            );
            activation_registration = Some(registration);
            journal.stage = journal.stage.max(JournalStage::SourceReleased);
            journal.last_error = None;
            journal.updated_at_unix_ms = now_unix_ms();
            save_journal(journal_path, journal)?;
        }
        if current_phase != "resumed" {
            let registration = activation_registration.ok_or_else(|| {
                TransferError::Protocol("target activation lacks a runner registration".into())
            })?;
            let epoch = target_epoch.ok_or_else(|| {
                TransferError::Protocol("target activation lacks the committed epoch".into())
            })?;
            let claim = self.client.claim_start(
                &identity,
                epoch,
                &registration.runner_credential,
            )?;
            let ack = self.client.ack_start(
                &identity,
                epoch,
                &claim.intent_id,
                &registration.runner_credential,
            )?;
            if ack.phase != "resumed" {
                return Err(TransferError::Protocol(format!(
                    "target start ack left migration in phase {:?}, expected resumed",
                    ack.phase
                )));
            }
        }
        let confirmation =
            self.client
                .confirm(&identity, &package_digest, &stop_proof_digest)?;
        journal.confirmation = Some(confirmation.clone());
        journal.ready_credential = Some(ready_credential.clone());
        journal.stage = JournalStage::Confirmed;
        journal.last_error = None;
        journal.updated_at_unix_ms = now_unix_ms();
        save_journal(journal_path, journal)?;

        gate_check_plan(plan)?;
        let report_path = TransferJournal::report_path(
            settings.work_path(),
            &settings.migration_id,
        );
        let _ = TransferJournal::report_json_path(
            settings.work_path(),
            &settings.migration_id,
        );
        let report = TransferReport {
            schema_version: 1,
            task_id: settings.task_id.clone(),
            execution_id: settings.execution_id.clone(),
            migration_id: settings.migration_id.clone(),
            completed: true,
            capture_id: packed.capture_id.clone(),
            e1_manifest_digest: packed.manifest_digest.clone(),
            package_digest: package_digest.clone(),
            stop_proof_digest: stop_proof_digest.clone(),
            quiescence_evidence_path: evidence_path.clone(),
            journal_path: journal_path.to_string_lossy().into_owned(),
            report_path: report_path.to_string_lossy().into_owned(),
            archive_path: packed.archive_path.clone(),
            archive_sha256: packed.archive_sha256.clone(),
            archive_size: packed.archive_size,
            e2_package_path: packed.e2_package_path.clone(),
            e2_package_sha256: packed.e2_package_sha256.clone(),
            e2_package_size: packed.e2_package_size,
            fence_path: journal
                .fence_path
                .clone()
                .expect("journal Fenced has fence_path"),
            fence_marker_digest: marker.marker_digest.clone(),
            flow_plan: plan.clone(),
            gate_passed: true,
            quiescence: evidence,
            ready_credential,
            confirmation,
            completed_at_unix_ms: now_unix_ms(),
        };
        let report_bytes = serde_json::to_vec_pretty(&report)
            .map_err(|error| TransferError::Io(format!("serialize transfer report: {error}")))?;
        write_private_replace(&report_path, &report_bytes)?;
        Ok(report)
    }
}

#[allow(clippy::too_many_arguments)]
fn verify_local_precommit<S: QuiesceSource>(
    source: &mut S,
    workspace: &Path,
    settings: &TransferSettings,
    evidence: &QuiescenceEvidence,
    handle: &ReadOnlySourceHandle,
    marker: &FenceMarker,
    fence_store: &FenceStore,
    journal: &TransferJournal,
    limits: &ValidationLimits,
    package_digest: &str,
) -> Result<()> {
    handle.verify()?;
    handle.verify_path_same_object(Path::new(&marker.workspace_root))?;
    let current_marker = fence_store.load(&settings.migration_id)?;
    if current_marker != *marker {
        return Err(TransferError::Fence(
            "fence marker changed while transfer was in flight".into(),
        ));
    }
    evidence.validate_against_disk()?;
    let repacked = verify_packed_artifacts(journal, settings, limits)?;
    if repacked.e2_package_sha256 != package_digest {
        return Err(TransferError::Package(
            "persisted E2 package digest changed before commit".into(),
        ));
    }
    source.verify_held_freeze(workspace, evidence)?;
    Ok(())
}

struct VerifiedPackage {
    capture_id: String,
    archive_path: String,
    archive_sha256: String,
    archive_size: u64,
    manifest_digest: String,
    e2_package_path: String,
    e2_package_sha256: String,
    e2_package_size: u64,
}

fn push_stage(
    plan: &mut FlowPlan,
    on_event: &mut dyn FnMut(TransferStageEvent),
    stage: TransferStage,
    detail: &str,
) -> Result<()> {
    plan.steps.push(FlowStep::automatic(stage));
    on_event(TransferStageEvent {
        stage,
        detail: detail.to_string(),
        timestamp_unix_ms: now_unix_ms(),
    });
    Ok(())
}

fn gate_check_plan(plan: &FlowPlan) -> Result<()> {
    assert_no_manual_steps(plan).map_err(|error| TransferError::Gate(error.to_string()))?;
    if plan.steps != FlowPlan::one_click_transfer().steps {
        return Err(TransferError::Gate(
            "executed flow plan is not the canonical one-click transfer plan".into(),
        ));
    }
    Ok(())
}

fn save_journal(path: &Path, journal: &TransferJournal) -> Result<()> {
    journal.validate_shape()?;
    let bytes = serde_json::to_vec_pretty(journal)
        .map_err(|error| TransferError::Io(format!("serialize journal: {error}")))?;
    write_private_replace(path, &bytes)
}

fn write_private_replace(path: &Path, bytes: &[u8]) -> Result<()> {
    let parent = path.parent().unwrap_or_else(|| Path::new("."));
    ensure_private_dir(parent)?;
    let name = path
        .file_name()
        .and_then(|name| name.to_str())
        .ok_or_else(|| TransferError::InvalidInput(format!("bad file path {}", path.display())))?;
    let temp_path = parent.join(format!(".{name}.tmp-{}", crate::random_hex(12)?));
    let result = (|| -> Result<()> {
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
        std::fs::rename(&temp_path, path).map_err(|error| {
            TransferError::Io(format!("cannot publish {}: {error}", path.display()))
        })?;
        if let Ok(dir) = File::open(parent) {
            let _ = dir.sync_all();
        }
        Ok(())
    })();
    if result.is_err() {
        let _ = std::fs::remove_file(&temp_path);
    }
    result
}

fn load_evidence(path: &Path) -> Result<QuiescenceEvidence> {
    let bytes = crate::secure_fs::read_regular_nofollow(path, 16 * 1024 * 1024, "quiescence evidence")
        .map_err(|error| {
            TransferError::Evidence(format!(
                "quiescence evidence {} cannot be loaded safely: {error}",
                path.display()
            ))
        })?;
    let evidence: QuiescenceEvidence = serde_json::from_slice(&bytes).map_err(|error| {
        TransferError::Evidence(format!(
            "cannot parse quiescence evidence {}: {error}",
            path.display()
        ))
    })?;
    evidence.validate()?;
    evidence.validate_against_disk()?;
    Ok(evidence)
}

fn verify_workspace_match(
    evidence: &QuiescenceEvidence,
    canonical_workspace: &Path,
) -> Result<()> {
    let evidence_root = std::fs::canonicalize(&evidence.workspace_root).map_err(|error| {
        TransferError::Evidence(format!(
            "evidence workspace_root {} cannot be resolved: {error}",
            evidence.workspace_root
        ))
    })?;
    if evidence_root != canonical_workspace {
        return Err(TransferError::Evidence(format!(
            "evidence workspace_root {} does not match transfer workspace {}",
            evidence_root.display(),
            canonical_workspace.display()
        )));
    }
    Ok(())
}

fn verify_packed_artifacts(
    journal: &TransferJournal,
    settings: &TransferSettings,
    limits: &ValidationLimits,
) -> Result<VerifiedPackage> {
    let capture_id = journal
        .capture_id
        .clone()
        .ok_or_else(|| TransferError::Package("journal lacks capture_id".into()))?;
    let archive_path = journal
        .archive_path
        .clone()
        .ok_or_else(|| TransferError::Package("journal lacks archive_path".into()))?;
    let archive_sha256 = journal
        .archive_sha256
        .clone()
        .ok_or_else(|| TransferError::Package("journal lacks archive_sha256".into()))?;
    let archive_size = journal
        .archive_size
        .ok_or_else(|| TransferError::Package("journal lacks archive_size".into()))?;
    let manifest_digest = journal
        .manifest_digest
        .clone()
        .ok_or_else(|| TransferError::Package("journal lacks manifest_digest".into()))?;
    let e2_package_path = journal
        .e2_package_path
        .clone()
        .ok_or_else(|| TransferError::Package("journal lacks e2_package_path".into()))?;
    let e2_package_sha256 = journal
        .e2_package_sha256
        .clone()
        .ok_or_else(|| TransferError::Package("journal lacks e2_package_sha256".into()))?;
    let e2_package_size = journal
        .e2_package_size
        .ok_or_else(|| TransferError::Package("journal lacks e2_package_size".into()))?;
    let mut archive = crate::secure_fs::PinnedRegular::open(
        Path::new(&archive_path),
        "persisted archive",
    )
    .map_err(|error| {
        TransferError::Package(format!("cannot open persisted archive {archive_path} safely: {error}"))
    })?;
    if archive.len() != archive_size {
        return Err(TransferError::Package(format!(
            "persisted archive {} size {} disagrees with journal {}",
            archive_path,
            archive.len(),
            archive_size
        )));
    }
    let (actual_size, actual_sha) = archive.sha256_stream().map_err(|error| {
        TransferError::Package(format!(
            "cannot hash persisted archive {archive_path} safely: {error}"
        ))
    })?;
    if actual_size != archive_size || actual_sha != archive_sha256 {
        return Err(TransferError::Package(format!(
            "persisted archive {} changed: size {} vs {}, sha {} vs {}",
            archive_path, actual_size, archive_size, actual_sha, archive_sha256
        )));
    }
    archive.rewind().map_err(|error| {
        TransferError::Package(format!("cannot rewind persisted archive {archive_path}: {error}"))
    })?;
    let unpacked = verify_package(archive.file_mut(), *limits)
        .map_err(|error| TransferError::Package(format!("verify persisted archive: {error}")))?;
    archive.verify_unchanged().map_err(|error| {
        TransferError::Package(format!(
            "persisted archive {archive_path} changed during verification: {error}"
        ))
    })?;
    if unpacked.manifest_digest != manifest_digest {
        return Err(TransferError::Package(format!(
            "persisted archive manifest digest {} != journal {}",
            unpacked.manifest_digest, manifest_digest
        )));
    }
    let manifest = unpacked.manifest;
    if manifest.barrier.capture_id != capture_id {
        return Err(TransferError::Package(
            "persisted archive capture_id disagrees with journal".into(),
        ));
    }
    if manifest.handoff.task_id != settings.task_id
        || manifest.handoff.execution_id != settings.execution_id
        || manifest.handoff.migration_id != settings.migration_id
        || manifest.handoff.source_platform != settings.source_platform
        || manifest.handoff.image_digest != settings.image_digest
        || manifest.handoff.agent_id != settings.agent_id
        || manifest.handoff.agent_version != settings.agent_version
    {
        return Err(TransferError::Package(
            "persisted archive identity disagrees with transfer settings".into(),
        ));
    }
    let bytes = crate::secure_fs::read_regular_nofollow(
        Path::new(&e2_package_path),
        16 * 1024 * 1024,
        "E2 package",
    )
    .map_err(|error| {
        TransferError::Package(format!(
            "E2 package {e2_package_path} cannot be loaded safely: {error}"
        ))
    })?;
    if bytes.len() as u64 != e2_package_size || bytes.len() as u64 > 16 * 1024 * 1024 {
        return Err(TransferError::Package(format!(
            "E2 package size {} disagrees with journal {}",
            bytes.len(),
            e2_package_size
        )));
    }
    let digest = sha256_bytes(&bytes);
    if digest != e2_package_sha256 {
        return Err(TransferError::Package(format!(
            "E2 package digest {} disagrees with journal {}",
            digest, e2_package_sha256
        )));
    }
    let e2_package: crate::bundle::E2HandoffPackage =
        serde_json::from_slice(&bytes).map_err(|error| {
            TransferError::E2(format!("persisted E2 package is not parseable: {error}"))
        })?;
    e2_package.validate()?;
    if e2_package.capture_id != capture_id
        || e2_package.manifest.digest != manifest_digest
        || e2_package.capture_id != manifest.barrier.capture_id
        || e2_package.manifest.barrier.events_from != manifest.barrier.events.coverage.from
        || e2_package.manifest.barrier.events_to != manifest.barrier.events.coverage.to
    {
        return Err(TransferError::E2(
            "persisted E2 package bindings disagree with E1 manifest/journal".into(),
        ));
    }
    if e2_package.policy.policy_version != settings.policy_version {
        return Err(TransferError::E2(
            "persisted E2 package policy_version disagrees with settings".into(),
        ));
    }
    if e2_package.needs_review() {
        return Err(TransferError::E2(
            "persisted E2 package has effect_confirmed=false tool calls requiring review".into(),
        ));
    }
    Ok(VerifiedPackage {
        capture_id,
        archive_path,
        archive_sha256,
        archive_size,
        manifest_digest,
        e2_package_path,
        e2_package_sha256,
        e2_package_size,
    })
}

fn verify_fence_marker(
    marker: &FenceMarker,
    settings: &TransferSettings,
    journal: &TransferJournal,
    canonical_workspace: &Path,
    stop_proof_digest: &str,
    capture_id: &str,
    manifest_digest: &str,
) -> Result<()> {
    marker.validate()?;
    if marker.migration_id != settings.migration_id
        || marker.task_id != settings.task_id
        || marker.execution_id != settings.execution_id
        || marker.source_runner_id != settings.source_runner_id
        || marker.source_attempt_id != settings.source_attempt_id
        || marker.source_epoch != settings.source_epoch
        || marker.fenced_epoch != settings.source_epoch
    {
        return Err(TransferError::Fence(
            "fence marker identity/epoch disagrees with transfer settings".into(),
        ));
    }
    if marker.capture_id != capture_id
        || marker.stop_proof_digest != stop_proof_digest
        || marker.package_manifest_digest != manifest_digest
    {
        return Err(TransferError::Fence(
            "fence marker evidence bindings disagree with package/evidence".into(),
        ));
    }
    if Path::new(&marker.workspace_root) != canonical_workspace {
        return Err(TransferError::Fence(
            "fence marker workspace root does not match the transfer workspace".into(),
        ));
    }
    if journal.capture_id.as_deref() != Some(marker.capture_id.as_str())
        || journal.stop_proof_digest.as_deref() != Some(marker.stop_proof_digest.as_str())
        || journal.manifest_digest.as_deref() != Some(marker.package_manifest_digest.as_str())
    {
        return Err(TransferError::Fence(
            "fence marker bindings disagree with journal".into(),
        ));
    }
    let handle = &marker.read_only_handle;
    if !handle.verified_read_only
        || handle.access_mode != "O_RDONLY"
        || handle.path != marker.workspace_root
    {
        return Err(TransferError::Fence(
            "fence marker read-only handle evidence is invalid".into(),
        ));
    }
    Ok(())
}

fn verify_credential(
    credential: &ReadyCredential,
    settings: &TransferSettings,
    package_digest: &str,
) -> Result<()> {
    if credential.credential_version != 1
        || credential.migration_id != settings.migration_id
        || credential.task_id != settings.task_id
        || credential.target_runner_id != settings.target_runner_id
        || credential.target_attempt_id != settings.target_attempt_id
        || credential.platform_instance_id != settings.platform_instance_id
        || credential.manifest_digest != package_digest
        || credential.image_digest != settings.image_digest
        || credential.policy_version != settings.policy_version
        || credential.issued_epoch != settings.source_epoch
    {
        return Err(TransferError::Protocol(
            "controller ready credential bindings do not match transfer settings/package".into(),
        ));
    }
    Ok(())
}

#[cfg(all(test, unix))]
mod loader_tests {
    use super::*;
    use std::os::unix::fs::{PermissionsExt, symlink};

    fn private_dir(label: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "eb-orch-loader-{label}-{}-{}",
            std::process::id(),
            crate::random_hex(8).unwrap()
        ));
        std::fs::DirBuilder::new().create(&dir).unwrap();
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700)).unwrap();
        dir
    }

    #[test]
    fn evidence_and_journal_loaders_refuse_final_and_parent_symlinks() {
        let dir = private_dir("symlink");
        let real = dir.join("real");
        std::fs::create_dir(&real).unwrap();
        let evidence_file = real.join("evidence.json");
        std::fs::write(&evidence_file, b"{}").unwrap();
        let journal_file = real.join("journal.json");
        std::fs::write(&journal_file, b"{}").unwrap();

        // Final symlinks are refused before parsing.
        let evidence_link = dir.join("evidence-link.json");
        symlink(&evidence_file, &evidence_link).unwrap();
        let error = load_evidence(&evidence_link).unwrap_err();
        assert!(matches!(error, TransferError::Evidence(_)), "{error:?}");
        assert!(error.to_string().contains("symlink"), "{error}");

        let journal_link = dir.join("journal-link.json");
        symlink(&journal_file, &journal_link).unwrap();
        let error = TransferJournal::load(&journal_link).unwrap_err();
        assert!(matches!(error, TransferError::InvalidInput(_)), "{error:?}");
        assert!(error.to_string().contains("symlink"), "{error}");

        // A symlinked parent directory is never treated as "journal absent".
        let parent_link = dir.join("parent-link");
        symlink(&real, &parent_link).unwrap();
        let error = load_evidence(&parent_link.join("evidence.json")).unwrap_err();
        assert!(matches!(error, TransferError::Evidence(_)), "{error:?}");
        assert!(error.to_string().contains("symlink"), "{error}");
        let error = TransferJournal::load(&parent_link.join("journal.json")).unwrap_err();
        assert!(
            matches!(error, TransferError::InvalidInput(_)),
            "{error:?}"
        );
        assert!(error.to_string().contains("symlink"), "{error}");

        // Missing files and directories still map to NotFound/absent.
        let missing = dir.join("missing").join("journal.json");
        assert!(TransferJournal::load(&missing).unwrap().is_none());
        let error = load_evidence(&missing).unwrap_err();
        assert!(matches!(error, TransferError::Evidence(_)), "{error:?}");

        let _ = std::fs::remove_dir_all(&dir);
    }
}
