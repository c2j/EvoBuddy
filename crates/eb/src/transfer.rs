//! One-click handoff transfer from the desktop app: snapshot the selected
//! task, freeze the source (no in-flight turns, flushed state, verified
//! stopped process trees, fenced read-only workspace handle), pack and ship
//! the v1 handoff package, and stop at the EvoRemote Controller confirmation.

use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::mpsc;
use std::time::Duration;

use gtk::prelude::*;

use crate::agent::Runner;
use crate::model::{Block, Store, Task, Turn, Workspace};
use crate::shell::Refresher;
use eb_handoff::{
    ProviderStateMeta, ResourceLimits, TaskPolicy, TaskState,
};
use eb_transfer::{
    probe_external_writers, sha256_bytes, workspace_tree_digest, BlockSnapshot, FlushEvidence,
    FreezeWindowEvidence, ProcessStopEvidence, QuiesceSource, QuiescenceEvidence, TransferError,
    TransferOrchestrator, TransferReport, TransferSettings, TranscriptTurn, TurnRole,
    EVIDENCE_SCHEMA_VERSION,
};

const STATUS_SCHEMA_VERSION: u32 = 1;

struct Prepared {
    settings: TransferSettings,
    status_path: Option<PathBuf>,
    silent: bool,
    source: SnapshotSource,
}

struct SnapshotSource {
    task_id: String,
    execution_id: String,
    migration_id: String,
    workspace_root: PathBuf,
    session_id: Option<String>,
    flush: FlushEvidence,
    turns: Vec<TranscriptTurn>,
    task_state: TaskState,
    policy: TaskPolicy,
}

const HOST_FREEZE_DETAIL: &str =
    "host held freeze active: new turns, scheduled dispatches, managed child spawns and state writes are blocked; one-shot state flush completed";

fn verify_captured_workspace(expected: &Path, workspace_root: &Path) -> eb_transfer::Result<()> {
    let canonical = std::fs::canonicalize(workspace_root).map_err(|error| {
        TransferError::Evidence(format!(
            "cannot resolve workspace root {}: {error}",
            workspace_root.display()
        ))
    })?;
    if canonical != expected {
        return Err(TransferError::Evidence(
            "workspace root does not match the captured task workspace".into(),
        ));
    }
    Ok(())
}

impl QuiesceSource for SnapshotSource {
    fn begin_held_freeze(
        &mut self,
        workspace_root: &Path,
    ) -> eb_transfer::Result<FreezeWindowEvidence> {
        verify_captured_workspace(&self.workspace_root, workspace_root)?;
        if !crate::state::transfer_freeze_active() {
            return Err(TransferError::Evidence(
                "host transfer freeze guard is not active".into(),
            ));
        }
        let freeze = FreezeWindowEvidence {
            held: true,
            new_turns_blocked: true,
            child_spawns_blocked: true,
            state_writes_blocked: true,
            workspace_tree_digest: workspace_tree_digest(workspace_root)?,
            detail: HOST_FREEZE_DETAIL.into(),
        };
        freeze.validate()?;
        Ok(freeze)
    }

    fn quiesce(&mut self, workspace_root: &Path) -> eb_transfer::Result<QuiescenceEvidence> {
        verify_captured_workspace(&self.workspace_root, workspace_root)?;
        if !crate::state::transfer_freeze_active() {
            return Err(TransferError::Evidence(
                "host transfer freeze guard is not active during quiesce".into(),
            ));
        }
        let acp_processes = crate::router::quiesce_all().map_err(|error| {
            TransferError::Evidence(format!("ACP processes are not quiescent: {error}"))
        })?;
        let supervisor = crate::process_supervisor::active().ok_or_else(|| {
            TransferError::Evidence("host process supervisor is not mounted".into())
        })?;
        let managed_processes = supervisor.quiesce_all().map_err(|error| {
            TransferError::Evidence(format!("managed processes are not quiescent: {error}"))
        })?;
        let external_writers = probe_external_writers(workspace_root);
        if !external_writers.supported
            || !external_writers.checked
            || !external_writers.active_writers.is_empty()
        {
            return Err(TransferError::Evidence(format!(
                "external-writer probe is not clean: {}",
                external_writers.detail
            )));
        }
        if !acp_processes
            .iter()
            .chain(managed_processes.iter())
            .all(|process: &ProcessStopEvidence| {
                process.verified_stopped && process.alive_pids.is_empty()
            })
        {
            return Err(TransferError::Evidence(
                "at least one source process tree is not verified stopped".into(),
            ));
        }
        let freeze_window = FreezeWindowEvidence {
            held: true,
            new_turns_blocked: true,
            child_spawns_blocked: true,
            state_writes_blocked: true,
            workspace_tree_digest: workspace_tree_digest(workspace_root)?,
            detail: HOST_FREEZE_DETAIL.into(),
        };
        let evidence = QuiescenceEvidence {
            schema_version: EVIDENCE_SCHEMA_VERSION,
            task_id: self.task_id.clone(),
            migration_id: self.migration_id.clone(),
            execution_id: self.execution_id.clone(),
            workspace_root: self.workspace_root.to_string_lossy().into_owned(),
            captured_at_unix_ms: eb_transfer::now_unix_ms(),
            in_flight_turns: 0,
            flush: self.flush.clone(),
            acp_processes,
            managed_processes,
            all_processes_stopped: true,
            freeze_window,
            external_writers,
        };
        evidence.validate()?;
        Ok(evidence)
    }

    fn verify_held_freeze(
        &mut self,
        workspace_root: &Path,
        evidence: &QuiescenceEvidence,
    ) -> eb_transfer::Result<()> {
        verify_captured_workspace(&self.workspace_root, workspace_root)?;
        if !crate::state::transfer_freeze_active() {
            return Err(TransferError::Evidence(
                "host transfer freeze guard was released before commit".into(),
            ));
        }
        evidence.freeze_window.validate()?;
        let tree = workspace_tree_digest(workspace_root)?;
        if tree != evidence.freeze_window.workspace_tree_digest {
            return Err(TransferError::Evidence(
                "workspace changed while the held transfer freeze was active".into(),
            ));
        }
        let probe = probe_external_writers(workspace_root);
        if !probe.supported || !probe.checked || !probe.active_writers.is_empty() {
            return Err(TransferError::Evidence(format!(
                "external-writer probe is not clean at the pre-commit gate: {}",
                probe.detail
            )));
        }
        evidence.validate_against_disk()?;
        Ok(())
    }

    fn end_held_freeze(&mut self, _workspace_root: &Path) {}

    fn transcript(&self) -> eb_transfer::Result<Vec<TranscriptTurn>> {
        Ok(self.turns.clone())
    }

    fn provider_state(&self, event_cursor: u64) -> eb_transfer::Result<(ProviderStateMeta, Vec<u8>)> {
        let meta = ProviderStateMeta {
            schema_version: eb_handoff::PACKAGE_SCHEMA_VERSION,
            provider_event_cursor: event_cursor,
            provider_revision: 1,
        };
        #[derive(serde::Serialize)]
        struct Checkpoint<'a> {
            schema_version: u32,
            task_id: &'a str,
            execution_id: &'a str,
            session_id: Option<&'a str>,
            event_cursor: u64,
        }
        let checkpoint = Checkpoint {
            schema_version: 1,
            task_id: &self.task_id,
            execution_id: &self.execution_id,
            session_id: self.session_id.as_deref(),
            event_cursor,
        };
        let bytes = serde_json::to_vec_pretty(&checkpoint).map_err(|error| {
            TransferError::Barrier(format!("serialize provider checkpoint: {error}"))
        })?;
        Ok((meta, bytes))
    }

    fn task_state(&self) -> eb_transfer::Result<TaskState> {
        Ok(self.task_state.clone())
    }

    fn policy(&self) -> eb_transfer::Result<TaskPolicy> {
        Ok(self.policy.clone())
    }
}

/// One-click task transfer entry. Called by the task menu action; the work
/// runs off the UI thread after the source is flushed and guarded.
pub fn start(
    window: &gtk::ApplicationWindow,
    store: &Store,
    refresher: &Refresher,
    agent: &Rc<Runner>,
    index: usize,
) {
    let status_path = env_optional("EVOBUDDY_TRANSFER_STATUS").map(PathBuf::from);
    let silent = std::env::var_os("EB_TRANSFER_TASK").is_some()
        || std::env::var_os("EVOBUDDY_TRANSFER_SILENT").is_some();

    if let Err(error) = agent.begin_transfer() {
        let status = failure_status("guard", None, &error);
        write_status(status_path.as_deref(), &status);
        report_outcome(window, refresher, silent, Err(error));
        return;
    }

    let prepared = prepare(store, agent, index, status_path.clone());
    let prepared = match prepared {
        Ok(prepared) => prepared,
        Err(error) => {
            agent.end_transfer();
            let status = failure_status("prepare", None, &error);
            write_status(status_path.as_deref(), &status);
            report_outcome(window, refresher, silent, Err(error));
            return;
        }
    };

    let settings = prepared.settings.clone();
    let status_path = prepared.status_path.clone();
    let silent = prepared.silent;
    let mut source = prepared.source;
    let (tx, rx) = mpsc::channel::<Result<TransferReport, String>>();

    let worker_status_path = status_path.clone();
    let worker_settings = settings.clone();
    let spawn = std::thread::Builder::new()
        .name("evobuddy-transfer".into())
        .spawn(move || {
            let write = |stage: &str, events: Vec<serde_json::Value>| {
                let status = serde_json::json!({
                    "schema_version": STATUS_SCHEMA_VERSION,
                    "state": "running",
                    "stage": stage,
                    "task_id": worker_settings.task_id.clone(),
                    "execution_id": worker_settings.execution_id.clone(),
                    "migration_id": worker_settings.migration_id.clone(),
                    "report_path": report_path(&worker_settings).to_string_lossy().to_string(),
                    "events": events,
                    "updated_at_unix_ms": eb_transfer::now_unix_ms(),
                });
                write_status(worker_status_path.as_deref(), &status);
            };
            write("quiesce", Vec::new());
            let outcome: Result<TransferReport, String> =
                TransferOrchestrator::new(worker_settings.clone())
                    .map_err(|error| format!("{}: {error}", error.code()))
                    .and_then(|orchestrator| {
                        let mut events: Vec<serde_json::Value> = Vec::new();
                        orchestrator
                            .run(&mut source, &mut |event| {
                                if let Ok(value) = serde_json::to_value(&event) {
                                    events.push(value);
                                }
                                write(
                                    &serde_json::to_value(event.stage)
                                        .ok()
                                        .and_then(|value| value.as_str().map(str::to_string))
                                        .unwrap_or_else(|| "running".into()),
                                    events.clone(),
                                );
                            })
                            .map_err(|error| format!("{}: {error}", error.code()))
                    });
            let _ = tx.send(outcome);
        });

    if let Err(error) = spawn {
        agent.end_transfer();
        let error = format!("could not start transfer worker: {error}");
        let status = failure_status("spawn", None, &error);
        write_status(status_path.as_deref(), &status);
        report_outcome(window, refresher, silent, Err(error));
        return;
    }

    let window = window.clone();
    let refresher = refresher.clone();
    let agent = agent.clone();
    gtk::glib::timeout_add_local(Duration::from_millis(100), move || {
        match rx.try_recv() {
            Ok(outcome) => {
                agent.end_transfer();
                match outcome {
                    Ok(report) => {
                        let report_json = serde_json::to_value(&report).ok();
                        let status = serde_json::json!({
                            "schema_version": STATUS_SCHEMA_VERSION,
                            "state": "succeeded",
                            "stage": "confirmed",
                            "task_id": report.task_id.clone(),
                            "execution_id": report.execution_id.clone(),
                            "migration_id": report.migration_id.clone(),
                            "capture_id": report.capture_id.clone(),
                            "report_path": report.report_path.clone(),
                            "report": report_json,
                            "updated_at_unix_ms": eb_transfer::now_unix_ms(),
                        });
                        write_status(status_path.as_deref(), &status);
                        let summary = format!(
                            "Transfer completed.\n\nCapture: {}\nController phase: {}\nReport: {}",
                            report.capture_id,
                            report.confirmation.phase,
                            report.report_path
                        );
                        report_outcome(&window, &refresher, silent, Ok(summary));
                    }
                    Err(error) => {
                        let status = failure_status("transfer", Some(&settings), &error);
                        write_status(status_path.as_deref(), &status);
                        report_outcome(&window, &refresher, silent, Err(error));
                    }
                }
                gtk::glib::ControlFlow::Break
            }
            Err(mpsc::TryRecvError::Empty) => gtk::glib::ControlFlow::Continue,
            Err(mpsc::TryRecvError::Disconnected) => {
                agent.end_transfer();
                let error = "transfer worker exited without a result".to_string();
                let status = failure_status("transfer", Some(&settings), &error);
                write_status(status_path.as_deref(), &status);
                report_outcome(&window, &refresher, silent, Err(error));
                gtk::glib::ControlFlow::Break
            }
        }
    });
}

fn prepare(
    store: &Store,
    agent: &Rc<Runner>,
    index: usize,
    status_path: Option<PathBuf>,
) -> Result<Prepared, String> {
    let app = store.borrow();
    let task = app
        .tasks
        .get(index)
        .ok_or_else(|| format!("task {index} does not exist"))?;
    let workspace = task_workspace(task, &app.workspaces)?;
    let workspace_root = canonical_workspace_root(&workspace.root)?;
    let turns = transcript_turns(task)?;
    let task_state = derive_task_state(task);
    let policy = default_policy();
    let session_id = task
        .acp_session_id
        .clone()
        .or_else(|| task.session_id.clone());
    let settings = settings_from_env(task, workspace, &workspace_root, &session_id)?;
    drop(app);

    let flush = agent.transfer_flush_evidence()?;
    let source = SnapshotSource {
        task_id: settings.task_id.clone(),
        execution_id: settings.execution_id.clone(),
        migration_id: settings.migration_id.clone(),
        workspace_root: workspace_root.clone(),
        session_id,
        flush,
        turns,
        task_state,
        policy,
    };
    Ok(Prepared {
        settings,
        status_path,
        silent: std::env::var_os("EB_TRANSFER_TASK").is_some()
            || std::env::var_os("EVOBUDDY_TRANSFER_SILENT").is_some(),
        source,
    })
}

fn task_workspace<'a>(task: &Task, workspaces: &'a [Workspace]) -> Result<&'a Workspace, String> {
    let id = task
        .workspace_id
        .as_deref()
        .ok_or_else(|| "task has no workspace; assign a workspace before transferring".to_string())?;
    workspaces
        .iter()
        .find(|workspace| workspace.id == id)
        .ok_or_else(|| format!("task workspace {id} is missing from state"))
}

fn canonical_workspace_root(root: &str) -> Result<PathBuf, String> {
    let path = Path::new(root);
    let metadata = std::fs::symlink_metadata(path)
        .map_err(|error| format!("workspace {} unavailable: {error}", path.display()))?;
    if metadata.file_type().is_symlink() || !metadata.is_dir() {
        return Err(format!("workspace {} must be a real directory", path.display()));
    }
    std::fs::canonicalize(path)
        .map_err(|error| format!("cannot resolve workspace {}: {error}", path.display()))
}

fn transcript_turns(task: &Task) -> Result<Vec<TranscriptTurn>, String> {
    let mut turns = Vec::with_capacity(task.turns.len());
    for turn in &task.turns {
        match turn {
            Turn::User { text, .. } => turns.push(TranscriptTurn {
                role: TurnRole::User,
                text: text.clone(),
                blocks: Vec::new(),
            }),
            Turn::Agent {
                blocks, streaming, ..
            } => {
                if *streaming {
                    return Err(
                        "task has a streaming turn; wait for it to finish before transferring"
                            .into(),
                    );
                }
                let mut snapshots = Vec::with_capacity(blocks.len());
                for block in blocks {
                    snapshots.push(block_snapshot(block)?);
                }
                turns.push(TranscriptTurn {
                    role: TurnRole::Agent,
                    text: String::new(),
                    blocks: snapshots,
                });
            }
        }
    }
    Ok(turns)
}

fn block_snapshot(block: &Block) -> Result<BlockSnapshot, String> {
    Ok(match block {
        Block::Text(text) => BlockSnapshot::Text { text: text.clone() },
        Block::Thought { text, .. } => BlockSnapshot::Thought { text: text.clone() },
        Block::Tool {
            status,
            primary,
            detail,
            ..
        } => BlockSnapshot::Tool {
            status: status.clone(),
            primary: primary.clone(),
            detail: detail.clone().unwrap_or_default(),
        },
        Block::Diff { path, .. } => BlockSnapshot::Diff { path: path.clone() },
        Block::Exec {
            command,
            output,
            exit_code,
        } => BlockSnapshot::Exec {
            command: command.clone(),
            output: output.clone(),
            exit_code: *exit_code,
        },
        Block::Group { title, blocks, .. } => {
            let mut children = Vec::with_capacity(blocks.len());
            for child in blocks {
                children.push(block_snapshot(child)?);
            }
            BlockSnapshot::Group {
                title: title.clone(),
                blocks: children,
            }
        }
        Block::Plan { entries } => BlockSnapshot::Plan {
            items: entries.iter().map(|entry| entry.content.clone()).collect(),
        },
        Block::Table { rows, .. } => BlockSnapshot::Table { rows: rows.len() },
    })
}

fn derive_task_state(task: &Task) -> TaskState {
    let goal = nonempty_or(&task.title, "Transferred task");
    let instruction = task
        .turns
        .iter()
        .rev()
        .find_map(|turn| match turn {
            Turn::User { text, .. } if !text.trim().is_empty() => Some(text.trim().to_string()),
            _ => None,
        })
        .unwrap_or_else(|| goal.clone());
    let plan: Vec<String> = task
        .turns
        .iter()
        .rev()
        .find_map(|turn| match turn {
            Turn::Agent { blocks, .. } => blocks.iter().rev().find_map(|block| match block {
                Block::Plan { entries } if !entries.is_empty() => Some(
                    entries
                        .iter()
                        .map(|entry| entry.content.trim().to_string())
                        .filter(|item| !item.is_empty())
                        .collect::<Vec<_>>(),
                ),
                _ => None,
            }),
            _ => None,
        })
        .unwrap_or_default();
    TaskState {
        goal,
        constraints: Vec::new(),
        plan,
        current_stage: "handed-off".into(),
        completed_work: Vec::new(),
        remaining_work: Vec::new(),
        recent_user_instruction: nonempty_or(&instruction, &task.title),
    }
}

fn nonempty_or(value: &str, fallback: &str) -> String {
    let cleaned: String = value
        .chars()
        .map(|ch| if ch.is_control() { ' ' } else { ch })
        .collect();
    let trimmed = cleaned.trim();
    if trimmed.is_empty() {
        let cleaned = fallback
            .chars()
            .map(|ch| if ch.is_control() { ' ' } else { ch })
            .collect::<String>();
        let trimmed = cleaned.trim();
        if trimmed.is_empty() {
            "Transferred task".into()
        } else {
            trimmed.to_string()
        }
    } else {
        trimmed.to_string()
    }
}

fn default_policy() -> TaskPolicy {
    TaskPolicy {
        tool_class_allowlist: vec!["fs.read".into(), "fs.write".into(), "terminal.exec".into()],
        path_prefixes: vec![".".into()],
        resource_limits: ResourceLimits {
            max_file_bytes: 64 * 1024 * 1024,
            max_total_bytes: 1024 * 1024 * 1024,
            max_duration_secs: 3600,
        },
        network_egress_allowlist: vec!["https://*".into()],
        reapproval_scopes: vec!["write".into(), "terminal.exec".into()],
    }
}

fn stable_wire_id(prefix: &str, seed: &str) -> String {
    let digest = sha256_bytes(seed.as_bytes());
    let hex = digest.strip_prefix("sha256:").unwrap_or(&digest);
    format!("{prefix}-{}", &hex[..16])
}

fn task_seed(task: &Task, workspace: &Workspace, workspace_root: &Path) -> String {
    if let Some(id) = task.acp_session_id.as_deref().filter(|id| !id.trim().is_empty()) {
        return format!("acp:{id}");
    }
    if let Some(id) = task.session_id.as_deref().filter(|id| !id.trim().is_empty()) {
        return format!("session:{id}");
    }
    format!(
        "workspace:{}:{}:{}",
        workspace.id,
        workspace_root.display(),
        task.title.trim()
    )
}

fn settings_from_env(
    task: &Task,
    workspace: &Workspace,
    workspace_root: &Path,
    session_id: &Option<String>,
) -> Result<TransferSettings, String> {
    let controller_url = env_required("EVOBUDDY_TRANSFER_CONTROLLER_URL")?;
    let target_pairing_token = env_required("EVOBUDDY_TRANSFER_TARGET_PAIRING_TOKEN")?;
    let auth_token = match std::env::var("EVOBUDDY_TRANSFER_TOKEN") {
        Ok(value) => {
            if value.trim().is_empty() {
                return Err("EVOBUDDY_TRANSFER_TOKEN must not be empty when set".into());
            }
            Some(value)
        }
        Err(std::env::VarError::NotPresent) => None,
        Err(error) => return Err(format!("EVOBUDDY_TRANSFER_TOKEN: {error}")),
    };
    let work_dir = env_or(
        "EVOBUDDY_TRANSFER_WORK_DIR",
        &format!(
            "{}/.evobuddy/transfer",
            std::env::var("HOME").unwrap_or_else(|_| ".".into())
        ),
    )?;
    let image_digest = env_required("EVOBUDDY_TRANSFER_IMAGE_DIGEST")?;
    let source_epoch = env_u64("EVOBUDDY_TRANSFER_SOURCE_EPOCH", 1)?;
    let policy_version = env_u64("EVOBUDDY_TRANSFER_POLICY_VERSION", 1)?;
    let controller_timeout_ms = env_u64("EVOBUDDY_TRANSFER_CONTROLLER_TIMEOUT_MS", 30_000)?;
    let seed = {
        let mut seed = task_seed(task, workspace, workspace_root);
        if let Some(session_id) = session_id {
            if !seed.contains(session_id) {
                seed.push(':');
                seed.push_str(session_id);
            }
        }
        seed
    };
    let settings = TransferSettings {
        task_id: env_or(
            "EVOBUDDY_TRANSFER_TASK_ID",
            &stable_wire_id("task", &seed),
        )?,
        execution_id: env_or(
            "EVOBUDDY_TRANSFER_EXECUTION_ID",
            &stable_wire_id("execution", &seed),
        )?,
        migration_id: env_or(
            "EVOBUDDY_TRANSFER_MIGRATION_ID",
            &stable_wire_id("migration", &seed),
        )?,
        source_platform: env_or(
            "EVOBUDDY_TRANSFER_SOURCE_PLATFORM",
            &format!("{}-{}", std::env::consts::OS, std::env::consts::ARCH),
        )?,
        image_digest,
        agent_id: env_or("EVOBUDDY_TRANSFER_AGENT_ID", "evobuddy-acp-agent")?,
        agent_version: env_or("EVOBUDDY_TRANSFER_AGENT_VERSION", env!("CARGO_PKG_VERSION"))?,
        source_runner_id: env_or("EVOBUDDY_TRANSFER_SOURCE_RUNNER_ID", "evobuddy-desktop")?,
        source_attempt_id: env_or(
            "EVOBUDDY_TRANSFER_SOURCE_ATTEMPT_ID",
            "evobuddy-attempt-1",
        )?,
        source_epoch,
        target_runner_id: env_or("EVOBUDDY_TRANSFER_TARGET_RUNNER_ID", "evoremote-runner")?,
        target_attempt_id: env_or(
            "EVOBUDDY_TRANSFER_TARGET_ATTEMPT_ID",
            "evoremote-attempt-1",
        )?,
        platform_instance_id: env_or(
            "EVOBUDDY_TRANSFER_PLATFORM_INSTANCE_ID",
            "evoremote-instance-1",
        )?,
        policy_version,
        workspace_root: workspace_root.to_string_lossy().into_owned(),
        work_dir,
        controller_url,
        auth_token,
        target_pairing_token: Some(target_pairing_token),
        controller_timeout_ms,
    };
    settings
        .validate()
        .map_err(|error| format!("{}: {error}", error.code()))?;
    Ok(settings)
}

fn env_required(name: &str) -> Result<String, String> {
    match std::env::var(name) {
        Ok(value) if !value.trim().is_empty() => Ok(value),
        Ok(_) => Err(format!("{name} must not be empty")),
        Err(std::env::VarError::NotPresent) => Err(format!("{name} is required for transfer")),
        Err(error) => Err(format!("{name}: {error}")),
    }
}

fn env_or(name: &str, default: &str) -> Result<String, String> {
    match std::env::var(name) {
        Ok(value) if !value.trim().is_empty() => Ok(value),
        Ok(_) => Err(format!("{name} must not be empty when set")),
        Err(std::env::VarError::NotPresent) => Ok(default.to_string()),
        Err(error) => Err(format!("{name}: {error}")),
    }
}

fn env_optional(name: &str) -> Option<String> {
    std::env::var(name)
        .ok()
        .filter(|value| !value.trim().is_empty())
}

fn env_u64(name: &str, default: u64) -> Result<u64, String> {
    match std::env::var(name) {
        Ok(value) => {
            let parsed: u64 = value
                .parse()
                .map_err(|_| format!("{name} must be an unsigned integer, got {value:?}"))?;
            if parsed == 0 {
                return Err(format!("{name} must be greater than zero"));
            }
            Ok(parsed)
        }
        Err(std::env::VarError::NotPresent) => Ok(default),
        Err(error) => Err(format!("{name}: {error}")),
    }
}

fn report_path(settings: &TransferSettings) -> PathBuf {
    settings
        .work_path()
        .join(format!("{}.transfer-report.json", settings.migration_id))
}

fn failure_status(
    stage: &str,
    settings: Option<&TransferSettings>,
    error: &str,
) -> serde_json::Value {
    let ids = settings.map(|settings| {
        (
            settings.task_id.clone(),
            settings.execution_id.clone(),
            settings.migration_id.clone(),
        )
    });
    serde_json::json!({
        "schema_version": STATUS_SCHEMA_VERSION,
        "state": "failed",
        "stage": stage,
        "task_id": ids.as_ref().map(|ids| ids.0.clone()),
        "execution_id": ids.as_ref().map(|ids| ids.1.clone()),
        "migration_id": ids.as_ref().map(|ids| ids.2.clone()),
        "error": error,
        "updated_at_unix_ms": eb_transfer::now_unix_ms(),
    })
}

fn write_status(path: Option<&Path>, status: &serde_json::Value) {
    let Some(path) = path else {
        return;
    };
    let Ok(bytes) = serde_json::to_vec_pretty(status) else {
        return;
    };
    if let Err(error) = crate::state::write_atomic(path, &bytes) {
        eprintln!(
            "[evobuddy] could not write transfer status {}: {error}",
            path.display()
        );
    }
}

fn report_outcome(
    window: &gtk::ApplicationWindow,
    refresher: &Refresher,
    silent: bool,
    outcome: Result<String, String>,
) {
    refresher.request();
    if silent {
        match outcome {
            Ok(summary) => println!("transfer: {summary}"),
            Err(error) => eprintln!("transfer: FAILED: {error}"),
        }
        return;
    }
    let (kind, text) = match outcome {
        Ok(summary) => (gtk::MessageType::Info, summary),
        Err(error) => (
            gtk::MessageType::Error,
            format!("Transfer failed.\n\n{error}"),
        ),
    };
    let dialog = gtk::MessageDialog::new(
        Some(window),
        gtk::DialogFlags::MODAL | gtk::DialogFlags::DESTROY_WITH_PARENT,
        kind,
        gtk::ButtonsType::Close,
        text.as_str(),
    );
    dialog.set_title("Transfer to Remote");
    dialog.run();
    dialog.close();
}

#[cfg(test)]
mod tests {
    use super::*;
    use eb_api::model::{PlanEntry, WorkspaceState};

    fn sample_task() -> Task {
        let turns = vec![
            Turn::User {
                text: "please transfer this task".into(),
                time: String::new(),
            },
            Turn::Agent {
                name: "acp".into(),
                status: Some("Finished".into()),
                streaming: false,
                time: None,
                interrupted: false,
                blocks: vec![
                    Block::Thought {
                        text: "thinking".into(),
                        collapsed: true,
                    },
                    Block::Text("done".into()),
                    Block::Tool {
                        status: "ok".into(),
                        primary: "read".into(),
                        detail: Some("src/lib.rs".into()),
                        path: None,
                    },
                    Block::Diff {
                        path: "src/lib.rs".into(),
                        added: 1,
                        removed: 0,
                        lines: Vec::new(),
                    },
                    Block::Exec {
                        command: "cargo test".into(),
                        output: "green".into(),
                        exit_code: Some(0),
                    },
                    Block::Group {
                        title: "group".into(),
                        collapsed: true,
                        blocks: vec![Block::Text("inner".into())],
                    },
                    Block::Plan {
                        entries: vec![PlanEntry {
                            content: "step one".into(),
                            status: "done".into(),
                        }],
                    },
                    Block::Table {
                        headers: vec!["a".into()],
                        rows: vec![vec!["1".into()]],
                    },
                ],
            },
        ];
        Task {
            title: "Ship E5 transfer".into(),
            meta: String::new(),
            turns,
            artifact: None,
            artifacts: Vec::new(),
            files: eb_api::files::FileRegistry::default(),
            reading: None,
            session_id: None,
            acp_session_id: Some("sess-abc".into()),
            workspace_id: Some("workspace-1".into()),
            last_workspace_id: None,
            session_rebuilt: false,
            agent_route: None,
            last_route: None,
            expert: None,
            skills: None,
            context_seeded: false,
            usage: None,
            started_at: None,
            updated_at: None,
            pinned: false,
            archived: false,
            failure_unseen: false,
            unread: false,
            origin: None,
            plan_item_id: None,
            dispatch_queued: false,
            adopted: false,
            cross_workspace: false,
            pending_permission: None,
        }
    }

    #[test]
    fn stable_ids_are_deterministic_distinct_and_valid_wire_ids() {
        let seed = "acp:sess-abc";
        let task_a = stable_wire_id("task", seed);
        let task_b = stable_wire_id("task", seed);
        let execution = stable_wire_id("execution", seed);
        let migration = stable_wire_id("migration", seed);
        assert_eq!(task_a, task_b);
        assert_ne!(task_a, execution);
        assert_ne!(execution, migration);
        assert!(eb_transfer::is_valid_wire_id(&task_a));
        assert!(eb_transfer::is_valid_wire_id(&execution));
        assert!(eb_transfer::is_valid_wire_id(&migration));
        assert_ne!(task_a, stable_wire_id("task", "acp:other"));
    }

    #[test]
    fn transcript_conversion_covers_real_blocks_and_rejects_streaming() {
        let task = sample_task();
        let turns = transcript_turns(&task).unwrap();
        assert_eq!(turns.len(), 2);
        assert_eq!(turns[0].role, TurnRole::User);
        assert_eq!(turns[0].text, "please transfer this task");
        assert_eq!(turns[1].role, TurnRole::Agent);
        assert_eq!(turns[1].blocks.len(), 8);
        assert_eq!(
            turns[1].blocks[2],
            BlockSnapshot::Tool {
                status: "ok".into(),
                primary: "read".into(),
                detail: "src/lib.rs".into()
            }
        );
        assert_eq!(
            turns[1].blocks[3],
            BlockSnapshot::Diff {
                path: "src/lib.rs".into()
            }
        );
        assert_eq!(
            turns[1].blocks[4],
            BlockSnapshot::Exec {
                command: "cargo test".into(),
                output: "green".into(),
                exit_code: Some(0)
            }
        );
        assert_eq!(
            turns[1].blocks[6],
            BlockSnapshot::Plan {
                items: vec!["step one".into()]
            }
        );
        assert_eq!(turns[1].blocks[7], BlockSnapshot::Table { rows: 1 });
        let segment = eb_transfer::task_events_segment(&turns).unwrap();
        assert!(segment.coverage.to >= 8);
        let exec_event = segment
            .events
            .iter()
            .find(|event| event.kind == "tool_call")
            .expect("exec tool_call event");
        assert_eq!(exec_event.exit_status.as_deref(), Some("0"));
        assert_eq!(exec_event.effect_confirmed, Some(true));
        assert_eq!(exec_event.retry_allowed, Some(false));

        let mut streaming = sample_task();
        if let Turn::Agent { streaming: flag, .. } = &mut streaming.turns[1] {
            *flag = true;
        }
        let error = transcript_turns(&streaming).unwrap_err();
        assert!(error.contains("streaming"));
    }

    #[test]
    fn task_state_and_policy_derive_from_real_task_without_fabrication() {
        let task = sample_task();
        let state = derive_task_state(&task);
        assert_eq!(state.goal, "Ship E5 transfer");
        assert_eq!(state.recent_user_instruction, "please transfer this task");
        assert_eq!(state.current_stage, "handed-off");
        assert_eq!(state.plan, vec!["step one".to_string()]);
        assert!(state.constraints.is_empty());
        assert!(state.completed_work.is_empty());
        assert!(state.remaining_work.is_empty());

        let mut blank = sample_task();
        blank.title = "  \t ".into();
        blank.turns.clear();
        let state = derive_task_state(&blank);
        assert_eq!(state.goal, "Transferred task");
        assert_eq!(state.recent_user_instruction, "Transferred task");
        assert!(state.plan.is_empty());

        let policy = default_policy();
        assert!(!policy.tool_class_allowlist.is_empty());
        assert_eq!(policy.path_prefixes, vec![".".to_string()]);
        assert!(policy.resource_limits.max_total_bytes >= policy.resource_limits.max_file_bytes);
    }

    #[test]
    fn snapshot_provider_state_aligns_cursor_and_refuses_wrong_workspace() {
        let dir = std::env::temp_dir().join(format!(
            "eb-transfer-host-test-{}-{}",
            std::process::id(),
            eb_transfer::now_unix_ms()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let canonical = std::fs::canonicalize(&dir).unwrap();
        let task = sample_task();
        let workspace = Workspace {
            id: "workspace-1".into(),
            name: "ws".into(),
            root: dir.to_string_lossy().into_owned(),
            created_at: 1,
            updated_at: 1,
            state: WorkspaceState::Kept,
        };
        assert_eq!(task_workspace(&task, &[workspace.clone()]).unwrap().id, "workspace-1");
        let mut missing = sample_task();
        missing.workspace_id = None;
        assert!(task_workspace(&missing, &[workspace.clone()])
            .unwrap_err()
            .contains("no workspace"));
        let turns = transcript_turns(&task).unwrap();
        let mut source = SnapshotSource {
            task_id: stable_wire_id("task", "seed"),
            execution_id: stable_wire_id("execution", "seed"),
            migration_id: stable_wire_id("migration", "seed"),
            workspace_root: canonical.clone(),
            session_id: Some("sess-abc".into()),
            flush: FlushEvidence {
                state_saved: true,
                state_path: "/tmp/state.json".into(),
                state_sha256: "sha256:".to_string() + &"a".repeat(64),
                kernel_cursor: 3,
                kernel_events_flushed: true,
                pending_host_requests: 0,
                detail: "flushed".into(),
            },
            turns,
            task_state: derive_task_state(&task),
            policy: default_policy(),
        };
        let (meta, checkpoint) = source.provider_state(7).unwrap();
        assert_eq!(meta.provider_event_cursor, 7);
        assert_eq!(meta.schema_version, 1);
        let value: serde_json::Value = serde_json::from_slice(&checkpoint).unwrap();
        assert_eq!(value["event_cursor"], 7);
        assert_eq!(value["session_id"], "sess-abc");
        let state = source.task_state().unwrap();
        assert_eq!(state.goal, "Ship E5 transfer");
        assert!(source.policy().unwrap().resource_limits.max_file_bytes > 0);

        let other = std::env::temp_dir();
        let error = source.quiesce(&other).unwrap_err();
        assert!(error.to_string().contains("does not match"));
        let _ = std::fs::remove_dir_all(&dir);
    }
}
