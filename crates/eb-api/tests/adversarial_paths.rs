//! Adversarial tests reproducing the two external-review bypass paths:
//! (a) symlink retarget after first read leaks outside content via
//! 「查看新版」; (b) a granted external file swapped behind the app's back
//! is re-read on the grant's stale cache. Both must now be refused.

use std::fs;
use std::path::{Path, PathBuf};

use eb_api::files::{FileAction, FileTouch};
use eb_api::model::{App, Workspace, WorkspaceState};
use eb_api::reading::{FsBackend, ReadIntent, ReadStatus, SnapshotBudget};

struct TempDir(PathBuf);
impl TempDir {
    fn new(tag: &str) -> Self {
        let dir = std::env::temp_dir().join(format!("eb-adv-{tag}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        TempDir(dir)
    }
    fn path(&self) -> &Path {
        &self.0
    }
}
impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn app_with_workspace(root: &Path, budget: SnapshotBudget) -> (App, usize) {
    let mut app = App::new();
    app.read_budget = budget;
    app.workspaces.push(Workspace {
        id: "w".into(),
        name: "w".into(),
        root: root.display().to_string(),
        created_at: 0,
        updated_at: 0,
        state: WorkspaceState::Kept,
    });
    let task = app.begin_task("t").unwrap();
    app.tasks[task].workspace_id = Some("w".into());
    (app, task)
}

fn register(app: &mut App, task: usize, root: &Path, name: &str, action: FileAction) {
    app.tasks[task].files.report(
        root,
        &FileTouch {
            path: name.to_string(),
            action,
        },
    );
}

/// Canonicalize a path for registry calls that take absolute paths.
fn files_canonicalized(path: &Path) -> PathBuf {
    path.canonicalize().unwrap_or_else(|_| path.to_path_buf())
}

/// Register an absolute, outside-workspace path by reporting it against
/// its own directory as root.
fn register_outside(app: &mut App, task: usize, canonical: &Path, action: FileAction) {
    let name = canonical.file_name().unwrap().to_string_lossy().to_string();
    register(
        app,
        task,
        canonical.parent().unwrap(),
        &name,
        action,
    );
}

fn snapshot_text(app: &App, task: usize) -> String {
    String::from_utf8(
        app.reading(task)
            .unwrap()
            .snapshot
            .as_ref()
            .unwrap()
            .bytes
            .clone(),
    )
    .unwrap()
}

/// Review bypass (a): in-workspace file read, then the original renamed
/// away and a symlink to an outside secret left at the same path. A
/// reload must judge the live target, not the lexical path.
#[cfg(unix)]
#[test]
fn symlink_retarget_reload_never_shows_outside_content() {
    let temp = TempDir::new("retarget");
    let outside = TempDir::new("retarget-out");
    fs::write(outside.path().join("secret.txt"), "OUTSIDE SECRET").unwrap();

    let file = temp.path().join("doc.txt");
    fs::write(&file, "workspace body").unwrap();

    let (mut app, task) = app_with_workspace(temp.path(), SnapshotBudget::default());
    register(&mut app, task, temp.path(), "doc.txt", FileAction::Write);
    let status = app
        .open_reading(task, &file, ReadIntent::Explicit, &FsBackend)
        .unwrap();
    assert_eq!(status, ReadStatus::Ready);
    assert_eq!(snapshot_text(&app, task), "workspace body");

    // The attack: original renamed away, symlink left in its place.
    fs::rename(&file, temp.path().join("doc.txt.moved")).unwrap();
    #[cfg(unix)]
    std::os::unix::fs::symlink(outside.path().join("secret.txt"), &file).unwrap();

    let status = app.view_reading_latest(task, &FsBackend);
    if let Some(ReadStatus::Ready) = status {
        let shown = snapshot_text(&app, task);
        assert!(
            !shown.contains("OUTSIDE SECRET"),
            "bypass: outside content displayed via retargeted symlink: {shown:?}"
        );
    }
    // Whatever the exact refusal status, no outside bytes may be shown.
    let shown = snapshot_text(&app, task);
    assert!(!shown.contains("OUTSIDE SECRET"));
}

/// Review bypass (b): an authorized OUTSIDE-workspace file is deleted
/// and recreated with NO observation in between; the grant must not
/// carry to the new object. `ObjectId` includes btime, so the recreated
/// object differs even when the filesystem recycles the inode — the
/// reload refuses and the grant is revoked on the spot.
#[test]
fn swapped_external_file_requires_fresh_grant() {
    let temp = TempDir::new("swap");
    // The workspace is an empty sibling dir; the file is outside it.
    let outside = TempDir::new("swap-out");
    let file = outside.path().join("ext.txt");
    fs::write(&file, "GRANTED ORIGINAL").unwrap();

    let (mut app, task) = app_with_workspace(temp.path(), SnapshotBudget::default());
    let canonical = files_canonicalized(&file);
    register_outside(&mut app, task, &canonical, FileAction::Write);
    // Outside the workspace: needs an explicit grant.
    app.grant_artifact_file(task, &canonical);
    let status = app
        .open_reading(task, &canonical, ReadIntent::Explicit, &FsBackend)
        .unwrap();
    assert_eq!(status, ReadStatus::Ready);
    assert_eq!(snapshot_text(&app, task), "GRANTED ORIGINAL");

    // Swap the file behind the app's back with NO observation in
    // between: the recreated object's id (btime included) differs from
    // the granted one even when the inode is reused, so the reload must
    // refuse and the grant be revoked.
    fs::remove_file(&file).unwrap();
    fs::write(&file, "UNGRANTED REPLACEMENT").unwrap();

    let status = app.view_reading_latest(task, &FsBackend);
    assert_eq!(
        status,
        Some(ReadStatus::Unauthorized),
        "a replaced granted file must refuse the reload"
    );
    assert!(!snapshot_text(&app, task).contains("UNGRANTED REPLACEMENT"));
    assert!(app.external_open_target(task).is_err());
}

/// Review fix 1 regression: after an observed replacement revokes the
/// grant, re-authorizing must anchor the NEW object — a stale pre-swap
/// stamp or state must not veto it — and the next open reads the new
/// content as Ready.
#[test]
fn regrant_after_observed_replacement_reads_the_new_object() {
    let temp = TempDir::new("regrant");
    let outside = TempDir::new("regrant-out");
    let file = outside.path().join("ext.txt");
    fs::write(&file, "V1 CONTENT").unwrap();

    let (mut app, task) = app_with_workspace(temp.path(), SnapshotBudget::default());
    let canonical = files_canonicalized(&file);
    register_outside(&mut app, task, &canonical, FileAction::Write);
    assert!(app.grant_artifact_file(task, &canonical));
    let status = app
        .open_reading(task, &canonical, ReadIntent::Explicit, &FsBackend)
        .unwrap();
    assert_eq!(status, ReadStatus::Ready);
    assert_eq!(snapshot_text(&app, task), "V1 CONTENT");

    // Observed delete + recreate: Replaced, grant revoked.
    fs::remove_file(&file).unwrap();
    app.refresh_artifact_files(task);
    fs::write(&file, "V2 CONTENT").unwrap();
    app.refresh_artifact_files(task);

    // Re-grant anchors the object now on disk; an explicit open reads
    // the new content (「查看新版」 keeps the old snapshot by design).
    assert!(app.grant_artifact_file(task, &canonical));
    // The re-anchored grant survives further probes — no dead loop back
    // to Replaced on the next refresh.
    app.refresh_artifact_files(task);
    let status = app
        .open_reading(task, &canonical, ReadIntent::Explicit, &FsBackend)
        .unwrap();
    assert_eq!(status, ReadStatus::Ready);
    assert_eq!(snapshot_text(&app, task), "V2 CONTENT");
}

/// A dangling symlink at the reading path must not pass the lenient
/// canonicalize fallback on reload.
#[cfg(unix)]
#[test]
fn dangling_symlink_reload_is_refused() {
    let temp = TempDir::new("dangling");
    let file = temp.path().join("doc.txt");
    fs::write(&file, "body").unwrap();

    let (mut app, task) = app_with_workspace(temp.path(), SnapshotBudget::default());
    register(&mut app, task, temp.path(), "doc.txt", FileAction::Write);
    let status = app
        .open_reading(task, &file, ReadIntent::Explicit, &FsBackend)
        .unwrap();
    assert_eq!(status, ReadStatus::Ready);

    fs::remove_file(&file).unwrap();
    std::os::unix::fs::symlink(temp.path().join("not-there.txt"), &file).unwrap();

    let status = app.view_reading_latest(task, &FsBackend);
    assert_ne!(status, Some(ReadStatus::Ready), "dangling symlink reload must refuse");
    // Old snapshot bytes stay on screen.
    assert_eq!(snapshot_text(&app, task), "body");
}
