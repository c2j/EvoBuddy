//! Integration test against real files on disk: the caps, truncation,
//! budget eviction and quote-from-snapshot semantics, exercised through
//! [`FsBackend`] instead of a stub.

use std::fs;
use std::path::{Path, PathBuf};

use eb_api::files::{FileAction, FileTouch};
use eb_api::model::{App, Workspace, WorkspaceState};
use eb_api::reading::{FsBackend, QuoteRange, ReadIntent, ReadStatus, SnapshotBudget};

struct TempDir(PathBuf);
impl TempDir {
    fn new(tag: &str) -> Self {
        let dir = std::env::temp_dir().join(format!("eb-real-fs-{tag}-{}", std::process::id()));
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

/// Deterministic text of an exact size, newline-aligned so line math stays
/// simple. One line ≈ 39 bytes.
fn payload(lines: usize) -> String {
    (0..lines)
        .map(|i| format!("line {i:06} abcdefghijklmnopqrstuvwxyz\n"))
        .collect()
}

fn app_with_workspace(root: &Path, tasks: usize, budget: SnapshotBudget) -> (App, Vec<usize>) {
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
    let mut indices = Vec::new();
    for _ in 0..tasks {
        let task = app.begin_task("t").unwrap();
        app.tasks[task].workspace_id = Some("w".into());
        indices.push(task);
    }
    (app, indices)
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

#[test]
fn real_files_honour_the_cap_split_and_quote_from_snapshot() {
    let temp = TempDir::new("caps");
    // ~546 KiB — between the 512 KiB agent cap and the 5 MiB explicit cap.
    let text = payload(14_000);
    assert!(text.len() > 512 * 1024 && text.len() < 5 * 1024 * 1024);
    let file = temp.path().join("report.txt");
    fs::write(&file, &text).unwrap();

    let (mut app, tasks) = app_with_workspace(temp.path(), 1, SnapshotBudget::default());
    let task = tasks[0];
    register(&mut app, task, temp.path(), "report.txt", FileAction::Write);

    // Agent-triggered probe truncates at 512 KiB.
    let status = app
        .open_reading(task, &file, ReadIntent::AgentPreview, &FsBackend)
        .unwrap();
    assert_eq!(status, ReadStatus::Truncated);
    let probe_len = app.reading(task).unwrap().snapshot.as_ref().unwrap().bytes.len();
    assert!(probe_len <= 512 * 1024, "probe read {probe_len} bytes");
    assert!(probe_len > 512 * 1024 - 64, "cut near the cap, not early");

    // An explicit open of the same path reads the whole ~546 KiB.
    let status = app
        .open_reading(task, &file, ReadIntent::Explicit, &FsBackend)
        .unwrap();
    assert_eq!(status, ReadStatus::Ready);
    let full = app.reading(task).unwrap().snapshot.as_ref().unwrap().clone();
    assert_eq!(full.bytes.len(), text.len());
    assert!(!full.truncated);

    // Quote straight out of the stored snapshot, mid-file (0-based lines).
    let quote = app
        .quote_reading(
            task,
            QuoteRange {
                start_line: 9_999,
                start_col: 0,
                end_line: 10_000,
                end_col: 39,
            },
        )
        .expect("quote from snapshot");
    assert!(quote.insert.contains("line 009999"), "{}", quote.insert);
    assert!(quote.insert.contains("line 010000"), "{}", quote.insert);
    assert_eq!(quote.start_line, 10_000);
    assert_eq!(quote.end_line, 10_001);
    assert_eq!(quote.version, full.version);
}

#[test]
fn real_budget_eviction_spares_the_current_task_and_reports_release() {
    let temp = TempDir::new("budget");
    let file = temp.path().join("big.txt");
    fs::write(&file, payload(300_000)).unwrap(); // ≈ 11.7 MiB

    let (mut app, tasks) = app_with_workspace(
        temp.path(),
        2,
        SnapshotBudget {
            max_snapshots: 8,
            max_bytes: 8 * 1024 * 1024,
        },
    );
    let [a, b] = [tasks[0], tasks[1]];
    register(&mut app, a, temp.path(), "big.txt", FileAction::Write);
    register(&mut app, b, temp.path(), "big.txt", FileAction::Write);

    app.open_task(a);
    let status = app
        .open_reading(a, &file, ReadIntent::Explicit, &FsBackend)
        .unwrap();
    assert_eq!(status, ReadStatus::Truncated); // 11.7 MiB over the 5 MiB cap

    // Task b becomes the current task; its read forces eviction of task
    // a's (non-current) snapshot. The file is 11.7 MiB, over the 5 MiB
    // explicit cap, so it reports Truncated with a full-cap snapshot.
    app.open_task(b);
    let status = app
        .open_reading(b, &file, ReadIntent::Explicit, &FsBackend)
        .unwrap();
    assert_eq!(status, ReadStatus::Truncated);
    assert_eq!(
        app.reading(b).unwrap().snapshot.as_ref().unwrap().bytes.len(),
        5 * 1024 * 1024
    );

    let evicted = app.reading(a).unwrap();
    assert_eq!(evicted.status, ReadStatus::Released);
    assert!(evicted.snapshot.is_none());
    assert!(evicted.detail.as_deref().unwrap_or_default().contains("budget"));

    // The current task's snapshot survived (full-cap, truncated).
    let current = app.reading(b).unwrap();
    assert_eq!(current.status, ReadStatus::Truncated);
    assert!(current.snapshot.is_some());

    // A single snapshot over the whole budget is refused, not loaded, and
    // the previously shown snapshot is not silently dropped for it.
    app.read_budget = SnapshotBudget {
        max_snapshots: 8,
        max_bytes: 1024,
    };
    let status = app
        .open_reading(b, &file, ReadIntent::Explicit, &FsBackend)
        .unwrap();
    assert_eq!(status, ReadStatus::OverBudget);
    assert!(app.reading(b).unwrap().snapshot.is_some());
}

#[test]
fn real_symlink_escape_is_refused_for_markdown_images() {
    let temp = TempDir::new("mdlink");
    let outside = std::env::temp_dir().join(format!("eb-real-fs-out-{}", std::process::id()));
    fs::create_dir_all(&outside).unwrap();
    fs::write(outside.join("ext.png"), b"pretend png").unwrap();
    // A symlink inside the workspace pointing outside…
    #[cfg(unix)]
    std::os::unix::fs::symlink(outside.join("ext.png"), temp.path().join("link.png")).unwrap();
    // …and one whose target itself is reached through `..`.
    #[cfg(unix)]
    std::os::unix::fs::symlink("../eb-artifact-e2e/chart.png", temp.path().join("dotdot.png"))
        .unwrap();
    fs::write(temp.path().join("report.md"), "# r\n").unwrap();

    let in_workspace =
        eb_api::reading::markdown_image_target(temp.path(), &temp.path().join("report.md"), "chart.png")
            .expect("relative in-workspace image resolves");
    // /var → /private/var on macOS, so compare canonically.
    let canon_temp = temp.path().canonicalize().unwrap();
    assert!(in_workspace.starts_with(&canon_temp), "{in_workspace:?}");

    #[cfg(unix)]
    {
        let err = eb_api::reading::markdown_image_target(
            temp.path(),
            &temp.path().join("report.md"),
            "link.png",
        )
        .unwrap_err();
        assert!(err.contains("escapes"), "{err}");
        let err = eb_api::reading::markdown_image_target(
            temp.path(),
            &temp.path().join("report.md"),
            "dotdot.png",
        )
        .unwrap_err();
        // A dangling symlink (target not reachable from here) is refused
        // because its actual target cannot be judged.
        assert!(err.contains("cannot be resolved"), "{err}");
        let err = eb_api::reading::markdown_image_target(
            temp.path(),
            &temp.path().join("report.md"),
            "https://example.com/x.png",
        )
        .unwrap_err();
        assert!(err.contains("remote"), "{err}");
        let err = eb_api::reading::markdown_image_target(
            temp.path(),
            &temp.path().join("report.md"),
            "../../etc/passwd",
        )
        .unwrap_err();
        assert!(err.contains("escapes"), "{err}");
    }

    let _ = fs::remove_dir_all(&outside);
}

#[test]
fn real_file_replacement_blocks_external_open_and_the_grant() {
    let temp = TempDir::new("replace");
    let file = temp.path().join("report.md");
    fs::write(&file, "# original\n").unwrap();

    let (mut app, tasks) = app_with_workspace(temp.path(), 1, SnapshotBudget::default());
    let task = tasks[0];
    register(&mut app, task, temp.path(), "report.md", FileAction::Write);
    let status = app
        .open_reading(task, &file, ReadIntent::Explicit, &FsBackend)
        .unwrap();
    assert_eq!(status, ReadStatus::Ready);

    // While untouched, external open is allowed.
    assert!(app.external_open_target(task).is_ok());

    // Replace the file on disk behind the app's back — and let the app
    // OBSERVE the gap: refresh probes Missing, then the recreated object.
    // Object identity ≠ content version, so only an observed missing
    // period makes this a replacement; an unobserved same-inode rewrite
    // is a new content version the grant still covers.
    fs::remove_file(&file).unwrap();
    app.refresh_artifact_files(task);
    fs::write(&file, "# tampered\n").unwrap();
    app.refresh_artifact_files(task);

    // The reading keeps its old snapshot but flags the replacement…
    // (registry sync runs on every FileReport; re-reporting the same path
    // forces a reconcile with the fresh on-disk object.)
    let reading = app.reading(task).unwrap();
    assert_eq!(
        reading.snapshot.as_ref().unwrap().bytes,
        b"# original\n".to_vec(),
        "snapshot is not silently swapped"
    );
    // …and external open now refuses with a replacement reason.
    let error = app.external_open_target(task).unwrap_err();
    assert!(error.contains("replaced"), "{error}");

    // A deleted file refuses too.
    fs::remove_file(&file).unwrap();
    app.refresh_artifact_files(task);
    let error = app.external_open_target(task).unwrap_err();
    assert!(error.contains("no longer exists"), "{error}");
}
