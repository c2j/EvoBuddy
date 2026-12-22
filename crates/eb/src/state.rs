//! Task and workspace persistence.
//!
//! Tasks reference a workspace only by id. Legacy `tasks.json` files that still
//! carry a `workspace` path are migrated into workspace entities on load.

use std::io::Write;
use std::path::{Path, PathBuf};

use crate::kernel_bridge::{ReviewChoice, ReviewResolution};
use crate::model::{fold_thoughts, Store, Task, Turn, Workspace};

pub struct Loaded {
    pub tasks: Vec<Task>,
    pub workspaces: Vec<Workspace>,
}

fn path() -> PathBuf {
    std::env::var("EB_STATE")
        .map(PathBuf::from)
        .unwrap_or_else(|_| {
            let home = std::env::var("HOME").unwrap_or_else(|_| ".".into());
            PathBuf::from(home).join(".evobuddy/tasks.json")
        })
}

fn workspaces_path() -> PathBuf {
    path().with_file_name("workspaces.json")
}

fn session_timestamp(session_id: &str) -> Option<u64> {
    let raw = session_id.rsplit('-').next()?.parse::<u64>().ok()?;
    Some(if raw > 1_000_000_000_000 { raw / 1_000 } else { raw })
}

/// One task's persisted shape. The field list is a whitelist: runtime-only
/// state — the file registry and the reading snapshot — is never written,
/// so a restart keeps no bytes on disk (issue #54).
fn task_json(task: &Task) -> serde_json::Value {
    serde_json::json!({
        "title": task.title,
        "session_id": task.session_id,
        "acp_session_id": task.acp_session_id,
        "workspace_id": task.workspace_id,
        "last_workspace_id": task.last_workspace_id,
        "agent_route": task.agent_route,
        "last_route": task.last_route,
        "expert": task.expert,
        "skills": task.skills,
        "context_seeded": task.context_seeded,
        "updated_at": task.updated_at,
        "pinned": task.pinned,
        "archived": task.archived,
        "failure_unseen": task.failure_unseen,
        "unread": task.unread,
        "origin": task.origin,
        "plan_item_id": task.plan_item_id,
        "dispatch_queued": task.dispatch_queued,
        "adopted": task.adopted,
        "cross_workspace": task.cross_workspace,
        "turns": serde_json::to_value(&task.turns).unwrap_or_default(),
    })
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SaveEvidence {
    pub state_path: String,
    pub state_sha256: String,
}

struct TransferFreeze {
    task_path: PathBuf,
    workspaces_path: PathBuf,
    flushed: bool,
}

static TRANSFER_FREEZE: std::sync::Mutex<Option<TransferFreeze>> =
    std::sync::Mutex::new(None);

fn freeze_lock() -> Result<std::sync::MutexGuard<'static, Option<TransferFreeze>>, String> {
    TRANSFER_FREEZE
        .lock()
        .map_err(|_| "transfer freeze state is poisoned".to_string())
}

fn ensure_writable(
    freeze: &Option<TransferFreeze>,
    task_path: &Path,
    workspace_path: &Path,
) -> Result<(), String> {
    if let Some(freeze) = freeze {
        if task_path == freeze.task_path || workspace_path == freeze.workspaces_path {
            return Err(
                "host state writes are blocked while the transfer freeze window is active"
                    .to_string(),
            );
        }
    }
    Ok(())
}

/// Begin the held source freeze window: normal host state saves are refused
/// from here until [`end_transfer_freeze`], leaving room for exactly one
/// privileged flush of the frozen state files.
pub(crate) fn begin_transfer_freeze() -> Result<(), String> {
    let task_path = path();
    let workspaces_path = workspaces_path();
    begin_transfer_freeze_paths(task_path, workspaces_path)
}

pub(crate) fn begin_transfer_freeze_paths(
    task_path: PathBuf,
    workspaces_path: PathBuf,
) -> Result<(), String> {
    let mut freeze = freeze_lock()?;
    if freeze.is_some() {
        return Err("a transfer freeze window is already active".to_string());
    }
    *freeze = Some(TransferFreeze {
        task_path,
        workspaces_path,
        flushed: false,
    });
    Ok(())
}

pub(crate) fn end_transfer_freeze() {
    if let Ok(mut freeze) = freeze_lock() {
        *freeze = None;
    }
}

pub(crate) fn transfer_freeze_active() -> bool {
    freeze_lock().map(|freeze| freeze.is_some()).unwrap_or(true)
}

/// Run `f` while holding the transfer freeze gate, failing if a freeze window
/// is active. Used to make child spawning atomic with freeze activation.
pub(crate) fn with_unfrozen<T>(f: impl FnOnce() -> T) -> Result<T, String> {
    let freeze = freeze_lock()?;
    if freeze.is_some() {
        return Err("host source is frozen for transfer; operation blocked".to_string());
    }
    Ok(f())
}

pub fn save(store: &Store) {
    if let Err(error) = save_to_checked(store, &path(), &workspaces_path()) {
        eprintln!("[evobuddy] could not save state: {error}");
    }
}

/// Save the store and return the on-disk state file plus its SHA-256, so a
/// transfer can prove the flushed state matches disk.
pub fn save_checked(store: &Store) -> Result<SaveEvidence, String> {
    save_checked_to(store, &path(), &workspaces_path())
}

fn save_checked_to(
    store: &Store,
    task_path: &Path,
    workspace_path: &Path,
) -> Result<SaveEvidence, String> {
    let freeze = freeze_lock()?;
    ensure_writable(&freeze, task_path, workspace_path)?;
    save_to_checked_locked(store, task_path, workspace_path)?;
    read_save_evidence(task_path)
}

fn read_save_evidence(task_path: &Path) -> Result<SaveEvidence, String> {
    let bytes = std::fs::read(task_path)
        .map_err(|error| format!("could not reread {}: {error}", task_path.display()))?;
    use sha2::{Digest, Sha256};
    let digest = Sha256::digest(&bytes);
    let mut hex = String::with_capacity(64);
    for byte in digest {
        use std::fmt::Write as _;
        let _ = write!(&mut hex, "{byte:02x}");
    }
    Ok(SaveEvidence {
        state_path: task_path.to_string_lossy().into_owned(),
        state_sha256: format!("sha256:{hex}"),
    })
}

/// The single privileged state flush inside a held transfer freeze. Normal
/// saves stay blocked; a second flush is refused so UI/state mutations made
/// after the flush cannot slip into the frozen snapshot.
pub(crate) fn save_transfer_flush(store: &Store) -> Result<SaveEvidence, String> {
    save_transfer_flush_to(store, &path(), &workspaces_path())
}

fn save_transfer_flush_to(
    store: &Store,
    task_path: &Path,
    workspace_path: &Path,
) -> Result<SaveEvidence, String> {
    let mut freeze = freeze_lock()?;
    let Some(freeze) = freeze.as_mut() else {
        return Err("transfer state flush requires an active freeze window".to_string());
    };
    if task_path != freeze.task_path || workspace_path != freeze.workspaces_path {
        return Err("transfer state flush paths do not match the frozen state paths".to_string());
    }
    if freeze.flushed {
        return Err(
            "transfer state flush was already performed; post-flush state writes are blocked"
                .to_string(),
        );
    }
    save_to_checked_locked(store, task_path, workspace_path)?;
    let evidence = read_save_evidence(task_path)?;
    freeze.flushed = true;
    Ok(evidence)
}

#[cfg(test)]
fn save_to(store: &Store, task_path: &Path, workspaces_path: &Path) {
    let _ = save_to_checked(store, task_path, workspaces_path);
}

fn save_to_checked(
    store: &Store,
    task_path: &Path,
    workspaces_path: &Path,
) -> Result<(), String> {
    let freeze = freeze_lock()?;
    ensure_writable(&freeze, task_path, workspaces_path)?;
    save_to_checked_locked(store, task_path, workspaces_path)
}

fn save_to_checked_locked(
    store: &Store,
    task_path: &Path,
    workspaces_path: &Path,
) -> Result<(), String> {
    let app = store.borrow();
    let tasks: Vec<_> = app.tasks.iter().map(task_json).collect();
    let workspaces = serde_json::to_value(&app.workspaces).unwrap_or_default();
    drop(app);

    let task_bytes = serde_json::to_vec_pretty(&tasks).unwrap_or_else(|_| b"[]".to_vec());
    let workspace_bytes =
        serde_json::to_vec_pretty(&workspaces).unwrap_or_else(|_| b"[]".to_vec());
    write_atomic(task_path, &task_bytes).map_err(|error| {
        format!("could not save {}: {error}", task_path.display())
    })?;
    write_atomic(workspaces_path, &workspace_bytes).map_err(|error| {
        format!("could not save {}: {error}", workspaces_path.display())
    })?;
    Ok(())
}

/// Write `bytes` to `path` through a same-directory temporary file so a crash
/// mid-write leaves the previous complete file in place. The temporary name
/// is unique and created exclusively, so it cannot be pre-planted as a link.
pub(crate) fn write_atomic(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    let parent = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    std::fs::create_dir_all(parent)?;
    let file_name = path
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("state.json");
    let mut last_conflict = None;
    for attempt in 0..8u32 {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        let tmp = parent.join(format!(
            ".{file_name}.{}.{nanos}.{attempt}.tmp",
            std::process::id()
        ));
        let mut options = std::fs::OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        match options.open(&tmp) {
            Ok(mut file) => {
                let written = file.write_all(bytes).and_then(|_| file.sync_all());
                drop(file);
                if let Err(error) = written {
                    let _ = std::fs::remove_file(&tmp);
                    return Err(error);
                }
                if let Err(error) = std::fs::rename(&tmp, path) {
                    let _ = std::fs::remove_file(&tmp);
                    return Err(error);
                }
                #[cfg(unix)]
                if let Ok(dir) = std::fs::File::open(parent) {
                    let _ = dir.sync_all();
                }
                return Ok(());
            }
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
                last_conflict = Some(error);
            }
            Err(error) => return Err(error),
        }
    }
    Err(last_conflict.unwrap_or_else(|| {
        std::io::Error::new(
            std::io::ErrorKind::AlreadyExists,
            "could not create a temporary state file",
        )
    }))
}

/// Load history for a second process. A missing file is empty history. A
/// file that exists but is not a JSON array is an error, so a reader does
/// not treat a half-written `tasks.json` as "no sessions" and generate a
/// plan from that.
pub fn load_readable() -> Result<Loaded, String> {
    load_readable_from(&path(), &workspaces_path())
}

fn load_readable_from(task_path: &Path, workspaces_path: &Path) -> Result<Loaded, String> {
    match std::fs::read_to_string(task_path) {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            Ok(load_from_paths(task_path, workspaces_path))
        }
        Err(error) => Err(format!("{}: {error}", task_path.display())),
        Ok(text) => {
            if serde_json::from_str::<Vec<serde_json::Value>>(&text).is_err() {
                return Err(format!(
                    "{} is not valid JSON; the plan files were left unchanged",
                    task_path.display()
                ));
            }
            Ok(load_from_paths(task_path, workspaces_path))
        }
    }
}

pub fn load() -> Loaded {
    load_from_paths(&path(), &workspaces_path())
}

fn load_from_paths(task_path: &Path, workspaces_path: &Path) -> Loaded {
    let Ok(text) = std::fs::read_to_string(task_path) else {
        return Loaded {
            tasks: Vec::new(),
            workspaces: Vec::new(),
        };
    };
    let Ok(values) = serde_json::from_str::<Vec<serde_json::Value>>(&text) else {
        return Loaded {
            tasks: Vec::new(),
            workspaces: Vec::new(),
        };
    };

    let mut workspaces: Vec<Workspace> = std::fs::read_to_string(workspaces_path)
        .ok()
        .and_then(|text| {
            let parsed = serde_json::from_str(&text);
            if let Err(error) = &parsed {
                eprintln!("[evobuddy] workspaces.json parse failed: {error}");
            }
            parsed.ok()
        })
        .unwrap_or_default();

    let mut tasks = Vec::new();
    for value in values {
        let Some(title) = value["title"].as_str().map(str::to_string) else {
            continue;
        };
        let session_id = value["session_id"].as_str().map(str::to_string);
        let acp_session_id = value["acp_session_id"].as_str().map(str::to_string);
        let mut workspace_id = value["workspace_id"].as_str().map(str::to_string);
        let updated_at = value["updated_at"]
            .as_u64()
            .or_else(|| session_id.as_deref().and_then(session_timestamp));

        // Migrate the old `workspace` path into a first-class entity. One
        // workspace is created per unique root, so shared paths stay shared.
        if workspace_id.is_none() {
            if let Some(root) = value["workspace"].as_str().filter(|path| !path.is_empty()) {
                let existing = workspaces.iter().find(|workspace| workspace.root == root);
                workspace_id = Some(match existing {
                    Some(workspace) => workspace.id.clone(),
                    None => {
                        let name = if title.trim().is_empty() {
                            std::path::Path::new(root)
                                .file_name()
                                .map(|name| name.to_string_lossy().to_string())
                                .unwrap_or_else(|| "Workspace".into())
                        } else {
                            title.clone()
                        };
                        let workspace = crate::workspace::adopt(root, &name, updated_at);
                        let id = workspace.id.clone();
                        workspaces.push(workspace);
                        id
                    }
                });
            }
        }
        if let Some(id) = &workspace_id {
            if !workspaces.iter().any(|workspace| &workspace.id == id) {
                workspace_id = None;
            }
        }

        let mut turns: Vec<Turn> =
            serde_json::from_value(value["turns"].clone()).unwrap_or_default();
        fold_restored_thoughts(&mut turns);
        tasks.push(Task {
            title,
            meta: String::new(),
            turns,
            artifact: None,
            artifacts: Vec::new(),
            files: eb_api::files::FileRegistry::default(),
            reading: None,
            session_id,
            acp_session_id,
            workspace_id,
            last_workspace_id: value["last_workspace_id"].as_str().map(str::to_string),
            // A restored task has no live external session process.
            session_rebuilt: true,
            agent_route: value["agent_route"].as_str().map(str::to_string),
            last_route: value["last_route"].as_str().map(str::to_string),
            expert: value["expert"].as_str().map(str::to_string),
            skills: value["skills"].as_array().map(|items| {
                items
                    .iter()
                    .filter_map(|item| item.as_str().map(str::to_string))
                    .collect()
            }),
            context_seeded: value["context_seeded"].as_bool().unwrap_or(false),
            pending_permission: None,
            usage: None,
            started_at: None,
            updated_at,
            pinned: value["pinned"].as_bool().unwrap_or(false),
            archived: value["archived"].as_bool().unwrap_or(false),
            failure_unseen: value["failure_unseen"].as_bool().unwrap_or(false),
            unread: value["unread"].as_bool().unwrap_or(false),
            origin: value["origin"].as_str().map(str::to_string),
            plan_item_id: value["plan_item_id"].as_str().map(str::to_string),
            dispatch_queued: value["dispatch_queued"].as_bool().unwrap_or(false),
            adopted: value["adopted"].as_bool().unwrap_or(false),
            cross_workspace: value["cross_workspace"].as_bool().unwrap_or(false),
        });
    }

    Loaded { tasks, workspaces }
}

/// A restored turn is never mid-thought. Fold reasoning that was saved while
/// it was still streaming, and old transcripts that have no `collapsed` field.
fn fold_restored_thoughts(turns: &mut [Turn]) {
    for turn in turns {
        if let Turn::Agent { blocks, .. } = turn {
            fold_thoughts(blocks);
        }
    }
}

/// Mark turns that were streaming when the previous host exited as
/// interrupted. A mid-dispatch turn must stay unfinished so schedule
/// carryover keeps its plan item until a kernel review verdict resolves it.
pub fn mark_interrupted(tasks: &mut [Task]) -> usize {
    let mut marked = 0;
    for task in tasks {
        let mut unmatched = false;
        for turn in &mut task.turns {
            if let Turn::Agent {
                streaming,
                interrupted,
                status,
                ..
            } = turn
            {
                if *streaming {
                    *streaming = false;
                    *interrupted = true;
                    *status = Some("Interrupted".into());
                    unmatched = true;
                    marked += 1;
                }
            }
        }
        if unmatched {
            task.failure_unseen = true;
        }
    }
    marked
}

/// Write a landed kernel review verdict back to the host task dispatched for
/// that plan item. Only an interrupted turn is written: resolutions without a
/// plan link or for an already-settled host turn are ignored.
pub fn apply_review_resolution(tasks: &mut [Task], resolution: &ReviewResolution) -> bool {
    let Some(item_id) = resolution.plan_item_id.as_deref() else {
        return false;
    };
    let Some(task_index) = tasks
        .iter()
        .rposition(|task| task.plan_item_id.as_deref() == Some(item_id))
    else {
        return false;
    };
    let task = &mut tasks[task_index];
    if task.adopted {
        return false;
    }
    let mut adopted = false;
    let failure = {
        let Some(turn) = task
            .turns
            .iter_mut()
            .rev()
            .find(|turn| matches!(turn, Turn::Agent { .. }))
        else {
            return false;
        };
        let Turn::Agent {
            interrupted, status, ..
        } = turn
        else {
            return false;
        };
        if !*interrupted {
            return false;
        }
        match resolution.choice {
            ReviewChoice::ConfirmedExited => {
                *interrupted = false;
                *status = Some("Failed: interrupted dispatch confirmed exited".into());
                true
            }
            ReviewChoice::Abandon => {
                *interrupted = false;
                *status = Some("Failed: interrupted dispatch abandoned".into());
                true
            }
            ReviewChoice::StillRunning => {
                *interrupted = true;
                *status = Some("Adopted: dispatch still running".into());
                adopted = true;
                false
            }
        }
    };
    if adopted {
        task.adopted = true;
    }
    if failure {
        task.failure_unseen = true;
    }
    true
}

#[cfg(test)]
pub(crate) fn test_freeze_serial() -> std::sync::MutexGuard<'static, ()> {
    static LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
    LOCK.lock().unwrap_or_else(|error| error.into_inner())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn persisted_turns_round_trip() {
        let turns = vec![
            Turn::User { text: "hello".into(), time: "now".into() },
            Turn::Agent {
                name: "EvoBuddy".into(),
                status: Some("Finished".into()),
                blocks: vec![crate::model::Block::Text("world".into())],
                streaming: false,
                time: Some(1_761_654_000),
                interrupted: false,
            },
        ];
        let value = serde_json::to_value(&turns).unwrap();
        let loaded: Vec<Turn> = serde_json::from_value(value).unwrap();
        assert!(matches!(
            &loaded[0],
            Turn::User { text, .. } if text == "hello"
        ));
        assert!(matches!(
            &loaded[1],
            Turn::Agent { blocks, .. }
                if matches!(&blocks[0], crate::model::Block::Text(text) if text == "world")
        ));
        // Sessions saved before the hover timestamp existed deserialize with
        // `time: None` instead of failing to load.
        let legacy = serde_json::json!([
            { "Agent": { "name": "EvoBuddy", "status": null, "blocks": [], "streaming": false } }
        ]);
        let old: Vec<Turn> = serde_json::from_value(legacy).unwrap();
        assert!(matches!(
            &old[0],
            Turn::Agent {
                time: None,
                interrupted: false,
                ..
            }
        ));
    }

    /// A `tasks.json` saved before `interrupted` existed must still load, and
    /// recovery marks only the turn that was actually streaming at exit.
    #[test]
    fn legacy_snapshot_loads_and_recovery_marks_only_streaming_turns() {
        let legacy = serde_json::json!([
            {
                "Agent": {
                    "name": "EvoBuddy",
                    "status": "Finished",
                    "blocks": [],
                    "streaming": false
                }
            },
            {
                "Agent": {
                    "name": "EvoBuddy",
                    "status": null,
                    "blocks": [],
                    "streaming": true
                }
            }
        ]);
        let mut turns: Vec<Turn> = serde_json::from_value(legacy).unwrap();
        assert!(matches!(
            &turns[0],
            Turn::Agent {
                interrupted: false,
                streaming: false,
                ..
            }
        ));
        let mut app = crate::model::App::new();
        let index = app.begin_task("restored").unwrap();
        app.tasks[index].turns = turns;
        assert_eq!(mark_interrupted(&mut app.tasks), 1);
        assert!(app.tasks[index].failure_unseen);
        assert!(matches!(
            &app.tasks[index].turns[0],
            Turn::Agent {
                interrupted: false,
                streaming: false,
                ..
            }
        ));
        assert!(matches!(
            &app.tasks[index].turns[1],
            Turn::Agent {
                interrupted: true,
                streaming: false,
                status: Some(status),
                ..
            } if status == "Interrupted"
        ));
        assert_eq!(
            crate::model::task_status(&app.tasks[index]),
            crate::model::TaskStatus::Failed
        );
        // Recovery is idempotent: a second start leaves the marked turn as is.
        assert_eq!(mark_interrupted(&mut app.tasks), 0);
        assert!(matches!(
            &app.tasks[index].turns[1],
            Turn::Agent { interrupted: true, .. }
        ));
    }

    fn interrupted_task(plan_item_id: Option<&str>) -> crate::model::Task {
        let mut app = crate::model::App::new();
        let index = app.begin_background_task("Fix login", "repair").unwrap();
        let task = &mut app.tasks[index];
        task.plan_item_id = plan_item_id.map(str::to_string);
        let task = &mut app.tasks[index];
        if let Some(Turn::Agent {
            streaming,
            interrupted,
            status,
            ..
        }) = task.turns.last_mut()
        {
            *streaming = false;
            *interrupted = true;
            *status = Some("Interrupted".into());
        }
        app.tasks.remove(index)
    }

    fn resolution(item: Option<&str>, choice: ReviewChoice) -> ReviewResolution {
        ReviewResolution {
            dispatch: eb_kernel::DispatchId::new(),
            plan_item_id: item.map(str::to_string),
            choice,
        }
    }

    #[test]
    fn review_resolution_writeback_matches_the_host_task_and_verdict() {
        let mut confirmed = vec![interrupted_task(Some("plan-1-0"))];
        assert!(apply_review_resolution(
            &mut confirmed,
            &resolution(Some("plan-1-0"), ReviewChoice::ConfirmedExited)
        ));
        assert!(matches!(
            confirmed[0].turns.last(),
            Some(Turn::Agent {
                interrupted: false,
                streaming: false,
                status: Some(status),
                ..
            }) if status.starts_with("Failed")
        ));
        assert!(confirmed[0].failure_unseen);
        assert!(!apply_review_resolution(
            &mut confirmed,
            &resolution(Some("plan-1-0"), ReviewChoice::Abandon)
        ));

        let mut abandoned = vec![interrupted_task(Some("plan-2-0"))];
        assert!(apply_review_resolution(
            &mut abandoned,
            &resolution(Some("plan-2-0"), ReviewChoice::Abandon)
        ));
        assert!(matches!(
            abandoned[0].turns.last(),
            Some(Turn::Agent {
                interrupted: false,
                status: Some(status),
                ..
            }) if status.starts_with("Failed")
        ));
        assert!(abandoned[0].failure_unseen);

        let mut running = vec![interrupted_task(Some("plan-3-0"))];
        assert!(apply_review_resolution(
            &mut running,
            &resolution(Some("plan-3-0"), ReviewChoice::StillRunning)
        ));
        assert!(running[0].adopted);
        assert!(matches!(
            running[0].turns.last(),
            Some(Turn::Agent {
                interrupted: true,
                status: Some(status),
                ..
            }) if status.contains("still running")
        ));
        assert!(!running[0].failure_unseen);
        // An adopted task ignores a repeated/residual verdict.
        assert!(!apply_review_resolution(
            &mut running,
            &resolution(Some("plan-3-0"), ReviewChoice::StillRunning)
        ));

        // No plan link, unknown item, or a settled turn: no writeback.
        let mut unrelated = vec![interrupted_task(Some("plan-4-0"))];
        assert!(!apply_review_resolution(
            &mut unrelated,
            &resolution(None, ReviewChoice::ConfirmedExited)
        ));
        assert!(!apply_review_resolution(
            &mut unrelated,
            &resolution(Some("plan-9-9"), ReviewChoice::ConfirmedExited)
        ));
        assert!(matches!(
            unrelated[0].turns.last(),
            Some(Turn::Agent { interrupted: true, .. })
        ));
    }

    /// The ACP session id used to continue/load a session must survive a
    /// restart; a task saved before the field existed still loads as `None`.
    #[test]
    fn acp_session_id_round_trips_through_state_save_and_load() {
        let _serial = test_freeze_serial();
        struct EnvGuard(Option<std::ffi::OsString>);
        impl Drop for EnvGuard {
            fn drop(&mut self) {
                match self.0.take() {
                    Some(value) => std::env::set_var("EB_STATE", value),
                    None => std::env::remove_var("EB_STATE"),
                }
            }
        }
        let _guard = EnvGuard(std::env::var_os("EB_STATE"));
        let dir = std::env::temp_dir().join(format!(
            "eb-state-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|time| time.as_nanos())
                .unwrap_or(0)
        ));
        let task_path = dir.join("tasks.json");
        std::env::set_var("EB_STATE", &task_path);
        let mut app = crate::model::App::new();
        app.workspaces.push(crate::model::Workspace {
            id: "ws-b".into(),
            name: "Workspace B".into(),
            root: "/tmp/ws-b".into(),
            created_at: 0,
            updated_at: 0,
            state: crate::model::WorkspaceState::Kept,
        });
        let index = app.begin_task("continue me").unwrap();
        app.tasks[index].acp_session_id = Some("sess_persisted".into());
        app.tasks[index].workspace_id = Some("ws-b".into());
        app.tasks[index].last_workspace_id = Some("ws-a".into());
        app.tasks[index].session_rebuilt = false;
        let store = std::rc::Rc::new(std::cell::RefCell::new(app));
        save(&store);
        drop(store);
        let loaded = load();
        assert_eq!(loaded.tasks.len(), 1);
        assert_eq!(loaded.tasks[0].acp_session_id.as_deref(), Some("sess_persisted"));
        assert_eq!(loaded.tasks[0].workspace_id.as_deref(), Some("ws-b"));
        assert_eq!(loaded.tasks[0].last_workspace_id.as_deref(), Some("ws-a"));
        assert!(
            loaded.tasks[0].session_rebuilt,
            "restored tasks have no live ACP session process"
        );
        let written = std::fs::read_to_string(&task_path).unwrap();
        assert!(written.contains("\"acp_session_id\": \"sess_persisted\""), "{written}");
        assert!(written.contains("\"last_workspace_id\": \"ws-a\""), "{written}");
        assert!(
            !written.contains("session_rebuilt"),
            "runtime-only rebuild flag must not persist: {written}"
        );

        // A legacy `tasks.json` without the key has no session to continue.
        std::fs::write(
            &task_path,
            r#"[{"title":"legacy","turns":[]}]"#,
        )
        .unwrap();
        let legacy = load();
        assert_eq!(legacy.tasks.len(), 1);
        assert_eq!(legacy.tasks[0].acp_session_id, None);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Transcripts saved before `collapsed` existed, and ones saved mid-stream,
    /// reopen with the reasoning folded.
    #[test]
    fn a_restored_thought_is_folded() {
        let raw = r#"[{
            "Agent": {
                "name": "EvoBuddy",
                "status": null,
                "blocks": [{ "Thought": { "text": "because" } }],
                "streaming": true
            }
        }]"#;
        let mut turns: Vec<Turn> = serde_json::from_str(raw).unwrap();
        fold_restored_thoughts(&mut turns);
        assert!(matches!(
            &turns[0],
            Turn::Agent { blocks, .. }
                if matches!(
                    &blocks[0],
                    crate::model::Block::Thought { text, collapsed: true } if text == "because"
                )
        ));
    }

    /// The persisted shape whitelists fields: a task carrying a file
    /// registry and a reading snapshot still serializes neither — a restart
    /// keeps no artifact bytes (issue #54, 「重启不保留」).
    #[test]
    fn persisted_tasks_carry_no_registry_or_snapshot() {
        let mut app = crate::model::App::new();
        let task = app.begin_task("read it").unwrap();
        app.tasks[task].reading = Some(eb_api::reading::Reading {
            path: "/tmp/secret.txt".into(),
            label: "secret.txt".into(),
            status: eb_api::reading::ReadStatus::Ready,
            detail: None,
            snapshot: Some(eb_api::reading::Snapshot {
                bytes: b"secret bytes".to_vec(),
                truncated: false,
                version: 42,
                intent: eb_api::reading::ReadIntent::Explicit,
                object: None,
                stamp: None,
                file_size: 12,
                image: None,
                pdf: None,
                office: None,
                web: None,
            }),
            pending_update: true,
            object_replaced: false,
            pinned: true,
            last_viewed: 7,
            snapshot_clock: 0,
            aux_bytes: 0,
        });
        let value = task_json(&app.tasks[task]);
        let object = value.as_object().unwrap();
        for key in ["files", "reading", "snapshot", "registry"] {
            assert!(object.get(key).is_none(), "persisted task leaked {key}");
        }
        assert!(!serde_json::to_string(&value)
            .unwrap()
            .contains("secret bytes"));
    }

    fn temp_dir(name: &str) -> PathBuf {
        let stamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!(
            "evobuddy-state-{name}-{}-{stamp}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn save_persists_adopted_and_leaves_no_temporary_files() {
        let dir = temp_dir("adopted-save");
        let task_path = dir.join("tasks.json");
        let workspaces_path = dir.join("workspaces.json");
        let mut app = crate::model::App::new();
        let index = app.begin_task("adopted run").unwrap();
        app.tasks[index].adopted = true;
        let store = crate::model::store(app);
        save_to(&store, &task_path, &workspaces_path);

        let loaded = load_readable_from(&task_path, &workspaces_path).unwrap();
        assert_eq!(loaded.tasks.len(), 1);
        assert!(loaded.tasks[0].adopted);

        let mut names: Vec<String> = std::fs::read_dir(&dir)
            .unwrap()
            .map(|entry| entry.unwrap().file_name().to_string_lossy().to_string())
            .collect();
        names.sort();
        assert_eq!(names, vec!["tasks.json", "workspaces.json"]);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn truncated_tasks_json_is_refused_instead_of_empty_history() {
        let dir = temp_dir("corrupt-load");
        let task_path = dir.join("tasks.json");
        let workspaces_path = dir.join("workspaces.json");
        // A crash during a non-atomic write leaves this prefix behind.
        std::fs::write(&task_path, r#"[{"title":"Finished task","turns":"#).unwrap();
        let error = match load_readable_from(&task_path, &workspaces_path) {
            Ok(_) => panic!("a truncated tasks.json must be refused"),
            Err(error) => error,
        };
        assert!(error.contains("not valid JSON"), "{error}");
        assert!(load_from_paths(&task_path, &workspaces_path).tasks.is_empty());

        std::fs::write(&task_path, r#"[{"title":"Finished task","turns":[]}]"#).unwrap();
        let loaded = load_readable_from(&task_path, &workspaces_path).unwrap();
        assert_eq!(loaded.tasks.len(), 1);
        assert_eq!(loaded.tasks[0].title, "Finished task");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn a_failed_atomic_save_keeps_the_previous_tasks_file() {
        use std::os::unix::fs::PermissionsExt;
        let dir = temp_dir("failed-save");
        let task_path = dir.join("tasks.json");
        let workspaces_path = dir.join("workspaces.json");
        let mut app = crate::model::App::new();
        let index = app.begin_task("already saved").unwrap();
        app.tasks[index].adopted = true;
        let store = crate::model::store(app);
        save_to(&store, &task_path, &workspaces_path);
        let before = std::fs::read(&task_path).unwrap();

        let original = std::fs::metadata(&dir).unwrap().permissions();
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o555)).unwrap();
        // Save a different store while the directory cannot accept a temp file.
        let mut replacement = crate::model::App::new();
        let index = replacement.begin_task("replacement").unwrap();
        replacement.tasks[index].adopted = true;
        let replacement = crate::model::store(replacement);
        save_to(&replacement, &task_path, &workspaces_path);
        let after = std::fs::read(&task_path).unwrap();
        std::fs::set_permissions(&dir, original).unwrap();
        assert_eq!(
            before, after,
            "a failed atomic save must leave the previous complete tasks.json intact"
        );
        let loaded = load_readable_from(&task_path, &workspaces_path).unwrap();
        assert_eq!(loaded.tasks[0].title, "already saved");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn save_checked_reports_the_exact_flushed_state_digest() {
        let dir = temp_dir("checked-save");
        let task_path = dir.join("tasks.json");
        let workspaces_path = dir.join("workspaces.json");
        let mut app = crate::model::App::new();
        let index = app.begin_task("flushed before transfer").unwrap();
        app.tasks[index].adopted = true;
        let store = crate::model::store(app);
        let evidence = save_checked_to(&store, &task_path, &workspaces_path).unwrap();
        assert_eq!(evidence.state_path, task_path.to_string_lossy());
        let bytes = std::fs::read(&task_path).unwrap();
        use sha2::{Digest, Sha256};
        let actual = format!("sha256:{:x}", Sha256::digest(&bytes));
        assert_eq!(evidence.state_sha256, actual);
        let parsed: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(parsed[0]["title"], "flushed before transfer");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&task_path).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600, "flushed state must stay private");
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    struct FreezeRelease;
    impl Drop for FreezeRelease {
        fn drop(&mut self) {
            end_transfer_freeze();
        }
    }

    #[test]
    fn transfer_freeze_blocks_ui_state_mutations_and_allows_exactly_one_flush() {
        let _serial = test_freeze_serial();
        let dir = std::env::temp_dir().join(format!(
            "eb-state-freeze-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|time| time.as_nanos())
                .unwrap_or(0)
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let task_path = dir.join("tasks.json");
        let workspaces_path = dir.join("workspaces.json");
        let mut app = crate::model::App::new();
        let index = app.begin_task("frozen task").unwrap();
        app.tasks[index].title = "frozen task".into();
        let store = std::rc::Rc::new(std::cell::RefCell::new(app));

        begin_transfer_freeze_paths(task_path.clone(), workspaces_path.clone()).unwrap();
        let _release = FreezeRelease;
        assert!(transfer_freeze_active());

        // Normal UI state saves are refused while the freeze is held.
        let blocked = save_checked_to(&store, &task_path, &workspaces_path).unwrap_err();
        assert!(blocked.contains("blocked"), "{blocked}");
        assert!(!task_path.exists());
        assert!(save_to_checked(&store, &task_path, &workspaces_path)
            .unwrap_err()
            .contains("blocked"));
        assert!(with_unfrozen(|| 7).is_err());

        // The one-shot privileged flush lands the frozen snapshot.
        let evidence = save_transfer_flush_to(&store, &task_path, &workspaces_path).unwrap();
        let flushed = std::fs::read(&task_path).unwrap();
        assert_eq!(
            evidence.state_sha256,
            format!("sha256:{}", {
                use sha2::{Digest, Sha256};
                let digest = Sha256::digest(&flushed);
                let mut hex = String::new();
                for byte in digest {
                    use std::fmt::Write as _;
                    let _ = write!(&mut hex, "{byte:02x}");
                }
                hex
            })
        );

        // Post-flush UI mutation and a second flush are both refused.
        store.borrow_mut().tasks[index].title = "mutated after flush".into();
        let blocked = save_checked_to(&store, &task_path, &workspaces_path).unwrap_err();
        assert!(blocked.contains("blocked"), "{blocked}");
        let second = save_transfer_flush_to(&store, &task_path, &workspaces_path).unwrap_err();
        assert!(second.contains("already"), "{second}");
        assert_eq!(std::fs::read(&task_path).unwrap(), flushed);
        assert!(!with_unfrozen(|| 7).is_ok());

        // Releasing the freeze reopens normal writes.
        drop(_release);
        assert!(!transfer_freeze_active());
        save_checked_to(&store, &task_path, &workspaces_path).unwrap();
        let saved = std::fs::read_to_string(&task_path).unwrap();
        assert!(saved.contains("mutated after flush"), "{saved}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn transfer_flush_refuses_without_active_freeze_and_wrong_paths() {
        let _serial = test_freeze_serial();
        let dir = std::env::temp_dir().join(format!(
            "eb-state-freeze-none-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|time| time.as_nanos())
                .unwrap_or(0)
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let task_path = dir.join("tasks.json");
        let workspaces_path = dir.join("workspaces.json");
        let store = std::rc::Rc::new(std::cell::RefCell::new(crate::model::App::new()));
        assert!(save_transfer_flush_to(&store, &task_path, &workspaces_path)
            .unwrap_err()
            .contains("active freeze"));

        begin_transfer_freeze_paths(task_path.clone(), workspaces_path.clone()).unwrap();
        let _release = FreezeRelease;
        assert!(begin_transfer_freeze_paths(task_path.clone(), workspaces_path.clone())
            .unwrap_err()
            .contains("already active"));
        let other = dir.join("other-tasks.json");
        assert!(save_transfer_flush_to(&store, &other, &workspaces_path)
            .unwrap_err()
            .contains("do not match"));
        assert!(!other.exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

}
