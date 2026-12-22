//! E5 transfer primitives: source quiescence evidence, durable fence and
//! read-only source handle, real task transcript events, E1 handoff packaging
//! with the E2 Controller package bridge, the Controller client, the
//! "no manual script steps" gate, and the journaled one-click orchestrator.

use std::fmt;

pub mod bundle;
pub mod client;
pub mod events;
pub mod evidence;
pub mod fence;
pub mod gate;
pub mod orchestrator;
mod secure_fs;

pub use bundle::{
    pack_task, E2ArtifactEntry, E2ArtifactsCategory, E2Barrier, E2CategoryDigest, E2EventsCategory,
    E2HandoffPackage, E2HostInvokeRequest, E2ManifestCategory, E2PackageBuilder,
    E2PolicyCategory, E2ScopedCategory, E2SecretRefEntry, E2SecretRefsCategory, E2ToolCallEvent,
    PackRequest, PackedTransfer,
};
pub use client::{
    ControllerClient, ControllerConfig, ReadyCredential, RunnerRegistration, StartAckOutcome,
    StartClaimOutcome, TransferConfirmation, TransferIdentity,
};
pub use events::{task_events_segment, BlockSnapshot, TranscriptTurn, TurnRole};
pub use evidence::{
    probe_external_writers, workspace_tree_digest, ExternalWriter, ExternalWriterProbeEvidence,
    FlushEvidence, FreezeWindowEvidence, ProcessStopEvidence, QuiescenceEvidence,
    EVIDENCE_SCHEMA_VERSION,
};
pub use fence::{
    FenceMarker, FenceStore, ReadOnlyHandleEvidence, ReadOnlySourceHandle, FENCE_SCHEMA_VERSION,
    FENCE_STATE,
};
pub use gate::{
    assert_no_manual_steps, FlowPlan, FlowStep, GateError, TransferStage, AUTO_STAGES,
};
pub use orchestrator::{
    QuiesceSource, TransferJournal, TransferOrchestrator, TransferReport, TransferSettings,
    TransferStageEvent, JOURNAL_SCHEMA_VERSION,
};

pub const QUISCENCE_SCHEMA_VERSION: u32 = 1;
pub const TRANSFER_SCHEMA_VERSION: u32 = 1;

/// Errors surfaced by the transfer stack. Each variant keeps a stable,
/// operator-readable message; the code is stable for logs and tests.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TransferError {
    Io(String),
    InvalidInput(String),
    Evidence(String),
    Fence(String),
    Events(String),
    Barrier(String),
    Package(String),
    E2(String),
    Protocol(String),
    Gate(String),
    Busy(String),
    Stopped(String),
}

impl TransferError {
    pub fn code(&self) -> &'static str {
        match self {
            Self::Io(_) => "io_error",
            Self::InvalidInput(_) => "invalid_input",
            Self::Evidence(_) => "quiescence_evidence_invalid",
            Self::Fence(_) => "fence_invalid",
            Self::Events(_) => "events_invalid",
            Self::Barrier(_) => "barrier_invalid",
            Self::Package(_) => "package_invalid",
            Self::E2(_) => "e2_package_invalid",
            Self::Protocol(_) => "controller_protocol_error",
            Self::Gate(_) => "manual_step_gate_failed",
            Self::Busy(_) => "transfer_busy",
            Self::Stopped(_) => "transfer_stopped",
        }
    }
}

impl fmt::Display for TransferError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io(message)
            | Self::InvalidInput(message)
            | Self::Evidence(message)
            | Self::Fence(message)
            | Self::Events(message)
            | Self::Barrier(message)
            | Self::Package(message)
            | Self::E2(message)
            | Self::Protocol(message)
            | Self::Gate(message)
            | Self::Busy(message)
            | Self::Stopped(message) => write!(f, "{message}"),
        }
    }
}

impl std::error::Error for TransferError {}

impl From<std::io::Error> for TransferError {
    fn from(error: std::io::Error) -> Self {
        Self::Io(error.to_string())
    }
}

pub type Result<T> = std::result::Result<T, TransferError>;

/// E2 wire IDs: 1..=128 chars from `[A-Za-z0-9_.:-]`.
pub fn is_valid_wire_id(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 128
        && value
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-' | b'.' | b':'))
}

pub fn is_valid_sha256(value: &str) -> bool {
    let Some(hex) = value.strip_prefix("sha256:") else {
        return false;
    };
    hex.len() == 64
        && hex.bytes().all(|byte| byte.is_ascii_hexdigit() && !byte.is_ascii_uppercase())
        && hex.bytes().any(|byte| byte != b'0')
}

pub fn now_unix_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|duration| duration.as_millis() as u64)
        .unwrap_or(0)
}

pub fn sha256_bytes(bytes: &[u8]) -> String {
    use sha2::{Digest, Sha256};
    let mut hasher = Sha256::new();
    hasher.update(bytes);
    format!("sha256:{:x}", hasher.finalize())
}

/// Stream a file into SHA-256 without materialising it in memory.
pub fn sha256_file(path: &std::path::Path) -> Result<(u64, String)> {
    use sha2::{Digest, Sha256};
    use std::io::Read;
    let mut file = std::fs::File::open(path)
        .map_err(|error| TransferError::Io(format!("{}: {error}", path.display())))?;
    let mut hasher = Sha256::new();
    let mut size = 0u64;
    let mut buffer = [0u8; 64 * 1024];
    loop {
        let read = file
            .read(&mut buffer)
            .map_err(|error| TransferError::Io(format!("{}: {error}", path.display())))?;
        if read == 0 {
            break;
        }
        hasher.update(&buffer[..read]);
        size += read as u64;
    }
    Ok((size, format!("sha256:{:x}", hasher.finalize())))
}

/// Random hex used for private temp file names.
pub fn random_hex(bytes: usize) -> Result<String> {
    let mut random = vec![0u8; bytes];
    getrandom::fill(&mut random)
        .map_err(|error| TransferError::Io(format!("random source unavailable: {error}")))?;
    let mut out = String::with_capacity(bytes * 2);
    for byte in random {
        use std::fmt::Write as _;
        let _ = write!(out, "{byte:02x}");
    }
    Ok(out)
}
