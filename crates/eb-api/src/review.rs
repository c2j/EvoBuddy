//! Artifact V2: change review.
//!
//! The review unit is **one reported change event** — never a cumulative task
//! diff, and never a diff this module computes. The text shown is the diff
//! text the conversation already carries (`Block::Diff`), reused as-is; when
//! an agent reported text but nothing verified the content it started from,
//! the text is kept and labelled, never upgraded into a verified diff.
//!
//! Four rules decide what a user may do with an event:
//!
//! - **Jump** needs all of: a clear file identity (the report resolves to a
//!   registry entry that is still `Present`), an authorized and openable
//!   target, a *verified* target content version that still matches the one
//!   the change produced, and a change block whose lines can be located in
//!   that very content. Anything missing disables the jump and says
//!   「无法定位」 with the reason — a deleted file never jumps to the path that
//!   took its place, and a rename is only ever associated when an event
//!   reported both ends and both verify.
//! - **Degraded display**: reported text without a reliable baseline stays on
//!   screen under 「以下为 Agent 报告的变更；无法验证基线或计算完整差异」.
//!   An empty state appears only when there is genuinely no diff text.
//! - **Reviewed** binds to (task, file, verified target version). When the
//!   version is unknown or cannot be verified, 「标记已阅」 is refused with
//!   「无法验证目标版本，不能标记为已阅」. A new report for one file clears
//!   only that file's mark. Nothing is persisted — a restart starts empty.
//! - **Quoting** slices the event's own diff text. It never reads the disk.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use crate::files::{self, Access, FileAction, FileTouch, ObjectId, ObjectState};
use crate::model::{App, Block, DiffLine, Turn};
use crate::reading::{self, QuoteRange, ReadBackend, ReadFailure};

/// The text shown above agent-reported changes whose baseline could not be
/// verified. Wording is fixed by issue #54.
pub const DEGRADED_NOTICE: &str = "以下为 Agent 报告的变更；无法验证基线或计算完整差异";
/// The text shown when an event carries no diff text at all.
pub const EMPTY_NOTICE: &str = "没有可展示的 Diff 文本";
/// The label a disabled jump carries.
pub const UNLOCATABLE: &str = "无法定位";
/// The refusal 「标记已阅」 carries when the target version cannot be verified.
pub const MARK_REFUSED: &str = "无法验证目标版本，不能标记为已阅";

/// Ids of events built from a transcript block are derived from the block's
/// position, so they survive a rebuild and a reviewed mark keeps covering
/// them. Report ids come from a counter and stay far below this base.
const BLOCK_ID_BASE: u64 = 1 << 60;
const BLOCK_ID_STRIDE: u64 = 1_000_000;

/// What one reported change did to a file.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum ChangeKind {
    Write,
    Delete,
    /// Only ever recorded from an event that named both ends explicitly.
    Rename,
}

/// A content version the host verified by reading the whole file.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct TargetVersion {
    /// FNV-1a over the bytes read, mixed with the truncation flag — the same
    /// version a [`crate::reading::Snapshot`] carries.
    pub version: u64,
    pub object: Option<ObjectId>,
    pub stamp: Option<(u64, i64, i64)>,
}

/// Why a target version could not be established.
#[derive(Clone, PartialEq, Eq, Debug)]
pub enum Unverified {
    /// Outside the workspace with no live grant.
    Unauthorized,
    /// The path does not resolve to a file.
    Missing,
    /// The object behind the path is not the one that was reported.
    Replaced,
    /// The read hit its cap, so the version would only cover part of the file.
    Truncated,
    /// A granted (outside-workspace) file is only ever verified through the
    /// reading path, which enforces the grant's baseline.
    NeedsOpen,
    /// The bytes could not be read or are not displayable.
    Unreadable(String),
}

impl Unverified {
    pub fn reason(&self) -> String {
        match self {
            Unverified::Unauthorized => "文件在授权范围外，未获授权".to_string(),
            Unverified::Missing => "文件已不存在".to_string(),
            Unverified::Replaced => "文件已被替换，目标版本无法确认".to_string(),
            Unverified::Truncated => "读取被上限截断，无法验证完整的目标版本".to_string(),
            Unverified::NeedsOpen => "需要先打开该文件，才能验证目标版本".to_string(),
            Unverified::Unreadable(reason) => format!("无法读取目标内容：{reason}"),
        }
    }
}

/// Whether an event's target content version is known.
#[derive(Clone, PartialEq, Eq, Debug)]
pub enum VersionState {
    Verified(TargetVersion),
    Unverified(Unverified),
}

impl VersionState {
    pub fn verified(&self) -> Option<TargetVersion> {
        match self {
            VersionState::Verified(version) => Some(*version),
            VersionState::Unverified(_) => None,
        }
    }

    pub fn reason(&self) -> Option<String> {
        match self {
            VersionState::Verified(_) => None,
            VersionState::Unverified(reason) => Some(reason.reason()),
        }
    }
}

/// What the change started from.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Baseline {
    /// A complete, verified read of the content this change started from.
    Verified { version: u64 },
    /// Nothing verified the content before the change.
    Unknown,
}

impl Baseline {
    pub fn label(&self) -> &'static str {
        match self {
            Baseline::Verified { .. } => "基线已验证",
            Baseline::Unknown => "基线未验证",
        }
    }
}

/// Where a jump may go: a path plus the 1-based inclusive line range the
/// change block occupies **in the verified target version**.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct JumpTarget {
    pub path: PathBuf,
    pub start_line: usize,
    pub end_line: usize,
    pub version: u64,
}

/// The decision for 「跳转」.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum JumpDecision {
    Locate(JumpTarget),
    /// Disabled; the string is why, shown next to 「无法定位」.
    Unlocatable(String),
}

impl JumpDecision {
    pub fn is_allowed(&self) -> bool {
        matches!(self, JumpDecision::Locate(_))
    }

    pub fn target(&self) -> Option<&JumpTarget> {
        match self {
            JumpDecision::Locate(target) => Some(target),
            JumpDecision::Unlocatable(_) => None,
        }
    }

    pub fn reason(&self) -> Option<&str> {
        match self {
            JumpDecision::Locate(_) => None,
            JumpDecision::Unlocatable(reason) => Some(reason),
        }
    }
}

/// What 「标记已阅」 bound: the file, the verified version and the events it
/// covers. Never bound to a list position.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ReviewedMark {
    pub path: PathBuf,
    pub version: u64,
    pub events: Vec<u64>,
}

/// One reviewable change event, as the panel shows it.
#[derive(Clone, Debug)]
pub struct ChangeEvent {
    pub id: u64,
    pub reported_path: String,
    /// Canonical target path — the identity. `None` when the report did not
    /// resolve to a path this task knows.
    pub path: Option<PathBuf>,
    pub kind: ChangeKind,
    /// The other end of an explicitly reported rename.
    pub renamed_from: Option<PathBuf>,
    pub added: u32,
    pub removed: u32,
    /// The conversation's own diff text for this change. Empty means the
    /// agent reported no diff text — the only case that shows an empty state.
    pub lines: Vec<DiffLine>,
    pub baseline: Baseline,
    pub target: VersionState,
    /// Index of the turn this event belongs to.
    pub turn: usize,
    pub jump: JumpDecision,
}

impl ChangeEvent {
    pub fn has_text(&self) -> bool {
        !self.lines.is_empty()
    }

    /// Agent-reported text with no reliable baseline behind it.
    pub fn degraded(&self) -> bool {
        self.has_text() && self.baseline == Baseline::Unknown
    }

    /// The notice to show above the text, when there is one.
    pub fn notice(&self) -> Option<&'static str> {
        if !self.has_text() {
            Some(EMPTY_NOTICE)
        } else if self.degraded() {
            Some(DEGRADED_NOTICE)
        } else {
            None
        }
    }
}

/// One file's review row: its events, in order, plus the reviewed state.
#[derive(Clone, Debug)]
pub struct FileReview {
    /// Canonical path when the identity resolved, the reported spelling
    /// otherwise.
    pub key: String,
    pub path: Option<PathBuf>,
    pub label: String,
    pub events: Vec<ChangeEvent>,
    pub reviewed: Option<ReviewedMark>,
    /// True while at least one event is not covered by `reviewed`, or the
    /// file's current version no longer matches the reviewed one.
    pub pending: bool,
    /// Why 「标记已阅」 is unavailable, when it is.
    pub mark_blocked: Option<String>,
}

/// What quoting an event's diff text produced.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ChangeQuote {
    /// Ready to insert into the composer; never auto-sent.
    pub insert: String,
    pub label: String,
    pub event_id: u64,
    /// The verified target version, when there is one.
    pub version: Option<u64>,
    /// 1-based, inclusive, in the event's diff text.
    pub start_line: usize,
    pub end_line: usize,
}

/// One recorded report, before diff text is attached.
#[derive(Clone, Debug)]
struct Report {
    id: u64,
    reported: String,
    path: Option<PathBuf>,
    kind: ChangeKind,
    renamed_from: Option<PathBuf>,
    turn: usize,
    baseline: Baseline,
    target: VersionState,
}

/// A diff block found in the transcript.
#[derive(Clone, Debug)]
struct DiffSource {
    turn: usize,
    /// Position of this diff block among the turn's diff blocks; with the
    /// turn it makes the event id stable across rebuilds.
    ordinal: u64,
    reported: String,
    added: u32,
    removed: u32,
    lines: Vec<DiffLine>,
}

impl DiffSource {
    fn id(&self) -> u64 {
        BLOCK_ID_BASE + self.turn as u64 * BLOCK_ID_STRIDE + self.ordinal
    }
}

/// A task's change-review state. Runtime-only, like the file registry: a
/// restart starts empty (issue #54, V2 「首版不承诺跨重启保留」).
#[derive(Clone, Debug, Default)]
pub struct ReviewLog {
    reports: Vec<Report>,
    reviewed: BTreeMap<PathBuf, ReviewedMark>,
    next_id: u64,
}

impl ReviewLog {
    fn push(&mut self, mut report: Report) -> u64 {
        self.next_id += 1;
        report.id = self.next_id;
        let id = report.id;
        // A file that changed again is pending again — and only that file.
        if let Some(path) = report.path.clone() {
            self.reviewed.remove(&path);
        }
        self.reports.push(report);
        id
    }

    /// Recorded reports, oldest first.
    fn reports(&self) -> &[Report] {
        &self.reports
    }

    /// The mark recorded for `path`, if any.
    pub fn reviewed_for(&self, path: &Path) -> Option<&ReviewedMark> {
        self.reviewed.get(path)
    }

    pub fn is_empty(&self) -> bool {
        self.reports.is_empty()
    }

    pub fn len(&self) -> usize {
        self.reports.len()
    }
}

/// The new-side lines of a change block: context and additions, in order,
/// with removals dropped. Unified-diff headers (`@@ -a,b +c,d @@`) are not
/// content and are returned separately as a position hint.
fn new_side(lines: &[DiffLine]) -> (Vec<&str>, Option<usize>) {
    let mut side = Vec::new();
    let mut hint = None;
    for line in lines {
        let text = match line {
            DiffLine::Add(text) | DiffLine::Context(text) => text.as_str(),
            DiffLine::Remove(_) => continue,
        };
        if let Some(start) = hunk_header_start(text) {
            hint = Some(start);
            continue;
        }
        side.push(text);
    }
    (side, hint)
}

/// The 1-based new-side start line a `@@ -a,b +c,d @@` header declares.
fn hunk_header_start(text: &str) -> Option<usize> {
    let rest = text.trim().strip_prefix("@@")?;
    let plus = rest.find('+')?;
    let digits: String = rest[plus + 1..]
        .chars()
        .take_while(char::is_ascii_digit)
        .collect();
    if digits.is_empty() {
        return None;
    }
    digits.parse().ok()
}

/// Locate the change block's new-side lines in `content`.
///
/// Credibility comes from the match itself: the block's context and added
/// lines must appear **verbatim and unambiguously** in the verified target
/// content, or the block has no line coordinates and the jump stays disabled.
/// An explicit hunk header is only ever a tie-breaker between otherwise
/// identical matches — it is verified against the content, never trusted.
fn anchor(lines: &[DiffLine], content: &str) -> Result<(usize, usize), String> {
    let (side, hint) = new_side(lines);
    if side.is_empty() {
        return Err("变更块没有可定位的新增或上下文行".to_string());
    }
    let target: Vec<&str> = content.lines().collect();
    if side.len() > target.len() {
        return Err("变更块在目标版本中找不到对应位置".to_string());
    }
    let mut starts = Vec::new();
    for start in 0..=(target.len() - side.len()) {
        if target[start..start + side.len()] == side[..] {
            starts.push(start);
        }
    }
    match starts.len() {
        0 => Err("变更块在目标版本中找不到对应位置".to_string()),
        1 => Ok((starts[0] + 1, starts[0] + side.len())),
        _ => {
            if let Some(hint) = hint {
                let wanted = hint.saturating_sub(1);
                if starts.contains(&wanted) {
                    return Ok((wanted + 1, wanted + side.len()));
                }
            }
            Err("变更块在目标版本中有多处匹配，无法确定位置".to_string())
        }
    }
}

/// Diff blocks in the transcript, in transcript order.
fn diff_sources(turns: &[Turn]) -> Vec<DiffSource> {
    fn walk(turn: usize, blocks: &[Block], ordinal: &mut u64, out: &mut Vec<DiffSource>) {
        for block in blocks {
            match block {
                Block::Diff {
                    path,
                    added,
                    removed,
                    lines,
                } => {
                    out.push(DiffSource {
                        turn,
                        ordinal: *ordinal,
                        reported: path.clone(),
                        added: *added,
                        removed: *removed,
                        lines: lines.clone(),
                    });
                    *ordinal += 1;
                }
                Block::Group { blocks, .. } => walk(turn, blocks, ordinal, out),
                _ => {}
            }
        }
    }
    let mut out = Vec::new();
    for (index, turn) in turns.iter().enumerate() {
        if let Turn::Agent { blocks, .. } = turn {
            let mut ordinal = 0;
            walk(index, blocks, &mut ordinal, &mut out);
        }
    }
    out
}

/// Verified content of a path right now: the version plus the text used to
/// locate change blocks.
struct VerifiedContent {
    version: u64,
    text: Option<String>,
    object: Option<ObjectId>,
    stamp: Option<(u64, i64, i64)>,
}

impl VerifiedContent {
    fn target(&self) -> TargetVersion {
        TargetVersion {
            version: self.version,
            object: self.object,
            stamp: self.stamp,
        }
    }
}

impl App {
    /// Index of the turn a report belongs to — the last agent turn.
    fn review_turn(&self, task: usize) -> usize {
        self.tasks
            .get(task)
            .map(|task| {
                task.turns
                    .iter()
                    .rposition(|turn| matches!(turn, Turn::Agent { .. }))
                    .unwrap_or_else(|| task.turns.len().saturating_sub(1))
            })
            .unwrap_or(0)
    }

    /// Read `path` now and establish its content version.
    ///
    /// Workspace files are read at the agent-preview cap — the same cap V1
    /// gives agent-triggered probes. A granted (outside-workspace) file is
    /// never read here: the grant's baseline is enforced on the reading path,
    /// so review only trusts a snapshot the reading path produced.
    fn verify_content(&self, task: usize, path: &Path) -> Result<VerifiedContent, Unverified> {
        let Some(task_ref) = self.tasks.get(task) else {
            return Err(Unverified::Missing);
        };
        let root = crate::model::task_file_root(&self.workspaces, task_ref);
        let canon_root = files::canonical_root(&root);
        let entry = task_ref
            .files
            .entries()
            .iter()
            .find(|entry| entry.path == path);
        let access = entry
            .map(|entry| entry.access(&canon_root))
            .unwrap_or_else(|| {
                if path.starts_with(&canon_root) {
                    Access::Workspace
                } else {
                    Access::External
                }
            });
        if let Some(entry) = entry {
            match entry.state {
                ObjectState::Missing => return Err(Unverified::Missing),
                ObjectState::Replaced => return Err(Unverified::Replaced),
                ObjectState::Present => {}
            }
        }
        if access == Access::External {
            return Err(Unverified::Unauthorized);
        }
        if access == Access::Granted {
            // Only the reading path may vouch for a granted object's bytes.
            let snapshot = task_ref
                .reading
                .as_ref()
                .filter(|reading| reading.path == path && !reading.object_replaced)
                .and_then(|reading| reading.snapshot.as_ref());
            return match snapshot {
                Some(snapshot) if !snapshot.truncated => Ok(VerifiedContent {
                    version: snapshot.version,
                    text: snapshot.text().map(|text| text.to_string()),
                    object: snapshot.object,
                    stamp: snapshot.stamp,
                }),
                Some(_) => Err(Unverified::Truncated),
                None => Err(Unverified::NeedsOpen),
            };
        }
        let raw = reading::FsBackend
            .read_capped(path, reading::AGENT_PREVIEW_CAP)
            .map_err(|failure| match failure {
                ReadFailure::Missing => Unverified::Missing,
                ReadFailure::NotUtf8 => Unverified::Unreadable("不是 UTF-8 文本".to_string()),
                ReadFailure::Io(reason) => Unverified::Unreadable(reason),
            })?;
        let Some(version) = reading::read_version(&raw) else {
            return Err(Unverified::Unreadable("内容不可显示".to_string()));
        };
        if raw.truncated {
            return Err(Unverified::Truncated);
        }
        Ok(VerifiedContent {
            version,
            text: reading::read_text(&raw),
            object: raw.object,
            stamp: raw.stamp,
        })
    }

    /// The baseline a change that just produced `target` started from: a
    /// complete, verified reading snapshot of the same object whose version
    /// differs from the version the change left behind. A snapshot that
    /// matches the new version proves nothing — it may simply have been read
    /// after the change.
    fn baseline_for(&self, task: usize, path: &Path, target: Option<u64>) -> Baseline {
        let Some(task_ref) = self.tasks.get(task) else {
            return Baseline::Unknown;
        };
        let entry_object = task_ref
            .files
            .entries()
            .iter()
            .find(|entry| entry.path == path)
            .and_then(|entry| entry.object);
        let Some(snapshot) = task_ref
            .reading
            .as_ref()
            .filter(|reading| reading.path == path && !reading.object_replaced)
            .and_then(|reading| reading.snapshot.as_ref())
        else {
            return Baseline::Unknown;
        };
        if snapshot.truncated {
            return Baseline::Unknown;
        }
        // A snapshot of a different object is not a baseline for this one.
        if let (Some(seen), Some(now)) = (snapshot.object, entry_object) {
            if seen != now {
                return Baseline::Unknown;
            }
        }
        if target == Some(snapshot.version) {
            return Baseline::Unknown;
        }
        Baseline::Verified {
            version: snapshot.version,
        }
    }

    /// Record the change reports one event batch carries. Called from the
    /// touch channel, so every reliable report — agent `FileReport` or a
    /// transcript block — lands here exactly once.
    pub(crate) fn record_review_reports(&mut self, task: usize, touches: &[FileTouch]) {
        if self.tasks.get(task).is_none() {
            return;
        }
        let root = crate::model::task_file_root(&self.workspaces, &self.tasks[task]);
        let turn = self.review_turn(task);
        for touch in touches {
            if touch.action == FileAction::Read {
                continue;
            }
            let path = files::resolve_reported(&root, &touch.path);
            let kind = match touch.action {
                FileAction::Write => ChangeKind::Write,
                FileAction::Delete => ChangeKind::Delete,
                FileAction::Read => continue,
            };
            // The target version is what the change left behind; the baseline
            // is the content that was on screen before it.
            let target = match (kind, path.as_deref()) {
                (ChangeKind::Delete, _) => VersionState::Unverified(Unverified::Missing),
                (_, Some(path)) => match self.verify_content(task, path) {
                    Ok(content) => VersionState::Verified(content.target()),
                    Err(reason) => VersionState::Unverified(reason),
                },
                (_, None) => VersionState::Unverified(Unverified::Missing),
            };
            let baseline = path
                .as_deref()
                .map(|path| self.baseline_for(task, path, target.verified().map(|v| v.version)))
                .unwrap_or(Baseline::Unknown);
            let report = Report {
                id: 0,
                reported: touch.path.clone(),
                path: path.clone(),
                kind,
                renamed_from: None,
                turn,
                baseline,
                target,
            };
            self.tasks[task].files.review_mut().push(report);
        }
    }

    /// Record an explicitly reported rename. Both ends must resolve to files
    /// this task already knows; nothing is ever inferred from a similar file
    /// name. Returns whether the event was recorded.
    pub fn record_rename(&mut self, task: usize, from: &Path, to: &Path) -> bool {
        let Some(task_ref) = self.tasks.get(task) else {
            return false;
        };
        let root = crate::model::task_file_root(&self.workspaces, task_ref);
        let known: Vec<PathBuf> = task_ref
            .files
            .entries()
            .iter()
            .map(|entry| entry.path.clone())
            .collect();
        let (Some(from_path), Some(to_path)) = (
            files::resolve_reported(&root, &from.to_string_lossy()),
            files::resolve_reported(&root, &to.to_string_lossy()),
        ) else {
            return false;
        };
        if !known.contains(&from_path) || !known.contains(&to_path) {
            return false;
        }
        let turn = self.review_turn(task);
        let target = match self.verify_content(task, &to_path) {
            Ok(content) => VersionState::Verified(content.target()),
            Err(reason) => VersionState::Unverified(reason),
        };
        let report = Report {
            id: 0,
            reported: to.display().to_string(),
            path: Some(to_path),
            kind: ChangeKind::Rename,
            renamed_from: Some(from_path),
            turn,
            baseline: Baseline::Unknown,
            target,
        };
        self.tasks[task].files.review_mut().push(report);
        true
    }

    /// The task's review rows: one per file, events in order.
    pub fn review_files(&self, task: usize) -> Vec<FileReview> {
        let Some(task_ref) = self.tasks.get(task) else {
            return Vec::new();
        };
        let root = crate::model::task_file_root(&self.workspaces, task_ref);
        let canon_root = files::canonical_root(&root);
        let sources = diff_sources(&task_ref.turns);
        let reports: Vec<Report> = task_ref.files.review().reports().to_vec();
        let reviewed: BTreeMap<PathBuf, ReviewedMark> = task_ref.files.review().reviewed.clone();

        // Group by identity: canonical path when the report resolved, the
        // reported spelling otherwise.
        let key_of = |path: &Option<PathBuf>, reported: &str| match path {
            Some(path) => path.display().to_string(),
            None => reported.to_string(),
        };
        type Group = (Option<PathBuf>, String, Vec<Report>, Vec<DiffSource>);
        let mut order: Vec<String> = Vec::new();
        let mut groups: BTreeMap<String, Group> = BTreeMap::new();
        for report in &reports {
            let key = key_of(&report.path, &report.reported);
            let group = groups.entry(key.clone()).or_insert_with(|| {
                order.push(key.clone());
                (
                    report.path.clone(),
                    report
                        .path
                        .as_deref()
                        .map(|path| label_for(path, &canon_root))
                        .unwrap_or_else(|| report.reported.clone()),
                    Vec::new(),
                    Vec::new(),
                )
            });
            group.2.push(report.clone());
        }
        for source in &sources {
            let resolved = files::resolve_reported(&root, &source.reported);
            let key = key_of(&resolved, &source.reported);
            let group = groups.entry(key.clone()).or_insert_with(|| {
                order.push(key.clone());
                (
                    resolved.clone(),
                    resolved
                        .as_deref()
                        .map(|path| label_for(path, &canon_root))
                        .unwrap_or_else(|| source.reported.clone()),
                    Vec::new(),
                    Vec::new(),
                )
            });
            group.3.push(source.clone());
        }

        let mut out = Vec::new();
        for key in order {
            let (path, label, group_reports, group_sources) = groups.remove(&key).expect("group");
            let events = self.build_events(task, &path, group_reports, group_sources);
            let mark = path.as_deref().and_then(|path| reviewed.get(path).cloned());
            let covered: Vec<u64> = mark
                .as_ref()
                .map(|mark| mark.events.clone())
                .unwrap_or_default();
            // A reviewed file whose current version moved on is pending
            // again, even when no new report arrived.
            let stale = mark.as_ref().is_some_and(|mark| match path.as_deref() {
                Some(path) => match self.verify_content(task, path) {
                    Ok(current) => current.version != mark.version,
                    Err(_) => true,
                },
                None => false,
            });
            let pending = stale || events.iter().any(|event| !covered.contains(&event.id));
            let mark_blocked = self.mark_blocked_reason(task, &path, &events);
            out.push(FileReview {
                key,
                path,
                label,
                events,
                reviewed: mark,
                pending,
                mark_blocked,
            });
        }
        out
    }

    /// Merge duplicate reports and attach the transcript's diff text.
    fn build_events(
        &self,
        task: usize,
        path: &Option<PathBuf>,
        reports: Vec<Report>,
        sources: Vec<DiffSource>,
    ) -> Vec<ChangeEvent> {
        // Two reports of the same turn that left the same verified version
        // behind describe the same change — a tool that reports a touch and
        // then its diff card must not become two events. Without a verified
        // version nothing is merged: the reports stay separate rather than
        // guessed together.
        let mut merged: Vec<Report> = Vec::new();
        for report in reports {
            let duplicate = merged.last().is_some_and(|last| {
                last.kind == report.kind
                    && last.turn == report.turn
                    && matches!(
                        (&last.target, &report.target),
                        (VersionState::Verified(a), VersionState::Verified(b))
                            if a.version == b.version
                    )
            });
            if !duplicate {
                merged.push(report);
            }
        }

        let mut events: Vec<ChangeEvent> = merged
            .iter()
            .map(|report| ChangeEvent {
                id: report.id,
                reported_path: report.reported.clone(),
                path: report.path.clone(),
                kind: report.kind,
                renamed_from: report.renamed_from.clone(),
                added: 0,
                removed: 0,
                lines: Vec::new(),
                baseline: report.baseline,
                target: report.target.clone(),
                turn: report.turn,
                jump: JumpDecision::Unlocatable(String::new()),
            })
            .collect();

        // Pair the conversation's diff blocks with the events of the same
        // turn, in order; a block whose turn has no text-less event left takes
        // the next one. A block with no event at all becomes its own event —
        // the conversation reported a change the touch channel did not.
        let mut leftover: Vec<DiffSource> = Vec::new();
        for source in sources {
            let index = events
                .iter()
                .position(|event| event.turn == source.turn && !event.has_text())
                .or_else(|| events.iter().position(|event| !event.has_text()));
            match index {
                Some(index) => {
                    let event = &mut events[index];
                    event.lines = source.lines;
                    event.added = source.added;
                    event.removed = source.removed;
                    event.reported_path = source.reported;
                }
                None => leftover.push(source),
            }
        }
        for source in leftover {
            let target = match path.as_deref() {
                Some(path) => match self.verify_content(task, path) {
                    Ok(content) => VersionState::Verified(content.target()),
                    Err(reason) => VersionState::Unverified(reason),
                },
                None => VersionState::Unverified(Unverified::Missing),
            };
            events.push(ChangeEvent {
                id: source.id(),
                reported_path: source.reported,
                path: path.clone(),
                kind: ChangeKind::Write,
                renamed_from: None,
                added: source.added,
                removed: source.removed,
                lines: source.lines,
                baseline: Baseline::Unknown,
                target,
                turn: source.turn,
                jump: JumpDecision::Unlocatable(String::new()),
            });
        }

        for event in events.iter_mut() {
            event.jump = self.jump_decision(task, event);
        }
        events
    }

    /// The jump decision for one event, verified against the content that
    /// would actually be opened.
    fn jump_decision(&self, task: usize, event: &ChangeEvent) -> JumpDecision {
        if event.kind == ChangeKind::Delete {
            return JumpDecision::Unlocatable("文件已删除，不跳到当前路径".to_string());
        }
        let Some(path) = event.path.clone() else {
            return JumpDecision::Unlocatable("无法确认文件身份".to_string());
        };
        if event.kind == ChangeKind::Rename {
            // A rename is only associated when the event reported both ends
            // and both are files this task knows.
            let from_known = event.renamed_from.as_deref().is_some_and(|from| {
                self.tasks.get(task).is_some_and(|task| {
                    task.files.entries().iter().any(|entry| entry.path == from)
                })
            });
            if !from_known {
                return JumpDecision::Unlocatable("重命名的起点无法验证".to_string());
            }
        }
        if !event.has_text() {
            return JumpDecision::Unlocatable("没有可定位的变更文本".to_string());
        }
        let current = match self.verify_content(task, &path) {
            Ok(content) => content,
            Err(reason) => {
                return JumpDecision::Unlocatable(format!(
                    "目标版本无法打开：{}",
                    reason.reason()
                ))
            }
        };
        let Some(recorded) = event.target.verified() else {
            return JumpDecision::Unlocatable(format!(
                "无法验证目标版本：{}",
                event
                    .target
                    .reason()
                    .unwrap_or_else(|| "版本未知".to_string())
            ));
        };
        if recorded.version != current.version {
            return JumpDecision::Unlocatable("目标版本已变化，行号不再可信".to_string());
        }
        let Some(text) = current.text else {
            return JumpDecision::Unlocatable("目标内容不是可定位的文本".to_string());
        };
        match anchor(&event.lines, &text) {
            Ok((start_line, end_line)) => JumpDecision::Locate(JumpTarget {
                path,
                start_line,
                end_line,
                version: current.version,
            }),
            Err(reason) => JumpDecision::Unlocatable(reason),
        }
    }

    /// Why 「标记已阅」 is unavailable for a file, when it is.
    fn mark_blocked_reason(
        &self,
        task: usize,
        path: &Option<PathBuf>,
        events: &[ChangeEvent],
    ) -> Option<String> {
        let Some(path) = path.as_deref() else {
            return Some(format!("{MARK_REFUSED}：无法确认文件身份"));
        };
        let Some(latest) = events.last() else {
            return Some(format!("{MARK_REFUSED}：没有可审阅的变更"));
        };
        let Some(recorded) = latest.target.verified() else {
            return Some(format!(
                "{MARK_REFUSED}：{}",
                latest
                    .target
                    .reason()
                    .unwrap_or_else(|| "版本未知".to_string())
            ));
        };
        match self.verify_content(task, path) {
            Ok(current) if current.version == recorded.version => None,
            Ok(_) => Some(format!("{MARK_REFUSED}：目标版本已变化")),
            Err(reason) => Some(format!("{MARK_REFUSED}：{}", reason.reason())),
        }
    }

    /// A fresh jump decision for one event, verified at action time.
    pub fn review_jump(&self, task: usize, event_id: u64) -> JumpDecision {
        self.review_files(task)
            .into_iter()
            .flat_map(|file| file.events)
            .find(|event| event.id == event_id)
            .map(|event| event.jump)
            .unwrap_or_else(|| JumpDecision::Unlocatable("找不到该变更事件".to_string()))
    }

    /// Quote a selection of one event's diff text into the composer. Pure:
    /// the text comes from the event, never from the disk.
    pub fn quote_review_change(
        &self,
        task: usize,
        event_id: u64,
        range: QuoteRange,
    ) -> Option<ChangeQuote> {
        let file = self
            .review_files(task)
            .into_iter()
            .find(|file| file.events.iter().any(|event| event.id == event_id))?;
        let event = file
            .events
            .iter()
            .find(|event| event.id == event_id)?
            .clone();
        if event.lines.is_empty() {
            return None;
        }
        if range.end_line < range.start_line || range.end_line >= event.lines.len() {
            return None;
        }
        let first = range.start_line + 1;
        let last = range.end_line + 1;
        let version = event.target.verified().map(|version| version.version);
        let mut insert = match version {
            Some(version) => format!(
                "{} (change #{}, diff lines {}-{}, target v{version:016x}):\n",
                file.label, event.id, first, last
            ),
            None => format!(
                "{} (change #{}, diff lines {}-{}, 目标版本未验证):\n",
                file.label, event.id, first, last
            ),
        };
        if event.degraded() {
            insert.push_str(&format!("> [{DEGRADED_NOTICE}]\n"));
        }
        for line in &event.lines[range.start_line..=range.end_line] {
            let (sign, text) = match line {
                DiffLine::Add(text) => ('+', text.as_str()),
                DiffLine::Remove(text) => ('-', text.as_str()),
                DiffLine::Context(text) => (' ', text.as_str()),
            };
            insert.push_str(&format!("> {sign}{text}\n"));
        }
        Some(ChangeQuote {
            insert,
            label: file.label,
            event_id: event.id,
            version,
            start_line: first,
            end_line: last,
        })
    }

    /// 「标记已阅」: bind the file's current events to a verified version.
    /// Refuses when the target version is unknown or cannot be verified.
    pub fn mark_reviewed(&mut self, task: usize, path: &Path) -> Result<ReviewedMark, String> {
        let files = self.review_files(task);
        let file = files
            .iter()
            .find(|file| file.path.as_deref() == Some(path))
            .ok_or_else(|| format!("{MARK_REFUSED}：找不到该文件的变更"))?;
        if let Some(reason) = &file.mark_blocked {
            return Err(reason.clone());
        }
        let latest = file
            .events
            .last()
            .ok_or_else(|| format!("{MARK_REFUSED}：没有可审阅的变更"))?;
        let version = latest
            .target
            .verified()
            .ok_or_else(|| format!("{MARK_REFUSED}：版本未知"))?
            .version;
        let mark = ReviewedMark {
            path: path.to_path_buf(),
            version,
            events: file.events.iter().map(|event| event.id).collect(),
        };
        self.tasks[task]
            .files
            .review_mut()
            .reviewed
            .insert(path.to_path_buf(), mark.clone());
        Ok(mark)
    }
}

fn label_for(path: &Path, root: &Path) -> String {
    match path.strip_prefix(root) {
        Ok(rest) if !rest.as_os_str().is_empty() => rest.display().to_string(),
        _ => path.display().to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{Workspace, WorkspaceState};
    use crate::reading::{FsBackend, ReadIntent};
    use crate::AgentEvent;

    fn tempdir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("eb-review-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn app_with_root(root: &Path) -> (App, usize) {
        let mut app = App::new();
        app.workspaces.push(Workspace {
            id: "w".into(),
            name: "w".into(),
            root: root.display().to_string(),
            created_at: 0,
            updated_at: 0,
            state: WorkspaceState::Kept,
        });
        let task = app.begin_task("review it").unwrap();
        app.tasks[task].workspace_id = Some("w".into());
        (app, task)
    }

    fn report(app: &mut App, task: usize, path: &str, action: FileAction) {
        app.apply_agent_event(
            task,
            AgentEvent::FileReport {
                touches: vec![FileTouch {
                    path: path.to_string(),
                    action,
                }],
            },
        );
    }

    fn diff(path: &str, lines: Vec<DiffLine>) -> Block {
        let added = lines
            .iter()
            .filter(|line| matches!(line, DiffLine::Add(_)))
            .count() as u32;
        let removed = lines
            .iter()
            .filter(|line| matches!(line, DiffLine::Remove(_)))
            .count() as u32;
        Block::Diff {
            path: path.to_string(),
            added,
            removed,
            lines,
        }
    }

    fn one_event(app: &App, task: usize) -> ChangeEvent {
        let files = app.review_files(task);
        assert_eq!(files.len(), 1, "expected a single file row");
        assert_eq!(files[0].events.len(), 1, "expected a single event");
        files[0].events[0].clone()
    }

    fn last_event(app: &App, task: usize) -> ChangeEvent {
        let files = app.review_files(task);
        assert_eq!(files.len(), 1, "expected a single file row");
        files[0]
            .events
            .last()
            .expect("at least one event")
            .clone()
    }

    #[test]
    fn a_reported_change_with_diff_text_can_jump_to_its_lines() {
        let root = tempdir("jump");
        std::fs::create_dir_all(root.join("src")).unwrap();
        std::fs::write(
            root.join("src/a.rs"),
            "fn main() {\n    let value = 42;\n}\n",
        )
        .unwrap();
        let (mut app, task) = app_with_root(&root);

        report(&mut app, task, "src/a.rs", FileAction::Write);
        app.apply_agent_event(
            task,
            AgentEvent::Block {
                block: diff(
                    "src/a.rs",
                    vec![
                        DiffLine::Context("fn main() {".into()),
                        DiffLine::Remove("    let old = 1;".into()),
                        DiffLine::Add("    let value = 42;".into()),
                        DiffLine::Context("}".into()),
                    ],
                ),
            },
        );

        // The tool reported a touch and then its diff card: one change, not two.
        let event = one_event(&app, task);
        assert_eq!(event.kind, ChangeKind::Write);
        assert!(event.has_text());
        assert_eq!(event.added, 1);
        assert_eq!(event.removed, 1);
        let target = event.jump.target().expect("jump should be allowed");
        assert_eq!(target.start_line, 1);
        assert_eq!(target.end_line, 3);
        assert_eq!(target.path, files::resolve_reported(&root, "src/a.rs").unwrap());
    }

    #[test]
    fn a_deleted_file_never_jumps_to_the_path_that_took_its_place() {
        let root = tempdir("delete");
        std::fs::write(root.join("b.txt"), "one\n").unwrap();
        let (mut app, task) = app_with_root(&root);

        report(&mut app, task, "b.txt", FileAction::Write);
        std::fs::remove_file(root.join("b.txt")).unwrap();
        report(&mut app, task, "b.txt", FileAction::Delete);
        // A different file now lives at the same path.
        std::fs::write(root.join("b.txt"), "something else entirely\n").unwrap();

        let event = last_event(&app, task);
        assert_eq!(event.kind, ChangeKind::Delete);
        assert!(!event.jump.is_allowed());
        assert!(event.jump.reason().unwrap().contains("已删除"));
        let files = app.review_files(task);
        assert!(files[0]
            .mark_blocked
            .as_deref()
            .is_some_and(|reason| reason.contains(MARK_REFUSED)));
    }

    #[test]
    fn a_target_version_that_moved_on_disables_the_jump() {
        let root = tempdir("moved");
        std::fs::write(root.join("c.txt"), "alpha\nbeta\n").unwrap();
        let (mut app, task) = app_with_root(&root);

        report(&mut app, task, "c.txt", FileAction::Write);
        app.apply_agent_event(
            task,
            AgentEvent::Block {
                block: diff(
                    "c.txt",
                    vec![
                        DiffLine::Context("alpha".into()),
                        DiffLine::Add("beta".into()),
                    ],
                ),
            },
        );
        assert!(one_event(&app, task).jump.is_allowed());

        // The file changes again without a new report: the recorded line
        // numbers no longer describe what would be opened.
        std::fs::write(root.join("c.txt"), "alpha\nbeta\ngamma\n").unwrap();
        let event = one_event(&app, task);
        assert!(!event.jump.is_allowed());
        assert!(event.jump.reason().unwrap().contains("目标版本已变化"));
    }

    #[test]
    fn a_change_block_without_line_coordinates_cannot_jump() {
        let root = tempdir("nocoords");
        std::fs::write(root.join("d.txt"), "alpha\n").unwrap();
        let (mut app, task) = app_with_root(&root);

        report(&mut app, task, "d.txt", FileAction::Write);
        app.apply_agent_event(
            task,
            AgentEvent::Block {
                block: diff("d.txt", Vec::new()),
            },
        );

        let event = one_event(&app, task);
        assert!(!event.has_text());
        assert_eq!(event.notice(), Some(EMPTY_NOTICE));
        assert!(!event.jump.is_allowed());
        assert!(app.quote_review_change(task, event.id, full_range()).is_none());
    }

    #[test]
    fn reported_text_without_a_baseline_is_labelled_not_verified() {
        let root = tempdir("degraded");
        std::fs::write(root.join("e.txt"), "alpha\n").unwrap();
        let (mut app, task) = app_with_root(&root);

        report(&mut app, task, "e.txt", FileAction::Write);
        app.apply_agent_event(
            task,
            AgentEvent::Block {
                block: diff("e.txt", vec![DiffLine::Add("alpha".into())]),
            },
        );

        let event = one_event(&app, task);
        assert_eq!(event.baseline, Baseline::Unknown);
        assert!(event.degraded());
        assert_eq!(event.notice(), Some(DEGRADED_NOTICE));
        assert_eq!(event.baseline.label(), "基线未验证");
    }

    #[test]
    fn a_verified_reading_before_the_change_is_a_baseline() {
        let root = tempdir("baseline");
        let path = root.join("f.txt");
        std::fs::write(&path, "old\n").unwrap();
        let (mut app, task) = app_with_root(&root);
        app.tasks[task].files.report(
            &root,
            &FileTouch {
                path: "f.txt".into(),
                action: FileAction::Write,
            },
        );
        app.open_reading(task, &path, ReadIntent::Explicit, &FsBackend);

        std::fs::write(&path, "new\n").unwrap();
        report(&mut app, task, "f.txt", FileAction::Write);
        app.apply_agent_event(
            task,
            AgentEvent::Block {
                block: diff("f.txt", vec![DiffLine::Add("new".into())]),
            },
        );

        let event = one_event(&app, task);
        assert!(matches!(event.baseline, Baseline::Verified { .. }));
        assert!(!event.degraded());
        assert_eq!(event.notice(), None);
    }

    #[test]
    fn marking_reviewed_needs_a_verifiable_target_version() {
        let root = tempdir("mark");
        std::fs::write(root.join("g.txt"), "alpha\n").unwrap();
        let (mut app, task) = app_with_root(&root);
        report(&mut app, task, "g.txt", FileAction::Write);
        let canonical = files::resolve_reported(&root, "g.txt").unwrap();

        let mark = app.mark_reviewed(task, &canonical).expect("markable");
        assert_eq!(mark.path, canonical);
        assert!(!app.review_files(task)[0].pending);

        // The file moves on: the mark no longer describes the current version.
        std::fs::write(root.join("g.txt"), "alpha\nbeta\n").unwrap();
        let files = app.review_files(task);
        assert!(files[0].pending);
        assert!(files[0]
            .mark_blocked
            .as_deref()
            .is_some_and(|reason| reason.contains(MARK_REFUSED)));
        assert!(app.mark_reviewed(task, &canonical).is_err());
    }

    #[test]
    fn only_the_file_that_changed_again_returns_to_pending() {
        let root = tempdir("pending");
        std::fs::write(root.join("h.txt"), "one\n").unwrap();
        std::fs::write(root.join("i.txt"), "two\n").unwrap();
        let (mut app, task) = app_with_root(&root);

        report(&mut app, task, "h.txt", FileAction::Write);
        report(&mut app, task, "i.txt", FileAction::Write);
        for name in ["h.txt", "i.txt"] {
            app.apply_agent_event(
                task,
                AgentEvent::Block {
                    block: diff(name, vec![DiffLine::Add(name.into())]),
                },
            );
        }
        let h = files::resolve_reported(&root, "h.txt").unwrap();
        let i = files::resolve_reported(&root, "i.txt").unwrap();
        app.mark_reviewed(task, &h).unwrap();
        app.mark_reviewed(task, &i).unwrap();
        assert!(app.review_files(task).iter().all(|file| !file.pending));

        // The agent modifies one file again.
        std::fs::write(root.join("i.txt"), "two\nthree\n").unwrap();
        report(&mut app, task, "i.txt", FileAction::Write);

        let files = app.review_files(task);
        let by_path = |path: &Path| {
            files
                .iter()
                .find(|file| file.path.as_deref() == Some(path))
                .unwrap()
        };
        assert!(!by_path(&h).pending, "the untouched file stays reviewed");
        assert!(by_path(&i).pending);
        assert!(by_path(&h).reviewed.is_some());
    }

    #[test]
    fn quoting_takes_the_events_text_and_never_the_disk() {
        let root = tempdir("quote");
        std::fs::write(root.join("j.txt"), "alpha\n").unwrap();
        let (mut app, task) = app_with_root(&root);
        report(&mut app, task, "j.txt", FileAction::Write);
        app.apply_agent_event(
            task,
            AgentEvent::Block {
                block: diff(
                    "j.txt",
                    vec![
                        DiffLine::Context("alpha".into()),
                        DiffLine::Add("beta".into()),
                    ],
                ),
            },
        );
        let event = one_event(&app, task);

        // The file is gone; the quote still comes from the reported change.
        std::fs::remove_file(root.join("j.txt")).unwrap();
        let quote = app
            .quote_review_change(
                task,
                event.id,
                QuoteRange {
                    start_line: 1,
                    start_col: 0,
                    end_line: 1,
                    end_col: 0,
                },
            )
            .expect("quote");
        assert_eq!(quote.start_line, 2);
        assert_eq!(quote.end_line, 2);
        assert!(quote.insert.contains("> +beta"));
        assert!(quote.insert.contains(DEGRADED_NOTICE));
        assert!(!quote.insert.contains("alpha"));
    }

    #[test]
    fn an_ambiguous_change_block_is_not_located() {
        let root = tempdir("ambiguous");
        std::fs::write(root.join("k.txt"), "let x = 1;\nlet x = 1;\n").unwrap();
        let (mut app, task) = app_with_root(&root);
        report(&mut app, task, "k.txt", FileAction::Write);
        app.apply_agent_event(
            task,
            AgentEvent::Block {
                block: diff("k.txt", vec![DiffLine::Context("let x = 1;".into())]),
            },
        );

        let event = one_event(&app, task);
        assert!(!event.jump.is_allowed());
        assert!(event.jump.reason().unwrap().contains("多处匹配"));
    }

    #[test]
    fn a_rename_is_associated_only_when_both_ends_are_known() {
        let root = tempdir("rename");
        std::fs::write(root.join("old.txt"), "body\n").unwrap();
        std::fs::write(root.join("new.txt"), "body\n").unwrap();
        let (mut app, task) = app_with_root(&root);
        report(&mut app, task, "old.txt", FileAction::Write);
        report(&mut app, task, "new.txt", FileAction::Write);

        assert!(!app.record_rename(task, Path::new("old.txt"), Path::new("absent.txt")));
        assert!(app.record_rename(task, Path::new("old.txt"), Path::new("new.txt")));

        let files = app.review_files(task);
        let renamed = files
            .iter()
            .flat_map(|file| file.events.iter())
            .find(|event| event.kind == ChangeKind::Rename)
            .expect("rename event");
        assert_eq!(
            renamed.renamed_from.as_deref(),
            files::resolve_reported(&root, "old.txt").as_deref()
        );
    }

    #[test]
    fn a_file_too_large_to_verify_cannot_be_marked_reviewed() {
        let root = tempdir("truncated");
        std::fs::write(root.join("big.txt"), "x".repeat(600 * 1024)).unwrap();
        let (mut app, task) = app_with_root(&root);
        report(&mut app, task, "big.txt", FileAction::Write);

        let canonical = files::resolve_reported(&root, "big.txt").unwrap();
        let files = app.review_files(task);
        assert!(files[0]
            .mark_blocked
            .as_deref()
            .is_some_and(|reason| reason.contains(MARK_REFUSED)));
        assert!(app.mark_reviewed(task, &canonical).is_err());
    }

    #[test]
    fn event_ids_are_stable_across_rebuilds() {
        let root = tempdir("ids");
        std::fs::write(root.join("l.txt"), "alpha\n").unwrap();
        let (mut app, task) = app_with_root(&root);
        report(&mut app, task, "l.txt", FileAction::Write);
        app.apply_agent_event(
            task,
            AgentEvent::Block {
                block: diff("l.txt", vec![DiffLine::Add("alpha".into())]),
            },
        );

        let first = one_event(&app, task).id;
        let second = one_event(&app, task).id;
        assert_eq!(first, second);
    }

    fn full_range() -> QuoteRange {
        QuoteRange {
            start_line: 0,
            start_col: 0,
            end_line: 0,
            end_col: 0,
        }
    }
}
