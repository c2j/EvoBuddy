//! Adversarial tests reproducing the two external-review bypass paths:
//! (a) symlink retarget after first read leaks outside content via
//! 「查看新版」; (b) a granted external file swapped behind the app's back
//! is re-read on the grant's stale cache. Both must now be refused.

use std::fs;
use std::path::{Path, PathBuf};

use eb_api::files::{FileAction, FileTouch, ObjectState};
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

/// Object state of the registry entry for `path`.
fn entry_state(app: &App, task: usize, path: &Path) -> ObjectState {
    app.tasks[task]
        .files
        .entries()
        .iter()
        .find(|entry| entry.path == path)
        .expect("the path is registered")
        .state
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

/// Review fix 2 (round 4): an UNOBSERVED swap must mark the entry
/// `Replaced` at the first refused reload. Otherwise 「查看新版」 clicked
/// a second time — the shell callback does not refresh the registry
/// first — degrades to "never authorized", and the Files row keeps
/// showing `Present`.
#[test]
fn unobserved_swap_stays_replaced_across_reloads() {
    let temp = TempDir::new("repeat-reload");
    let outside = TempDir::new("repeat-reload-out");
    let file = outside.path().join("ext.txt");
    fs::write(&file, "GRANTED ORIGINAL").unwrap();

    let (mut app, task) = app_with_workspace(temp.path(), SnapshotBudget::default());
    let canonical = files_canonicalized(&file);
    register_outside(&mut app, task, &canonical, FileAction::Write);
    assert!(app.grant_artifact_file(task, &canonical));
    let status = app
        .open_reading(task, &canonical, ReadIntent::Explicit, &FsBackend)
        .unwrap();
    assert_eq!(status, ReadStatus::Ready);

    // Deleted and recreated with NO observation in between.
    fs::remove_file(&file).unwrap();
    fs::write(&file, "UNGRANTED REPLACEMENT").unwrap();

    let first = app.view_reading_latest(task, &FsBackend);
    assert_eq!(first, Some(ReadStatus::Unauthorized));
    let detail = app.reading(task).unwrap().detail.clone().unwrap_or_default();
    assert!(detail.contains("replaced"), "first detail was: {detail}");
    assert_eq!(entry_state(&app, task, &canonical), ObjectState::Replaced);

    // Second 「查看新版」, still no refresh in between: same replacement
    // notice, never "outside the workspace", entry still Replaced.
    let second = app.view_reading_latest(task, &FsBackend);
    assert_eq!(second, Some(ReadStatus::Unauthorized));
    let detail = app.reading(task).unwrap().detail.clone().unwrap_or_default();
    assert!(detail.contains("replaced"), "second detail was: {detail}");
    assert!(
        !detail.contains("outside the workspace"),
        "second detail degraded: {detail}"
    );
    assert_eq!(entry_state(&app, task, &canonical), ObjectState::Replaced);
    assert!(!snapshot_text(&app, task).contains("UNGRANTED REPLACEMENT"));
}

/// Rewrite `path` in place with `content` and restore its mtime — the
/// object id (same inode, same birth time) and the whole (size, mtime)
/// stamp triple come out identical, which is what `touch -r` gives an
/// attacker on a filesystem that reports no btime.
fn rewrite_restoring_mtime(path: &Path, content: &[u8]) {
    let mtime = fs::metadata(path).unwrap().modified().unwrap();
    fs::write(path, content).unwrap();
    fs::File::options()
        .write(true)
        .open(path)
        .unwrap()
        .set_modified(mtime)
        .unwrap();
}

/// Review fix 4 (round 4): on a weak-identity platform (`btime == 0`)
/// the object id cannot prove a recreate and the stamp is forgeable, so
/// the read path byte-compares the fresh read against the snapshot's
/// content version. A same-size, mtime-restored replacement with
/// different bytes must cost the grant.
#[test]
fn weak_identity_same_stamp_swap_with_new_bytes_needs_a_fresh_grant() {
    let temp = TempDir::new("weak-swap");
    let outside = TempDir::new("weak-swap-out");
    let file = outside.path().join("ext.txt");
    fs::write(&file, "AAAA").unwrap();

    let (mut app, task) = app_with_workspace(temp.path(), SnapshotBudget::default());
    app.force_weak_identity = true;
    let canonical = files_canonicalized(&file);
    register_outside(&mut app, task, &canonical, FileAction::Write);
    assert!(app.grant_artifact_file(task, &canonical));
    let status = app
        .open_reading(task, &canonical, ReadIntent::Explicit, &FsBackend)
        .unwrap();
    assert_eq!(status, ReadStatus::Ready);
    assert_eq!(snapshot_text(&app, task), "AAAA");

    // Same size, same mtime, same object id — only the bytes differ.
    rewrite_restoring_mtime(&file, b"BBBB");

    let status = app.view_reading_latest(task, &FsBackend);
    assert_eq!(
        status,
        Some(ReadStatus::Unauthorized),
        "a forged-stamp swap must not read through the old grant"
    );
    let detail = app.reading(task).unwrap().detail.clone().unwrap_or_default();
    assert!(detail.contains("replaced"), "detail was: {detail}");
    assert!(
        !snapshot_text(&app, task).contains("BBBB"),
        "the replacement bytes must not be shown"
    );
    assert!(app.external_open_target(task).is_err());
    assert_eq!(entry_state(&app, task, &canonical), ObjectState::Replaced);
}

/// The other half of fix 4: byte-identical content passes the compare —
/// a same-content swap carries no new information, so refusing it would
/// only cost the user a pointless re-authorization.
#[test]
fn weak_identity_identical_bytes_reload_keeps_the_grant() {
    let temp = TempDir::new("weak-same");
    let outside = TempDir::new("weak-same-out");
    let file = outside.path().join("ext.txt");
    fs::write(&file, "AAAA").unwrap();

    let (mut app, task) = app_with_workspace(temp.path(), SnapshotBudget::default());
    app.force_weak_identity = true;
    let canonical = files_canonicalized(&file);
    register_outside(&mut app, task, &canonical, FileAction::Write);
    assert!(app.grant_artifact_file(task, &canonical));
    let status = app
        .open_reading(task, &canonical, ReadIntent::Explicit, &FsBackend)
        .unwrap();
    assert_eq!(status, ReadStatus::Ready);

    rewrite_restoring_mtime(&file, b"AAAA");

    let status = app.view_reading_latest(task, &FsBackend);
    assert_eq!(status, Some(ReadStatus::Ready));
    assert_eq!(snapshot_text(&app, task), "AAAA");
    assert!(app.external_open_target(task).is_ok());
}

/// Review fix 1 (round 5, probe 4): the Files row click and the tool row
/// go through `open_reading`, which used to skip the weak-identity
/// byte-compare entirely — the replacement bytes were read under the old
/// grant and `external_open_target` let the swapped file through.
#[test]
fn weak_identity_row_click_cannot_bypass_the_byte_compare() {
    let temp = TempDir::new("weak-row");
    let outside = TempDir::new("weak-row-out");
    let file = outside.path().join("ext.txt");
    fs::write(&file, "AAAA").unwrap();

    let (mut app, task) = app_with_workspace(temp.path(), SnapshotBudget::default());
    app.force_weak_identity = true;
    let canonical = files_canonicalized(&file);
    register_outside(&mut app, task, &canonical, FileAction::Write);
    assert!(app.grant_artifact_file(task, &canonical));
    let status = app
        .open_reading(task, &canonical, ReadIntent::Explicit, &FsBackend)
        .unwrap();
    assert_eq!(status, ReadStatus::Ready);
    assert_eq!(snapshot_text(&app, task), "AAAA");

    // Same size, mtime restored: only the bytes give the swap away.
    rewrite_restoring_mtime(&file, b"BBBB");

    // Exactly what the row click does: refresh, then an explicit open.
    app.refresh_artifact_files(task);
    let status = app
        .open_reading(task, &canonical, ReadIntent::Explicit, &FsBackend)
        .unwrap();
    assert_eq!(
        status,
        ReadStatus::Unauthorized,
        "an explicit open must not read a weak-identity swap through the old grant"
    );
    assert!(
        !snapshot_text(&app, task).contains("BBBB"),
        "the replacement bytes must not be shown"
    );
    assert_eq!(entry_state(&app, task, &canonical), ObjectState::Replaced);
    assert!(app.external_open_target(task).is_err());
}

/// Review fix 2 (round 5, probe 5): content that exists but cannot be
/// displayed (non-UTF-8, corrupt or oversized image) used to return
/// before the compare, leaving the grant — and the external open — on
/// the replaced file.
#[test]
fn weak_identity_undisplayable_swap_revokes_the_grant() {
    let temp = TempDir::new("weak-binary");
    let outside = TempDir::new("weak-binary-out");
    let file = outside.path().join("ext.txt");
    fs::write(&file, "AAAA").unwrap();

    let (mut app, task) = app_with_workspace(temp.path(), SnapshotBudget::default());
    app.force_weak_identity = true;
    let canonical = files_canonicalized(&file);
    register_outside(&mut app, task, &canonical, FileAction::Write);
    assert!(app.grant_artifact_file(task, &canonical));
    let status = app
        .open_reading(task, &canonical, ReadIntent::Explicit, &FsBackend)
        .unwrap();
    assert_eq!(status, ReadStatus::Ready);

    // Same size, mtime restored, bytes that are not UTF-8 and not an
    // image: the read fails to produce a snapshot at all.
    rewrite_restoring_mtime(&file, &[0xff, 0xfe, 0xfd, 0xfc]);

    let status = app.view_reading_latest(task, &FsBackend);
    assert_eq!(
        status,
        Some(ReadStatus::Unauthorized),
        "undisplayable replacement content must not keep the grant"
    );
    assert_eq!(entry_state(&app, task, &canonical), ObjectState::Replaced);
    assert!(app.external_open_target(task).is_err());
    // The bytes read while authorized stay on screen.
    assert_eq!(snapshot_text(&app, task), "AAAA");

    // A later refresh cannot quietly hand the row back to `Present` —
    // weak identity has no object id to prove the file is unchanged.
    app.refresh_artifact_files(task);
    assert_eq!(entry_state(&app, task, &canonical), ObjectState::Replaced);
    assert!(app.external_open_target(task).is_err());
}

/// Re-authorizing acknowledges what is on disk NOW, so it resets the
/// content baseline: without that the freshly granted read would be
/// refused against the pre-revocation snapshot forever.
#[test]
fn weak_identity_regrant_resets_the_content_baseline() {
    let temp = TempDir::new("weak-regrant");
    let outside = TempDir::new("weak-regrant-out");
    let file = outside.path().join("ext.txt");
    fs::write(&file, "AAAA").unwrap();

    let (mut app, task) = app_with_workspace(temp.path(), SnapshotBudget::default());
    app.force_weak_identity = true;
    let canonical = files_canonicalized(&file);
    register_outside(&mut app, task, &canonical, FileAction::Write);
    assert!(app.grant_artifact_file(task, &canonical));
    app.open_reading(task, &canonical, ReadIntent::Explicit, &FsBackend);

    rewrite_restoring_mtime(&file, b"BBBB");
    assert_eq!(
        app.view_reading_latest(task, &FsBackend),
        Some(ReadStatus::Unauthorized)
    );

    // Re-grant, then open: the new content is what was authorized.
    assert!(app.grant_artifact_file(task, &canonical));
    let status = app
        .open_reading(task, &canonical, ReadIntent::Explicit, &FsBackend)
        .unwrap();
    assert_eq!(status, ReadStatus::Ready, "re-grant must not dead-loop");
    assert_eq!(snapshot_text(&app, task), "BBBB");
    // And the new snapshot is now the baseline: re-reading it is fine.
    assert_eq!(
        app.view_reading_latest(task, &FsBackend),
        Some(ReadStatus::Ready)
    );
}

/// Review fix 3 (round 5, probe 3): a workspace file swapped behind the
/// app's back must read as `Replaced` on the row immediately — not only
/// after the next `refresh_artifact_files`.
#[test]
fn unobserved_workspace_swap_marks_the_entry_replaced_without_a_refresh() {
    let temp = TempDir::new("ws-swap");
    let file = temp.path().join("doc.txt");
    fs::write(&file, "WS-ORIGINAL").unwrap();

    let (mut app, task) = app_with_workspace(temp.path(), SnapshotBudget::default());
    let canonical = files_canonicalized(&file);
    register(&mut app, task, temp.path(), "doc.txt", FileAction::Write);
    let status = app
        .open_reading(task, &file, ReadIntent::Explicit, &FsBackend)
        .unwrap();
    assert_eq!(status, ReadStatus::Ready);
    assert_eq!(snapshot_text(&app, task), "WS-ORIGINAL");

    // Unobserved delete + recreate.
    fs::remove_file(&file).unwrap();
    fs::write(&file, "WS-REPLACED").unwrap();

    let status = app.view_reading_latest(task, &FsBackend);
    assert_eq!(status, Some(ReadStatus::Ready), "the old snapshot is kept");
    let detail = app.reading(task).unwrap().detail.clone().unwrap_or_default();
    assert!(detail.contains("replaced"), "detail was: {detail}");
    assert_eq!(entry_state(&app, task, &canonical), ObjectState::Replaced);
    assert!(app.external_open_target(task).is_err());
    assert_eq!(snapshot_text(&app, task), "WS-ORIGINAL");

    // A refresh agrees — the probe sees a different object.
    app.refresh_artifact_files(task);
    assert_eq!(entry_state(&app, task, &canonical), ObjectState::Replaced);
}

/// Review fix 1 (round 6, probe B): the weak-identity baseline used to
/// live on the task's single reading slot, so looking at any other file
/// dropped it — and the next row click read the swapped bytes under the
/// old grant and whitewashed them as the new baseline.
#[test]
fn weak_identity_baseline_survives_viewing_another_file() {
    let temp = TempDir::new("weak-nav");
    let outside = TempDir::new("weak-nav-out");
    let file = outside.path().join("ext.txt");
    fs::write(&file, "AAAA").unwrap();
    let notes = temp.path().join("notes.txt");
    fs::write(&notes, "workspace notes").unwrap();

    let (mut app, task) = app_with_workspace(temp.path(), SnapshotBudget::default());
    app.force_weak_identity = true;
    let canonical = files_canonicalized(&file);
    register_outside(&mut app, task, &canonical, FileAction::Write);
    register(&mut app, task, temp.path(), "notes.txt", FileAction::Write);
    assert!(app.grant_artifact_file(task, &canonical));
    let status = app
        .open_reading(task, &canonical, ReadIntent::Explicit, &FsBackend)
        .unwrap();
    assert_eq!(status, ReadStatus::Ready);
    assert_eq!(snapshot_text(&app, task), "AAAA");

    // Ordinary navigation: the reading slot now holds another file.
    let status = app
        .open_reading(task, &notes, ReadIntent::Explicit, &FsBackend)
        .unwrap();
    assert_eq!(status, ReadStatus::Ready);

    // Same inode, same size, mtime restored — only the bytes differ.
    rewrite_restoring_mtime(&file, b"BBBB");

    // Row click: refresh, then an explicit open.
    app.refresh_artifact_files(task);
    let status = app
        .open_reading(task, &canonical, ReadIntent::Explicit, &FsBackend)
        .unwrap();
    assert_eq!(
        status,
        ReadStatus::Unauthorized,
        "navigation must not hand a swapped file back its old grant"
    );
    assert_eq!(entry_state(&app, task, &canonical), ObjectState::Replaced);
    assert!(app.external_open_target(task).is_err());
    let reading = app.reading(task).unwrap();
    assert_eq!(reading.path, canonical);
    assert!(
        reading.snapshot.is_none(),
        "the replacement bytes must not be shown"
    );

    // And the swap stays refused — it was not whitewashed into a baseline.
    assert_eq!(
        app.view_reading_latest(task, &FsBackend),
        Some(ReadStatus::Unauthorized)
    );
}

/// Review fix (round 7, probe P5): a grant whose acknowledged content was
/// not displayable left the entry with no baseline at all, so the
/// weak-identity compare was skipped entirely — a later same-stamp swap to
/// displayable text then read as `Ready` under the old grant, stayed
/// `Present`, and whitewashed itself into the new baseline.
#[test]
fn weak_identity_undisplayable_grant_refuses_a_later_displayable_swap() {
    let temp = TempDir::new("weak-p5");
    let outside = TempDir::new("weak-p5-out");
    let file = outside.path().join("ext.bin");
    fs::write(&file, [0xff, 0xfe, 0xfd, 0xfc]).unwrap();

    let (mut app, task) = app_with_workspace(temp.path(), SnapshotBudget::default());
    app.force_weak_identity = true;
    let canonical = files_canonicalized(&file);
    register_outside(&mut app, task, &canonical, FileAction::Write);
    assert!(app.grant_artifact_file(task, &canonical));

    // The granted bytes are not displayable — nothing to show, and nothing
    // a baseline could be compared against.
    let status = app
        .open_reading(task, &canonical, ReadIntent::Explicit, &FsBackend)
        .unwrap();
    assert_eq!(status, ReadStatus::Unreadable);
    assert!(app.reading(task).unwrap().snapshot.is_none());

    // Same inode, same size, mtime restored — only the bytes give the swap
    // away, and they are now displayable.
    rewrite_restoring_mtime(&file, b"BBBB");

    // Row click: refresh, then an explicit open.
    app.refresh_artifact_files(task);
    let status = app
        .open_reading(task, &canonical, ReadIntent::Explicit, &FsBackend)
        .unwrap();
    assert_eq!(
        status,
        ReadStatus::Unauthorized,
        "a swap out of undisplayable content must not read through the old grant"
    );
    assert_eq!(entry_state(&app, task, &canonical), ObjectState::Replaced);
    assert!(app.external_open_target(task).is_err());
    assert!(
        app.reading(task).unwrap().snapshot.is_none(),
        "the replacement bytes must not be shown"
    );

    // And it stays refused — it was not whitewashed into a baseline.
    assert_eq!(
        app.view_reading_latest(task, &FsBackend),
        Some(ReadStatus::Unauthorized)
    );

    // Re-authorizing the file as it is NOW still works: the undisplayable
    // tag must not dead-loop a legitimate re-grant.
    assert!(app.grant_artifact_file(task, &canonical));
    let status = app
        .open_reading(task, &canonical, ReadIntent::Explicit, &FsBackend)
        .unwrap();
    assert_eq!(status, ReadStatus::Ready, "re-grant must not dead-loop");
    assert_eq!(snapshot_text(&app, task), "BBBB");
}

/// The same hole for a granted image that cannot be shown — an oversized
/// header decodes past the image limit, so the grant binds the
/// undisplayable tag and a later displayable swap is refused.
#[test]
fn weak_identity_undisplayable_image_grant_refuses_a_later_displayable_swap() {
    let temp = TempDir::new("weak-p5-img");
    let outside = TempDir::new("weak-p5-img-out");
    let file = outside.path().join("ext.png");
    // PNG signature + IHDR claiming 40000x40000: far past the decoded-image
    // limit, so nothing displayable comes of the read.
    let mut bytes = b"\x89PNG\r\n\x1a\n".to_vec();
    bytes.extend_from_slice(&13u32.to_be_bytes());
    bytes.extend_from_slice(b"IHDR");
    bytes.extend_from_slice(&40_000u32.to_be_bytes());
    bytes.extend_from_slice(&40_000u32.to_be_bytes());
    bytes.extend_from_slice(&[8, 6, 0, 0, 0]);
    bytes.extend_from_slice(&[0, 0, 0, 0]);
    fs::write(&file, &bytes).unwrap();

    let (mut app, task) = app_with_workspace(temp.path(), SnapshotBudget::default());
    app.force_weak_identity = true;
    let canonical = files_canonicalized(&file);
    register_outside(&mut app, task, &canonical, FileAction::Write);
    assert!(app.grant_artifact_file(task, &canonical));

    let status = app
        .open_reading(task, &canonical, ReadIntent::Explicit, &FsBackend)
        .unwrap();
    assert_eq!(status, ReadStatus::Unreadable);
    assert!(app.reading(task).unwrap().snapshot.is_none());

    // Same size, mtime restored — displayable text where the image was.
    rewrite_restoring_mtime(&file, &vec![b'B'; bytes.len()]);

    app.refresh_artifact_files(task);
    let status = app
        .open_reading(task, &canonical, ReadIntent::Explicit, &FsBackend)
        .unwrap();
    assert_eq!(
        status,
        ReadStatus::Unauthorized,
        "a displayable swap under an undisplayable grant must be refused"
    );
    assert_eq!(entry_state(&app, task, &canonical), ObjectState::Replaced);
    assert!(app.external_open_target(task).is_err());
    assert!(
        app.reading(task).unwrap().snapshot.is_none(),
        "the replacement bytes must not be shown"
    );
    assert_eq!(
        app.view_reading_latest(task, &FsBackend),
        Some(ReadStatus::Unauthorized)
    );
}

/// Review fix (round 8, probe J): the baseline used to be a content
/// version that depends on the read cap, so a 512 KiB agent preview of an
/// unchanged 600 KiB file hashed differently from its 5 MiB baseline and
/// was misread as a replacement — revoking a grant for a file nobody
/// touched. Evidence is compared over the part a read actually covers:
/// unchanged bytes never look replaced, a change inside the read prefix
/// still does.
#[test]
fn weak_identity_agent_preview_of_unchanged_large_file_keeps_the_grant() {
    let temp = TempDir::new("weak-preview");
    let outside = TempDir::new("weak-preview-out");
    let file = outside.path().join("big.txt");
    // More than the agent preview cap, less than the explicit read cap.
    let original = vec![b'A'; 600 * 1024];
    fs::write(&file, &original).unwrap();

    let (mut app, task) = app_with_workspace(temp.path(), SnapshotBudget::default());
    app.force_weak_identity = true;
    let canonical = files_canonicalized(&file);
    register_outside(&mut app, task, &canonical, FileAction::Write);
    assert!(app.grant_artifact_file(task, &canonical));

    // The grant binds its baseline from an explicit (5 MiB) read.
    let status = app
        .open_reading(task, &canonical, ReadIntent::Explicit, &FsBackend)
        .unwrap();
    assert_eq!(status, ReadStatus::Ready);

    // Same bytes, agent preview cap: a truncated preview, not a swap.
    let status = app
        .open_reading(task, &canonical, ReadIntent::AgentPreview, &FsBackend)
        .unwrap();
    assert_eq!(
        status,
        ReadStatus::Truncated,
        "an unchanged file must never be judged replaced, whatever the cap"
    );
    assert_eq!(entry_state(&app, task, &canonical), ObjectState::Present);
    assert!(app.external_open_target(task).is_ok());

    // A change inside the previewed prefix must still be caught.
    let mut swapped = original.clone();
    swapped[100 * 1024] = b'B';
    rewrite_restoring_mtime(&file, &swapped);

    let status = app
        .open_reading(task, &canonical, ReadIntent::AgentPreview, &FsBackend)
        .unwrap();
    assert_eq!(
        status,
        ReadStatus::Unauthorized,
        "a change inside the read prefix must still read as a swap"
    );
    assert_eq!(entry_state(&app, task, &canonical), ObjectState::Replaced);
    assert!(app.external_open_target(task).is_err());
}

/// Review fix (round 9, probe R1): the block comparison used to compare
/// an empty slice when the replacement was shorter than one block, so a
/// 4-byte grant rewritten as 3 bytes read straight through the old grant.
/// An untruncated read covers the whole file and must match exactly.
#[test]
fn weak_identity_shorter_content_swap_is_refused() {
    let temp = TempDir::new("weak-short");
    let outside = TempDir::new("weak-short-out");
    let file = outside.path().join("ext.txt");
    fs::write(&file, "AAAA").unwrap();

    let (mut app, task) = app_with_workspace(temp.path(), SnapshotBudget::default());
    app.force_weak_identity = true;
    let canonical = files_canonicalized(&file);
    register_outside(&mut app, task, &canonical, FileAction::Write);
    assert!(app.grant_artifact_file(task, &canonical));
    let status = app
        .open_reading(task, &canonical, ReadIntent::Explicit, &FsBackend)
        .unwrap();
    assert_eq!(status, ReadStatus::Ready);
    assert_eq!(snapshot_text(&app, task), "AAAA");

    // Same inode, mtime restored, one byte shorter and different.
    rewrite_restoring_mtime(&file, b"BBB");

    let status = app.view_reading_latest(task, &FsBackend);
    assert_eq!(
        status,
        Some(ReadStatus::Unauthorized),
        "a shorter replacement must not read through the old grant"
    );
    assert!(
        !snapshot_text(&app, task).contains("BBB"),
        "the replacement bytes must not be shown"
    );
    assert_eq!(entry_state(&app, task, &canonical), ObjectState::Replaced);
    assert!(app.external_open_target(task).is_err());
}

/// Review fix (round 9, probe R2): the trailing partial block used to be
/// known by hash only, so a change inside it — on a file that also shrank
/// below the acknowledged length — was never compared.
#[test]
fn weak_identity_change_in_the_partial_block_of_a_shorter_file_is_refused() {
    let temp = TempDir::new("weak-partial");
    let outside = TempDir::new("weak-partial-out");
    let file = outside.path().join("big.txt");
    let original = vec![b'A'; 100 * 1024];
    fs::write(&file, &original).unwrap();

    let (mut app, task) = app_with_workspace(temp.path(), SnapshotBudget::default());
    app.force_weak_identity = true;
    let canonical = files_canonicalized(&file);
    register_outside(&mut app, task, &canonical, FileAction::Write);
    assert!(app.grant_artifact_file(task, &canonical));
    let status = app
        .open_reading(task, &canonical, ReadIntent::Explicit, &FsBackend)
        .unwrap();
    assert_eq!(status, ReadStatus::Ready);

    // 70 KiB: one whole block plus a partial one whose first byte — the
    // 65 KiB mark, inside what this read displays — changed.
    let mut swapped = vec![b'A'; 70 * 1024];
    swapped[65 * 1024] = b'B';
    rewrite_restoring_mtime(&file, &swapped);

    let status = app.view_reading_latest(task, &FsBackend);
    assert_eq!(
        status,
        Some(ReadStatus::Unauthorized),
        "a change inside the partial block must not read through the old grant"
    );
    assert_eq!(entry_state(&app, task, &canonical), ObjectState::Replaced);
    assert!(app.external_open_target(task).is_err());
    assert!(app.reading(task).unwrap().snapshot.is_some(), "old bytes stay");
}

/// Review fix (round 9, probes R3/R4): a grant bound by a capped read
/// records a prefix. An unchanged file still previews as `Truncated`, but
/// once the file itself shrinks, an untruncated read covers the whole file
/// and no longer matches what was acknowledged.
#[test]
fn weak_identity_capped_baseline_refuses_a_shrunken_file() {
    let temp = TempDir::new("weak-shrunk");
    let outside = TempDir::new("weak-shrunk-out");
    let file = outside.path().join("huge.txt");
    // Larger than the explicit read cap, so the grant binds a prefix.
    fs::write(&file, vec![b'A'; 6 * 1024 * 1024]).unwrap();

    let (mut app, task) = app_with_workspace(temp.path(), SnapshotBudget::default());
    app.force_weak_identity = true;
    let canonical = files_canonicalized(&file);
    register_outside(&mut app, task, &canonical, FileAction::Write);
    assert!(app.grant_artifact_file(task, &canonical));
    let status = app
        .open_reading(task, &canonical, ReadIntent::Explicit, &FsBackend)
        .unwrap();
    assert_eq!(status, ReadStatus::Truncated);

    // R4: unchanged bytes, agent preview cap — a truncated preview, not a
    // swap.
    let status = app
        .open_reading(task, &canonical, ReadIntent::AgentPreview, &FsBackend)
        .unwrap();
    assert_eq!(
        status,
        ReadStatus::Truncated,
        "an unchanged file must never be judged replaced, whatever the cap"
    );
    assert_eq!(entry_state(&app, task, &canonical), ObjectState::Present);
    assert!(app.external_open_target(task).is_ok());

    // R3: the file itself shrinks, so an explicit read now sees all of it.
    rewrite_restoring_mtime(&file, &vec![b'A'; 1024 * 1024]);

    let status = app
        .open_reading(task, &canonical, ReadIntent::Explicit, &FsBackend)
        .unwrap();
    assert_eq!(
        status,
        ReadStatus::Unauthorized,
        "a file that shrank below the acknowledged prefix is a replacement"
    );
    assert_eq!(entry_state(&app, task, &canonical), ObjectState::Replaced);
    assert!(app.external_open_target(task).is_err());
}

/// Review fix 2 (round 6, probe D): a re-grant acknowledges what is on
/// disk at that moment, so the baseline is bound there — a further swap
/// before the next read must not be accepted as "the new baseline".
#[test]
fn weak_identity_swap_between_grant_and_first_read_is_refused() {
    let temp = TempDir::new("weak-window");
    let outside = TempDir::new("weak-window-out");
    let file = outside.path().join("ext.txt");
    fs::write(&file, "AAAA").unwrap();

    let (mut app, task) = app_with_workspace(temp.path(), SnapshotBudget::default());
    app.force_weak_identity = true;
    let canonical = files_canonicalized(&file);
    register_outside(&mut app, task, &canonical, FileAction::Write);
    assert!(app.grant_artifact_file(task, &canonical));
    let status = app
        .open_reading(task, &canonical, ReadIntent::Explicit, &FsBackend)
        .unwrap();
    assert_eq!(status, ReadStatus::Ready);

    // First swap: refused, grant revoked.
    rewrite_restoring_mtime(&file, b"BBBB");
    assert_eq!(
        app.view_reading_latest(task, &FsBackend),
        Some(ReadStatus::Unauthorized)
    );

    // The user re-authorizes what is on disk now ("BBBB") …
    assert!(app.grant_artifact_file(task, &canonical));
    // … and the file is swapped again before anything reads it.
    rewrite_restoring_mtime(&file, b"CCCC");

    let status = app.view_reading_latest(task, &FsBackend);
    assert_eq!(
        status,
        Some(ReadStatus::Unauthorized),
        "content that differs from what the grant acknowledged must be refused"
    );
    assert!(app.reading(task).unwrap().snapshot.is_some(), "old bytes stay");
    assert!(!snapshot_text(&app, task).contains("CCCC"));
    assert_eq!(entry_state(&app, task, &canonical), ObjectState::Replaced);
    assert!(app.external_open_target(task).is_err());
}
