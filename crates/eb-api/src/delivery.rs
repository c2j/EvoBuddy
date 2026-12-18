//! Artifact V3: delivery — marking final artifacts, binding a verifiable
//! complete version, and exporting with the copy bound to the verification.
//!
//! Three rules shape the module:
//!
//! - **A selection is evidence, not a click.** Marking a file as a final
//!   artifact says *which* file the user wants; binding a version says
//!   *which bytes*. Only a complete read (or an immutable complete snapshot)
//!   produces that evidence — a truncated preview never does, and
//!   「重新确认」 re-reads and re-verifies instead of trusting the click.
//!   Without a bound version nothing is exported, and nothing claims that
//!   the previewed version could be exported.
//! - **Copy and verification are one operation.** The export streams the
//!   source into a temporary file inside the destination while building the
//!   same cap-independent [`ContentEvidence`] the version was bound with,
//!   re-reads the temporary output to verify the bytes that will actually be
//!   published, and only then publishes. A source rewritten after the
//!   selection — or while the copy runs — never produces an output that
//!   looks successful.
//! - **The publish action itself never overwrites.** The temporary file is
//!   published with `link(2)`/`CreateHardLinkW`, which fails when the target
//!   exists; a target another process created between the check and the
//!   publish is therefore a conflict, not a silent overwrite. Every item
//!   reports its own outcome, and a batch with a conflict or a failure is
//!   never reported as fully successful.

use std::fs::{File, OpenOptions};
use std::io::{Read, Write};
use std::path::{Component, Path, PathBuf};

use crate::files::{
    self, Access, ContentEvidence, EvidenceBuilder, FileRegistry, GrantedBaseline, ObjectId,
    ObjectState, Probe,
};
use crate::model::App;

/// Bytes copied per chunk. The source is re-read at this granularity, so a
/// rewrite that lands mid-copy is seen by the verification rather than
/// hidden behind a single large read.
const COPY_CHUNK: usize = 64 * 1024;

/// Prefix of the temporary output written inside the destination directory.
const TEMP_PREFIX: &str = ".eb-export-";

/// How many temporary names are tried before the export gives up.
const TEMP_ATTEMPTS: u32 = 64;

/// Why one item did not produce an output. Every variant has words — the
/// panel never shows a bare failure.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum FailureKind {
    /// Outside the workspace with no live per-object grant.
    NotAuthorized,
    /// No verifiable complete version is bound to this selection.
    NoBoundVersion,
    /// The source no longer resolves to a file.
    SourceMissing,
    /// The object behind the path is not the one that was selected.
    SourceReplaced,
    /// The bytes on disk are not the bytes the selection bound.
    SourceChanged,
    /// Reading or writing was refused by the operating system.
    PermissionDenied,
    /// The destination ran out of space.
    NoSpace,
    /// The target path leaves the directory the user chose.
    TargetEscaped,
    /// The bytes about to be published are not the verified bytes.
    VerificationFailed,
    /// Anything else the filesystem reported.
    Io,
}

impl FailureKind {
    pub fn label(self) -> &'static str {
        match self {
            FailureKind::NotAuthorized => "未授权",
            FailureKind::NoBoundVersion => "未绑定版本",
            FailureKind::SourceMissing => "源文件丢失",
            FailureKind::SourceReplaced => "源文件已被替换",
            FailureKind::SourceChanged => "源文件已改写",
            FailureKind::PermissionDenied => "权限不足",
            FailureKind::NoSpace => "空间不足",
            FailureKind::TargetEscaped => "目标越界",
            FailureKind::VerificationFailed => "校验失败",
            FailureKind::Io => "读写失败",
        }
    }
}

/// Why a selection could not bind a verifiable complete version.
#[derive(Clone, PartialEq, Eq, Debug)]
pub enum SelectionRefusal {
    /// The path is not a file this task reliably reported.
    NoSuchEntry,
    /// Outside the workspace with no live grant.
    NotAuthorized,
    /// The path does not resolve to a file right now.
    Missing,
    /// The object behind the path is not the one that was authorized or
    /// read.
    Replaced,
    /// The only evidence is a preview the read cap cut short: it cannot
    /// vouch for a version, so nothing claims to export it.
    TruncatedPreview,
    /// The bytes could not be read completely.
    Unreadable(String),
}

impl SelectionRefusal {
    pub fn reason(&self) -> String {
        match self {
            SelectionRefusal::NoSuchEntry => "这个任务没有可靠报告过该文件".to_string(),
            SelectionRefusal::NotAuthorized => {
                "工作区外的文件需要用户明确授权后才能选定".to_string()
            }
            SelectionRefusal::Missing => "文件已不存在".to_string(),
            SelectionRefusal::Replaced => {
                "文件已被替换，需要重新授权或重新打开后再选定".to_string()
            }
            SelectionRefusal::TruncatedPreview => {
                "只有截断预览，无法确认完整版本，不能导出该版".to_string()
            }
            SelectionRefusal::Unreadable(reason) => format!("无法完整读取：{reason}"),
        }
    }
}

/// How a bound version was established.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum VersionSource {
    /// A complete read of the file, verified against its evidence.
    CompleteRead,
    /// An immutable snapshot that already held the whole file.
    CompleteSnapshot,
}

/// A verifiable complete version of one file. The evidence is the same
/// cap-independent block evidence a grant is acknowledged against, so the
/// export can check the bytes it actually copies without holding them.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SelectedVersion {
    /// Canonical target path — the identity the registry merges by.
    pub path: PathBuf,
    /// Bytes the version covers.
    pub size: u64,
    /// Object observed when the version was bound.
    pub object: Option<ObjectId>,
    /// (size, mtime) observed when the version was bound — a hint only.
    pub stamp: Option<(u64, i64, i64)>,
    /// How the evidence was produced.
    pub source: VersionSource,
    evidence: ContentEvidence,
}

impl SelectedVersion {
    /// A short, stable label for the bound bytes.
    pub fn version(&self) -> u64 {
        self.evidence.digest()
    }

    /// Whether a complete read's evidence is exactly this version.
    fn matches(&self, fresh: &ContentEvidence) -> bool {
        self.evidence.matches(fresh, false)
    }
}

/// The delivery-relevant facts of a bound version, for display.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct BoundVersion {
    pub version: u64,
    pub size: u64,
}

impl From<&SelectedVersion> for BoundVersion {
    fn from(version: &SelectedVersion) -> Self {
        BoundVersion {
            version: version.version(),
            size: version.size,
        }
    }
}

#[derive(Clone, Debug)]
struct PlanEntry {
    path: PathBuf,
    final_artifact: bool,
    version: Option<SelectedVersion>,
}

/// The task's delivery plan: which reported files are final artifacts and
/// which verifiable version each selection is bound to. Runtime-only, like
/// the registry it lives on — a restart starts empty.
#[derive(Clone, Debug, Default)]
pub struct DeliveryPlan {
    entries: Vec<PlanEntry>,
}

impl DeliveryPlan {
    fn slot(&mut self, path: &Path) -> &mut PlanEntry {
        if let Some(index) = self.entries.iter().position(|entry| entry.path == path) {
            return &mut self.entries[index];
        }
        self.entries.push(PlanEntry {
            path: path.to_path_buf(),
            final_artifact: false,
            version: None,
        });
        self.entries.last_mut().expect("just pushed")
    }

    /// Mark or unmark a file as a final artifact. Marking says which file
    /// the user wants delivered; it never binds a version.
    pub fn mark(&mut self, path: &Path, final_artifact: bool) {
        self.slot(path).final_artifact = final_artifact;
    }

    pub fn is_final(&self, path: &Path) -> bool {
        self.entries
            .iter()
            .find(|entry| entry.path == path)
            .is_some_and(|entry| entry.final_artifact)
    }

    pub fn version_for(&self, path: &Path) -> Option<&SelectedVersion> {
        self.entries
            .iter()
            .find(|entry| entry.path == path)
            .and_then(|entry| entry.version.as_ref())
    }

    pub(crate) fn set_version(&mut self, path: &Path, version: SelectedVersion) {
        self.slot(path).version = Some(version);
    }

    pub(crate) fn clear_version(&mut self, path: &Path) {
        if let Some(entry) = self.entries.iter_mut().find(|entry| entry.path == path) {
            entry.version = None;
        }
    }
}

/// One registry entry as the delivery page lists it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DeliveryRow {
    pub path: PathBuf,
    pub label: String,
    pub access: Access,
    pub state: ObjectState,
    /// The user marked this file as a final artifact.
    pub final_artifact: bool,
    /// The verifiable complete version bound to this selection.
    pub bound: Option<BoundVersion>,
    /// Why this row cannot be exported right now, when it cannot.
    pub blocked: Option<String>,
}

/// What one exported item ended up as.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ItemOutcome {
    /// The verified bytes were published at the target.
    Published { bytes: u64 },
    /// The target already existed — or was created first by another
    /// process. Nothing was overwritten.
    Conflict { reason: String },
    /// No output was produced; nothing at the target claims success.
    Failed { kind: FailureKind, reason: String },
}

impl ItemOutcome {
    pub fn is_published(&self) -> bool {
        matches!(self, ItemOutcome::Published { .. })
    }
}

/// One file in a batch export.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ExportItem {
    /// The source the selection is bound to.
    pub source: PathBuf,
    pub label: String,
    /// Where the output was headed, when a target could be computed.
    pub target: Option<PathBuf>,
    pub outcome: ItemOutcome,
}

/// The outcome of one batch export, item by item.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ExportReport {
    pub destination: PathBuf,
    pub items: Vec<ExportItem>,
}

impl ExportReport {
    pub fn published(&self) -> usize {
        self.items
            .iter()
            .filter(|item| item.outcome.is_published())
            .count()
    }

    pub fn conflicts(&self) -> usize {
        self.items
            .iter()
            .filter(|item| matches!(item.outcome, ItemOutcome::Conflict { .. }))
            .count()
    }

    pub fn failures(&self) -> usize {
        self.items
            .iter()
            .filter(|item| matches!(item.outcome, ItemOutcome::Failed { .. }))
            .count()
    }

    /// Whether every item was published. A batch with a conflict or a
    /// failure is never reported as fully successful — and an empty batch
    /// is not a success either.
    pub fn all_published(&self) -> bool {
        !self.items.is_empty() && self.items.iter().all(|item| item.outcome.is_published())
    }

    /// One line for the panel: how many published, conflicted and failed.
    pub fn summary(&self) -> String {
        format!(
            "成功 {} · 冲突 {} · 失败 {}",
            self.published(),
            self.conflicts(),
            self.failures()
        )
    }
}

/// Seams a test uses to land an event inside the export's own windows.
/// Production passes [`NoObserver`]; nothing here changes what the export
/// verifies.
pub trait ExportObserver {
    /// Runs after the source was opened and the first chunk copied, before
    /// the copy finishes — the window in which the source may be rewritten.
    fn during_copy(&mut self, _source: &Path) {}
    /// Runs after the target was checked and the output verified, before
    /// the publish action — the window another process may win.
    fn before_publish(&mut self, _target: &Path) {}
}

/// The production observer: no events, no behaviour change.
pub struct NoObserver;

impl ExportObserver for NoObserver {}

/// Why a publish action did not put the output in place.
enum PublishError {
    /// The target already exists — the publish action itself refuses to
    /// overwrite, whatever an earlier check believed.
    Exists,
    Io(std::io::Error),
}

/// What a target check found.
enum TargetCheck {
    Free,
    Conflict(String),
    Escaped(String),
}

/// Classify an IO failure so the panel can say what actually went wrong.
fn classify_io(error: &std::io::Error) -> (FailureKind, String) {
    let raw = error.raw_os_error();
    let no_space = match raw {
        #[cfg(unix)]
        Some(28) => true, // ENOSPC
        #[cfg(windows)]
        Some(112) => true, // ERROR_DISK_FULL
        _ => error.to_string().contains("No space left on device"),
    };
    if no_space {
        return (
            FailureKind::NoSpace,
            format!("目标目录空间不足，未写出任何内容（{error}）"),
        );
    }
    if error.kind() == std::io::ErrorKind::PermissionDenied {
        return (
            FailureKind::PermissionDenied,
            format!("权限不足，未写出任何内容（{error}）"),
        );
    }
    if error.kind() == std::io::ErrorKind::NotFound {
        return (
            FailureKind::SourceMissing,
            format!("源文件已丢失，未写出任何内容（{error}）"),
        );
    }
    (FailureKind::Io, format!("读写失败，未写出任何内容（{error}）"))
}

/// Read `path` completely and return evidence of exactly the bytes read.
///
/// The read is complete by construction — it runs to EOF — and the size
/// observed when the file was opened must match the bytes actually read, so
/// a file that grows or shrinks while it is being read cannot be bound as a
/// "complete version".
fn bind_complete_read(path: &Path) -> Result<SelectedVersion, SelectionRefusal> {
    let meta = std::fs::metadata(path).map_err(|error| {
        if error.kind() == std::io::ErrorKind::NotFound {
            SelectionRefusal::Missing
        } else {
            SelectionRefusal::Unreadable(error.to_string())
        }
    })?;
    if meta.is_dir() {
        return Err(SelectionRefusal::Unreadable("路径是目录".to_string()));
    }
    let mut file = File::open(path).map_err(|error| {
        if error.kind() == std::io::ErrorKind::NotFound {
            SelectionRefusal::Missing
        } else {
            SelectionRefusal::Unreadable(error.to_string())
        }
    })?;
    let mut builder = EvidenceBuilder::new();
    let mut buffer = vec![0u8; COPY_CHUNK];
    let mut read_total: u64 = 0;
    loop {
        let count = file
            .read(&mut buffer)
            .map_err(|error| SelectionRefusal::Unreadable(error.to_string()))?;
        if count == 0 {
            break;
        }
        builder.update(&buffer[..count]);
        read_total += count as u64;
    }
    if read_total != meta.len() {
        return Err(SelectionRefusal::Unreadable(
            "读取期间文件发生变化，无法确认完整版本".to_string(),
        ));
    }
    Ok(SelectedVersion {
        path: path.to_path_buf(),
        size: read_total,
        object: files::object_id(path),
        stamp: Some(files::stamp_of(&meta)),
        source: VersionSource::CompleteRead,
        evidence: builder.finish(),
    })
}

/// Where a source lands inside the destination: workspace files keep their
/// path relative to the task workspace, an authorized outside-workspace file
/// contributes only its file name. An absolute source path never reaches
/// the destination.
fn target_for(canon_root: Option<&Path>, source: &Path, destination: &Path) -> Result<PathBuf, String> {
    let relative = match canon_root.and_then(|root| source.strip_prefix(root).ok()) {
        Some(relative) if !relative.as_os_str().is_empty() => relative.to_path_buf(),
        _ => PathBuf::from(
            source
                .file_name()
                .ok_or_else(|| "源路径没有文件名，无法确定目标".to_string())?,
        ),
    };
    for component in relative.components() {
        if !matches!(component, Component::Normal(_)) {
            return Err("目标相对路径包含非法组件，已拒绝".to_string());
        }
    }
    Ok(destination.join(relative))
}

/// Whether `target` is free, already taken, or leaves the chosen directory
/// through a symlink. Existing components are resolved, so a link created
/// after the destination was chosen cannot smuggle the output elsewhere.
fn check_target(dest_canon: &Path, target: &Path) -> TargetCheck {
    let Ok(relative) = target.strip_prefix(dest_canon) else {
        return TargetCheck::Escaped("目标不在所选目录内，已拒绝".to_string());
    };
    let mut current = dest_canon.to_path_buf();
    for component in relative.components() {
        let Component::Normal(name) = component else {
            return TargetCheck::Escaped("目标相对路径包含非法组件，已拒绝".to_string());
        };
        current.push(name);
        let is_target = current == target;
        let Ok(meta) = std::fs::symlink_metadata(&current) else {
            continue;
        };
        if meta.file_type().is_symlink() {
            return match current.canonicalize() {
                Ok(resolved) if resolved.starts_with(dest_canon) => {
                    if is_target {
                        TargetCheck::Conflict("目标已存在（符号链接），未覆盖".to_string())
                    } else {
                        TargetCheck::Free
                    }
                }
                _ => TargetCheck::Escaped(
                    "目标路径经符号链接越出所选目录，已拒绝发布".to_string(),
                ),
            };
        }
        if is_target {
            return TargetCheck::Conflict("目标已存在同名文件，未覆盖".to_string());
        }
        return match current.canonicalize() {
            Ok(resolved) if resolved.starts_with(dest_canon) => TargetCheck::Free,
            _ => TargetCheck::Escaped("目标路径经符号链接越出所选目录，已拒绝发布".to_string()),
        };
    }
    TargetCheck::Free
}

/// Create the target's parent directories one component at a time, checking
/// after each one that the directory really is inside the chosen directory.
fn create_parents_inside(dest_canon: &Path, target: &Path) -> Result<(), (FailureKind, String)> {
    let Ok(relative) = target.strip_prefix(dest_canon) else {
        return Err((
            FailureKind::TargetEscaped,
            "目标不在所选目录内，已拒绝".to_string(),
        ));
    };
    let mut current = dest_canon.to_path_buf();
    for component in relative.components() {
        let Component::Normal(name) = component else {
            return Err((
                FailureKind::TargetEscaped,
                "目标相对路径包含非法组件，已拒绝".to_string(),
            ));
        };
        current.push(name);
        if current == target {
            break;
        }
        if std::fs::symlink_metadata(&current).is_err() {
            std::fs::create_dir(&current).map_err(|error| {
                let (kind, reason) = classify_io(&error);
                (kind, format!("无法创建目标目录：{reason}"))
            })?;
        }
        let resolved = current.canonicalize().map_err(|error| {
            (
                FailureKind::TargetEscaped,
                format!("无法确认目标目录位置，已拒绝发布（{error}）"),
            )
        })?;
        if !resolved.starts_with(dest_canon) {
            return Err((
                FailureKind::TargetEscaped,
                "目标目录经符号链接越出所选目录，已拒绝发布".to_string(),
            ));
        }
        if !resolved.is_dir() {
            return Err((
                FailureKind::Io,
                "目标路径上已存在同名文件，无法创建目录".to_string(),
            ));
        }
    }
    Ok(())
}

/// A fresh temporary output inside `directory`, created without clobbering
/// anything that is already there.
fn create_temp(directory: &Path, name: &str) -> Result<(PathBuf, File), std::io::Error> {
    let mut last = None;
    for attempt in 0..TEMP_ATTEMPTS {
        let candidate = directory.join(format!(
            "{TEMP_PREFIX}{}-{attempt}-{name}",
            std::process::id()
        ));
        match OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&candidate)
        {
            Ok(file) => return Ok((candidate, file)),
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
                last = Some(error);
            }
            Err(error) => return Err(error),
        }
    }
    Err(last.unwrap_or_else(|| {
        std::io::Error::new(
            std::io::ErrorKind::AlreadyExists,
            "无法创建临时输出文件",
        )
    }))
}

/// Stream `source` into `temp` while building the evidence of the bytes
/// actually copied. The observer's `during_copy` runs once the first chunk
/// is written, so a rewrite landing mid-copy is seen by the verification.
fn copy_and_evidence(
    source: &Path,
    temp: &mut File,
    observer: &mut dyn ExportObserver,
) -> Result<(u64, ContentEvidence), (FailureKind, String)> {
    let mut input = File::open(source).map_err(|error| classify_io(&error))?;
    let mut builder = EvidenceBuilder::new();
    let mut buffer = vec![0u8; COPY_CHUNK];
    let mut copied: u64 = 0;
    let mut announced = false;
    loop {
        let count = input.read(&mut buffer).map_err(|error| classify_io(&error))?;
        if count == 0 {
            break;
        }
        temp.write_all(&buffer[..count])
            .map_err(|error| classify_io(&error))?;
        builder.update(&buffer[..count]);
        copied += count as u64;
        if !announced {
            announced = true;
            observer.during_copy(source);
        }
    }
    temp.flush().map_err(|error| classify_io(&error))?;
    Ok((copied, builder.finish()))
}

/// Evidence of what a file on disk actually holds right now.
fn evidence_of(path: &Path) -> Result<ContentEvidence, (FailureKind, String)> {
    let mut file = File::open(path).map_err(|error| classify_io(&error))?;
    let mut builder = EvidenceBuilder::new();
    let mut buffer = vec![0u8; COPY_CHUNK];
    loop {
        let count = file.read(&mut buffer).map_err(|error| classify_io(&error))?;
        if count == 0 {
            break;
        }
        builder.update(&buffer[..count]);
    }
    Ok(builder.finish())
}

/// Publish `temp` at `target` without ever overwriting: a hard link fails
/// when the target exists, which is what makes the publish action itself —
/// not the check before it — the guarantee.
///
/// Filesystems that cannot hard-link (exFAT sticks, some network shares) fall
/// back to an exclusive create plus a copy of the verified temporary output;
/// `create_new` refuses an existing target just as `link(2)` does, and the
/// published bytes are verified afterwards either way.
fn publish_no_clobber(temp: &Path, target: &Path) -> Result<(), PublishError> {
    match std::fs::hard_link(temp, target) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
            Err(PublishError::Exists)
        }
        Err(_) => publish_exclusive_copy(temp, target),
    }
}

/// The no-hard-link publish: create the target exclusively, then copy the
/// verified temporary output into it. A failed copy removes the target again,
/// so nothing half-written is left to look successful.
fn publish_exclusive_copy(temp: &Path, target: &Path) -> Result<(), PublishError> {
    let mut output = OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(target)
        .map_err(|error| {
            if error.kind() == std::io::ErrorKind::AlreadyExists {
                PublishError::Exists
            } else {
                PublishError::Io(error)
            }
        })?;
    let copied = (|| -> std::io::Result<()> {
        let mut input = File::open(temp)?;
        let mut buffer = vec![0u8; COPY_CHUNK];
        loop {
            let count = input.read(&mut buffer)?;
            if count == 0 {
                break;
            }
            output.write_all(&buffer[..count])?;
        }
        output.flush()
    })();
    drop(output);
    match copied {
        Ok(()) => Ok(()),
        Err(error) => {
            let _ = std::fs::remove_file(target);
            Err(PublishError::Io(error))
        }
    }
}

/// One item's whole export: resolve, check, copy while verifying, verify the
/// output, then publish without overwriting. Every failure removes the
/// temporary output, so nothing at the target can look successful.
fn export_one(
    dest_canon: &Path,
    source: &Path,
    version: &SelectedVersion,
    target: &Path,
    observer: &mut dyn ExportObserver,
) -> ItemOutcome {
    // The source must still be the object the selection bound.
    match files::probe(source) {
        Probe::Missing => {
            return ItemOutcome::Failed {
                kind: FailureKind::SourceMissing,
                reason: "源文件已丢失，未写出任何内容".to_string(),
            }
        }
        Probe::Present { is_dir: true, .. } => {
            return ItemOutcome::Failed {
                kind: FailureKind::SourceReplaced,
                reason: "源路径现在是目录，未写出任何内容".to_string(),
            }
        }
        Probe::Present { object, .. } => {
            if let (Some(bound), Some(now)) = (version.object, object) {
                if bound != now {
                    return ItemOutcome::Failed {
                        kind: FailureKind::SourceReplaced,
                        reason: "源文件已被替换，未导出所选版本；请重新确认版本".to_string(),
                    };
                }
            }
        }
        Probe::Unknown => {
            return ItemOutcome::Failed {
                kind: FailureKind::Io,
                reason: "无法确认源文件状态，未写出任何内容".to_string(),
            }
        }
    }

    match check_target(dest_canon, target) {
        TargetCheck::Free => {}
        TargetCheck::Conflict(reason) => return ItemOutcome::Conflict { reason },
        TargetCheck::Escaped(reason) => {
            return ItemOutcome::Failed {
                kind: FailureKind::TargetEscaped,
                reason,
            }
        }
    }
    if let Err((kind, reason)) = create_parents_inside(dest_canon, target) {
        return ItemOutcome::Failed { kind, reason };
    }

    let name = target
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_else(|| "output".to_string());
    let (temp_path, mut temp) = match create_temp(dest_canon, &name) {
        Ok(pair) => pair,
        Err(error) => {
            let (kind, reason) = classify_io(&error);
            return ItemOutcome::Failed { kind, reason };
        }
    };
    let outcome = export_with_temp(dest_canon, source, version, target, &temp_path, &mut temp, observer);
    let _ = std::fs::remove_file(&temp_path);
    outcome
}

fn export_with_temp(
    dest_canon: &Path,
    source: &Path,
    version: &SelectedVersion,
    target: &Path,
    temp_path: &Path,
    temp: &mut File,
    observer: &mut dyn ExportObserver,
) -> ItemOutcome {
    let (copied, fresh) = match copy_and_evidence(source, temp, observer) {
        Ok(pair) => pair,
        Err((kind, reason)) => return ItemOutcome::Failed { kind, reason },
    };
    // The bytes actually copied must be the version the selection bound: a
    // file rewritten after the selection, or while the copy ran, never
    // becomes an output that looks successful.
    if !version.matches(&fresh) {
        return ItemOutcome::Failed {
            kind: FailureKind::SourceChanged,
            reason: "源文件在选定后已被改写，未导出所选版本；请重新确认版本".to_string(),
        };
    }
    // Verify the output itself — the bytes that will actually be published —
    // rather than trusting the copy loop's own accounting.
    let written = match evidence_of(temp_path) {
        Ok(evidence) => evidence,
        Err((kind, reason)) => return ItemOutcome::Failed { kind, reason },
    };
    if !version.matches(&written) || copied != version.size {
        return ItemOutcome::Failed {
            kind: FailureKind::VerificationFailed,
            reason: "待发布的输出与所选版本不一致，未发布任何内容".to_string(),
        };
    }

    // The window another process can win: the check above already ran, so
    // the publish action itself has to refuse to overwrite.
    observer.before_publish(target);
    match check_target(dest_canon, target) {
        TargetCheck::Free => {}
        TargetCheck::Conflict(reason) => return ItemOutcome::Conflict { reason },
        TargetCheck::Escaped(reason) => {
            return ItemOutcome::Failed {
                kind: FailureKind::TargetEscaped,
                reason,
            }
        }
    }
    match publish_no_clobber(temp_path, target) {
        Ok(()) => {}
        Err(PublishError::Exists) => {
            return ItemOutcome::Conflict {
                reason: "目标在发布前已被其他进程创建，按冲突处理，未覆盖".to_string(),
            }
        }
        Err(PublishError::Io(error)) => {
            let (kind, reason) = classify_io(&error);
            return ItemOutcome::Failed { kind, reason };
        }
    }
    // The published path must still be inside the directory the user chose;
    // a component swapped for a link after the check must not leave output
    // outside it.
    match target.canonicalize() {
        Ok(resolved) if resolved.starts_with(dest_canon) => {}
        Ok(_) => {
            let _ = std::fs::remove_file(target);
            return ItemOutcome::Failed {
                kind: FailureKind::TargetEscaped,
                reason: "目标路径经符号链接越出所选目录，已撤回发布".to_string(),
            };
        }
        Err(error) => {
            let _ = std::fs::remove_file(target);
            let (kind, reason) = classify_io(&error);
            return ItemOutcome::Failed { kind, reason };
        }
    }
    // The bytes that actually landed at the target are verified too — the
    // published file, not a promise about it.
    match evidence_of(target) {
        Ok(published) if version.matches(&published) => {}
        Ok(_) => {
            let _ = std::fs::remove_file(target);
            return ItemOutcome::Failed {
                kind: FailureKind::VerificationFailed,
                reason: "已发布的内容与所选版本不一致，已撤回".to_string(),
            };
        }
        Err((kind, reason)) => {
            let _ = std::fs::remove_file(target);
            return ItemOutcome::Failed { kind, reason };
        }
    }
    ItemOutcome::Published { bytes: copied }
}

/// How `path` is authorized for this task right now.
fn access_of(registry: &FileRegistry, canon_root: &Path, path: &Path) -> Access {
    registry
        .entries()
        .iter()
        .find(|entry| entry.path == path)
        .map(|entry| entry.access(canon_root))
        .unwrap_or_else(|| {
            if path.starts_with(canon_root) {
                Access::Workspace
            } else {
                Access::External
            }
        })
}

impl App {
    /// The task's delivery rows, in registry report order.
    pub fn delivery_rows(&self, task: usize) -> Vec<DeliveryRow> {
        let Some(task_ref) = self.tasks.get(task) else {
            return Vec::new();
        };
        let root = crate::model::task_file_root(&self.workspaces, task_ref);
        let canon_root = files::canonical_root(&root);
        task_ref
            .files
            .entries()
            .iter()
            .map(|entry| {
                let access = entry.access(&canon_root);
                let bound = task_ref
                    .files
                    .delivery()
                    .version_for(&entry.path)
                    .map(BoundVersion::from);
                let blocked = match (access, entry.state) {
                    (Access::External, _) => Some("工作区外的文件需要用户明确授权".to_string()),
                    (_, ObjectState::Missing) => Some("文件已不存在".to_string()),
                    (_, ObjectState::Replaced) if access != Access::Workspace => {
                        Some("文件已被替换，需要重新授权".to_string())
                    }
                    _ if bound.is_none() => {
                        Some("尚未绑定可验证的完整版本，不能导出".to_string())
                    }
                    _ => None,
                };
                DeliveryRow {
                    path: entry.path.clone(),
                    label: entry.label(&canon_root),
                    access,
                    state: entry.state,
                    final_artifact: task_ref.files.delivery().is_final(&entry.path),
                    bound,
                    blocked,
                }
            })
            .collect()
    }

    /// Mark or unmark a reported file as a final artifact. Marking records
    /// the user's choice; it never binds a version and never exports.
    pub fn mark_delivery_final(
        &mut self,
        task: usize,
        path: &Path,
        final_artifact: bool,
    ) -> Result<(), String> {
        let Some(task_ref) = self.tasks.get_mut(task) else {
            return Err("no such task".to_string());
        };
        let root = crate::model::task_file_root(&self.workspaces, task_ref);
        let canon = files::resolve_reported(&root, &path.to_string_lossy())
            .ok_or_else(|| "无法解析该路径".to_string())?;
        if !task_ref.files.entries().iter().any(|entry| entry.path == canon) {
            return Err("这个任务没有可靠报告过该文件".to_string());
        }
        task_ref.files.delivery_mut().mark(&canon, final_artifact);
        Ok(())
    }

    /// Bind a verifiable complete version to a selection by reading the whole
    /// file and evidencing exactly the bytes read.
    pub fn bind_delivery_version(&mut self, task: usize, path: &Path) -> Result<BoundVersion, String> {
        let (canon, version) = self.bind_delivery(task, path, false)?;
        let bound = BoundVersion::from(&version);
        self.tasks[task]
            .files
            .delivery_mut()
            .set_version(&canon, version);
        Ok(bound)
    }

    /// 「重新确认当前版本」: re-establish the evidence by reading the whole
    /// file again. The click itself is not evidence — a version is only ever
    /// bound by a complete read or an immutable complete snapshot.
    pub fn reconfirm_delivery_version(
        &mut self,
        task: usize,
        path: &Path,
    ) -> Result<BoundVersion, String> {
        self.bind_delivery_version(task, path)
    }

    /// Bind the version the panel is already showing — only when that
    /// snapshot holds the whole file. A truncated preview can never stand in
    /// for a version, so it refuses instead of claiming the previewed
    /// version could be exported.
    pub fn bind_delivery_version_from_snapshot(
        &mut self,
        task: usize,
        path: &Path,
    ) -> Result<BoundVersion, String> {
        let (canon, version) = self.bind_delivery(task, path, true)?;
        let bound = BoundVersion::from(&version);
        self.tasks[task]
            .files
            .delivery_mut()
            .set_version(&canon, version);
        Ok(bound)
    }

    /// Drop the bound version of a selection — the file moved on and the
    /// user has not re-confirmed it.
    pub fn clear_delivery_version(&mut self, task: usize, path: &Path) {
        let Some(task_ref) = self.tasks.get_mut(task) else {
            return;
        };
        let root = crate::model::task_file_root(&self.workspaces, task_ref);
        if let Some(canon) = files::resolve_reported(&root, &path.to_string_lossy()) {
            task_ref.files.delivery_mut().clear_version(&canon);
        }
    }

    fn bind_delivery(
        &mut self,
        task: usize,
        path: &Path,
        from_snapshot: bool,
    ) -> Result<(PathBuf, SelectedVersion), String> {
        let Some(task_ref) = self.tasks.get(task) else {
            return Err("no such task".to_string());
        };
        let root = crate::model::task_file_root(&self.workspaces, task_ref);
        let canon_root = files::canonical_root(&root);
        let canon = files::resolve_reported(&root, &path.to_string_lossy())
            .ok_or_else(|| SelectionRefusal::NoSuchEntry.reason())?;
        let entry = task_ref
            .files
            .entries()
            .iter()
            .find(|entry| entry.path == canon);
        if entry.is_none() {
            return Err(SelectionRefusal::NoSuchEntry.reason());
        }
        let access = access_of(&task_ref.files, &canon_root, &canon);
        if access == Access::External {
            return Err(SelectionRefusal::NotAuthorized.reason());
        }
        if let Some(entry) = entry {
            match entry.state {
                ObjectState::Missing => return Err(SelectionRefusal::Missing.reason()),
                ObjectState::Replaced if access != Access::Workspace => {
                    return Err(SelectionRefusal::Replaced.reason())
                }
                _ => {}
            }
        }
        // A path that now resolves elsewhere is a retarget, not the file the
        // selection was made against.
        if files::canonicalize_lenient(&canon) != canon {
            return Err(SelectionRefusal::Replaced.reason());
        }

        if from_snapshot {
            let reading = task_ref
                .reading
                .as_ref()
                .filter(|reading| reading.path == canon)
                .ok_or_else(|| {
                    SelectionRefusal::Unreadable("当前没有这个文件的阅读快照".to_string()).reason()
                })?;
            if reading.object_replaced {
                return Err(SelectionRefusal::Replaced.reason());
            }
            let snapshot = reading.snapshot.as_ref().ok_or_else(|| {
                SelectionRefusal::Unreadable("阅读快照没有可用的字节".to_string()).reason()
            })?;
            if snapshot.truncated {
                return Err(SelectionRefusal::TruncatedPreview.reason());
            }
            let size = snapshot.bytes.len() as u64;
            if snapshot.file_size != size {
                return Err(SelectionRefusal::TruncatedPreview.reason());
            }
            let version = SelectedVersion {
                path: canon.clone(),
                size,
                object: snapshot.object,
                stamp: snapshot.stamp,
                source: VersionSource::CompleteSnapshot,
                evidence: ContentEvidence::of(&snapshot.bytes),
            };
            return Ok((canon, version));
        }

        let version = bind_complete_read(&canon).map_err(|refusal| refusal.reason())?;
        // A granted (outside-workspace) file is only ever bound against the
        // content its grant acknowledged: on weak identity the object id
        // cannot prove a swap, so the bytes decide.
        if access == Access::Granted {
            match task_ref.files.granted_baseline_for(&canon) {
                GrantedBaseline::Content(acknowledged) => {
                    if !acknowledged.matches(&version.evidence, false) {
                        return Err(SelectionRefusal::Replaced.reason());
                    }
                }
                GrantedBaseline::Undisplayable => {
                    return Err(SelectionRefusal::Replaced.reason());
                }
                GrantedBaseline::Unbound => {}
            }
        }
        Ok((canon, version))
    }

    /// Batch-export every file marked as a final artifact into
    /// `destination`.
    pub fn export_delivery(&mut self, task: usize, destination: &Path) -> ExportReport {
        self.export_delivery_with(task, destination, &mut NoObserver)
    }

    /// [`Self::export_delivery`] with the seams a test uses to land an event
    /// inside the export's own windows.
    pub fn export_delivery_with(
        &mut self,
        task: usize,
        destination: &Path,
        observer: &mut dyn ExportObserver,
    ) -> ExportReport {
        let Some(task_ref) = self.tasks.get_mut(task) else {
            return ExportReport {
                destination: destination.to_path_buf(),
                items: Vec::new(),
            };
        };
        // Row badges and states reflect the last probe; refresh so a file
        // deleted or replaced since the last report is refused here.
        task_ref.files.refresh();

        let root = crate::model::task_file_root(&self.workspaces, task_ref);
        let canon_root = files::canonical_root(&root);
        let dest_canon = destination.canonicalize();
        let dest_problem = match &dest_canon {
            Ok(resolved) if resolved.is_dir() => None,
            Ok(_) => Some("所选目标不是目录".to_string()),
            Err(error) => Some(format!("无法确认目标目录（{error}）")),
        };

        let mut items = Vec::new();
        let mut claimed: Vec<PathBuf> = Vec::new();
        let entries: Vec<(PathBuf, String)> = task_ref
            .files
            .entries()
            .iter()
            .map(|entry| (entry.path.clone(), entry.label(&canon_root)))
            .collect();
        for (path, label) in entries {
            if !task_ref.files.delivery().is_final(&path) {
                continue;
            }
            let mut item = ExportItem {
                source: path.clone(),
                label: label.clone(),
                target: None,
                outcome: ItemOutcome::Failed {
                    kind: FailureKind::Io,
                    reason: "未导出".to_string(),
                },
            };
            if let Some(reason) = &dest_problem {
                item.outcome = ItemOutcome::Failed {
                    kind: FailureKind::Io,
                    reason: format!("{reason}，未写出任何内容"),
                };
                items.push(item);
                continue;
            }
            let dest_canon = dest_canon.as_ref().expect("checked above");
            let access = access_of(&task_ref.files, &canon_root, &path);
            if access == Access::External {
                item.outcome = ItemOutcome::Failed {
                    kind: FailureKind::NotAuthorized,
                    reason: "工作区外的文件未获授权，未写出任何内容".to_string(),
                };
                items.push(item);
                continue;
            }
            let Some(version) = task_ref.files.delivery().version_for(&path).cloned() else {
                item.outcome = ItemOutcome::Failed {
                    kind: FailureKind::NoBoundVersion,
                    reason: "尚未绑定可验证的完整版本，未导出；请先确认版本".to_string(),
                };
                items.push(item);
                continue;
            };
            let state = task_ref
                .files
                .entries()
                .iter()
                .find(|entry| entry.path == path)
                .map(|entry| entry.state);
            match state {
                Some(ObjectState::Missing) => {
                    item.outcome = ItemOutcome::Failed {
                        kind: FailureKind::SourceMissing,
                        reason: "源文件已丢失，未写出任何内容".to_string(),
                    };
                    items.push(item);
                    continue;
                }
                Some(ObjectState::Replaced) if access != Access::Workspace => {
                    item.outcome = ItemOutcome::Failed {
                        kind: FailureKind::SourceReplaced,
                        reason: "源文件已被替换，未导出所选版本".to_string(),
                    };
                    items.push(item);
                    continue;
                }
                _ => {}
            }
            // A path that now resolves elsewhere is a retarget.
            if files::canonicalize_lenient(&path) != path {
                item.outcome = ItemOutcome::Failed {
                    kind: FailureKind::SourceReplaced,
                    reason: "源路径已指向其他文件，未导出所选版本".to_string(),
                };
                items.push(item);
                continue;
            }
            let target = match target_for(Some(&canon_root), &path, dest_canon) {
                Ok(target) => target,
                Err(reason) => {
                    item.outcome = ItemOutcome::Failed {
                        kind: FailureKind::Io,
                        reason,
                    };
                    items.push(item);
                    continue;
                }
            };
            if claimed.iter().any(|seen| *seen == target) {
                item.target = Some(target);
                item.outcome = ItemOutcome::Conflict {
                    reason: "同一批次中已有文件写入该目标，按冲突处理，未覆盖".to_string(),
                };
                items.push(item);
                continue;
            }
            claimed.push(target.clone());
            item.target = Some(target.clone());
            item.outcome = export_one(dest_canon, &path, &version, &target, observer);
            items.push(item);
        }

        ExportReport {
            destination: dest_canon.unwrap_or_else(|_| destination.to_path_buf()),
            items,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::files::{FileAction, FileTouch};
    use crate::model::{App, Workspace, WorkspaceState};

    fn tempdir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("eb-delivery-{tag}-{}", std::process::id()));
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
        let task = app.begin_task("deliver it").unwrap();
        app.tasks[task].workspace_id = Some("w".into());
        (app, task)
    }

    fn report(app: &mut App, task: usize, root: &Path, name: &str) {
        app.tasks[task].files.report(
            root,
            &FileTouch {
                path: name.to_string(),
                action: FileAction::Write,
            },
        );
    }

    fn select(app: &mut App, task: usize, root: &Path, name: &str) {
        report(app, task, root, name);
        app.mark_delivery_final(task, &root.join(name), true).unwrap();
        app.bind_delivery_version(task, &root.join(name)).unwrap();
    }

    /// An observer that runs one closure at a chosen seam.
    struct Hook {
        during_copy: Option<Box<dyn FnMut(&Path)>>,
        before_publish: Option<Box<dyn FnMut(&Path)>>,
    }

    impl Hook {
        fn new() -> Self {
            Hook {
                during_copy: None,
                before_publish: None,
            }
        }
        fn during_copy(mut self, hook: impl FnMut(&Path) + 'static) -> Self {
            self.during_copy = Some(Box::new(hook));
            self
        }
        fn before_publish(mut self, hook: impl FnMut(&Path) + 'static) -> Self {
            self.before_publish = Some(Box::new(hook));
            self
        }
    }

    impl ExportObserver for Hook {
        fn during_copy(&mut self, source: &Path) {
            if let Some(hook) = self.during_copy.as_mut() {
                hook(source);
            }
        }
        fn before_publish(&mut self, target: &Path) {
            if let Some(hook) = self.before_publish.as_mut() {
                hook(target);
            }
        }
    }

    fn outcome_of(report: &ExportReport, index: usize) -> &ItemOutcome {
        &report.items[index].outcome
    }

    #[test]
    fn a_selected_final_report_and_data_export_with_their_structure() {
        let root = tempdir("happy");
        let out = tempdir("happy-out");
        std::fs::create_dir_all(root.join("reports")).unwrap();
        std::fs::create_dir_all(root.join("data")).unwrap();
        std::fs::write(root.join("reports/final.md"), "# final report\n").unwrap();
        std::fs::write(root.join("data/rows.csv"), "a,b\n1,2\n").unwrap();
        std::fs::write(root.join("scratch.tmp"), "intermediate\n").unwrap();

        let (mut app, task) = app_with_root(&root);
        select(&mut app, task, &root, "reports/final.md");
        select(&mut app, task, &root, "data/rows.csv");
        // An intermediate file is reported but never marked final.
        report(&mut app, task, &root, "scratch.tmp");

        let report = app.export_delivery(task, &out);
        assert_eq!(report.items.len(), 2, "only the marked finals export");
        assert!(report.all_published(), "{}", report.summary());
        assert_eq!(report.published(), 2);
        assert_eq!(
            std::fs::read_to_string(out.join("reports/final.md")).unwrap(),
            "# final report\n"
        );
        assert_eq!(
            std::fs::read_to_string(out.join("data/rows.csv")).unwrap(),
            "a,b\n1,2\n"
        );
        assert!(
            !out.join("scratch.tmp").exists(),
            "an intermediate file is filtered out"
        );
        // No absolute source path reached the destination.
        let mut dirs = Vec::new();
        for entry in std::fs::read_dir(&out).unwrap() {
            dirs.push(entry.unwrap().file_name().to_string_lossy().into_owned());
        }
        dirs.sort();
        assert_eq!(dirs, vec!["data".to_string(), "reports".to_string()]);

        std::fs::remove_dir_all(&root).unwrap();
        std::fs::remove_dir_all(&out).unwrap();
    }

    #[test]
    fn an_authorized_outside_workspace_file_lands_under_its_file_name_only() {
        let root = tempdir("outside");
        let outside = tempdir("outside-src");
        let out = tempdir("outside-out");
        std::fs::write(outside.join("notes.txt"), "outside notes\n").unwrap();

        let (mut app, task) = app_with_root(&root);
        let source = outside.join("notes.txt");
        app.tasks[task].files.report(
            &root,
            &FileTouch {
                path: source.display().to_string(),
                action: FileAction::Write,
            },
        );
        assert!(
            app.grant_artifact_file(task, &source),
            "the user authorizes the single object"
        );
        app.mark_delivery_final(task, &source, true).unwrap();
        app.bind_delivery_version(task, &source).unwrap();

        let report = app.export_delivery(task, &out);
        assert!(report.all_published(), "{}", report.summary());
        let target = report.items[0].target.clone().expect("a target was computed");
        assert_eq!(
            target.file_name().unwrap().to_string_lossy(),
            "notes.txt",
            "only the file name reaches the destination"
        );
        assert_eq!(
            target.parent().unwrap().canonicalize().unwrap(),
            out.canonicalize().unwrap(),
            "the output stays inside the chosen directory"
        );
        assert_eq!(
            std::fs::read_to_string(out.join("notes.txt")).unwrap(),
            "outside notes\n"
        );

        std::fs::remove_dir_all(&root).unwrap();
        std::fs::remove_dir_all(&outside).unwrap();
        std::fs::remove_dir_all(&out).unwrap();
    }

    #[test]
    fn a_truncated_preview_never_binds_a_version_and_nothing_is_exported() {
        let root = tempdir("truncated");
        let out = tempdir("truncated-out");
        let body = "x".repeat(6 * 1024 * 1024);
        std::fs::write(root.join("big.log"), &body).unwrap();

        let (mut app, task) = app_with_root(&root);
        report(&mut app, task, &root, "big.log");
        app.open_reading(
            task,
            &root.join("big.log"),
            crate::reading::ReadIntent::AgentPreview,
            &crate::reading::FsBackend,
        );
        let status = app.reading(task).unwrap().status;
        assert_eq!(status, crate::reading::ReadStatus::Truncated);
        app.mark_delivery_final(task, &root.join("big.log"), true)
            .unwrap();

        // Only a truncated preview exists: binding from it refuses, and a
        // click alone is not evidence.
        let refused = app.bind_delivery_version_from_snapshot(task, &root.join("big.log"));
        assert!(refused.is_err(), "a truncated preview must not bind");
        assert!(refused.unwrap_err().contains("截断"));

        let report = app.export_delivery(task, &out);
        assert_eq!(report.items.len(), 1);
        assert!(matches!(
            outcome_of(&report, 0),
            ItemOutcome::Failed {
                kind: FailureKind::NoBoundVersion,
                ..
            }
        ));
        assert!(!report.all_published());
        assert!(
            std::fs::read_dir(&out).unwrap().next().is_none(),
            "nothing may be written for a selection without a version"
        );

        // Re-confirming performs a complete read: only then is there a
        // verifiable version to export.
        app.reconfirm_delivery_version(task, &root.join("big.log"))
            .unwrap();
        let report = app.export_delivery(task, &out);
        assert!(report.all_published(), "{}", report.summary());
        assert_eq!(
            std::fs::metadata(out.join("big.log")).unwrap().len(),
            body.len() as u64
        );

        std::fs::remove_dir_all(&root).unwrap();
        std::fs::remove_dir_all(&out).unwrap();
    }

    #[test]
    fn a_rewrite_after_the_selection_is_never_silently_exported() {
        let root = tempdir("rewritten");
        let out = tempdir("rewritten-out");
        std::fs::write(root.join("report.md"), "selected version\n").unwrap();

        let (mut app, task) = app_with_root(&root);
        select(&mut app, task, &root, "report.md");

        std::fs::write(root.join("report.md"), "newer version\n").unwrap();
        let report = app.export_delivery(task, &out);
        assert_eq!(report.items.len(), 1);
        assert!(matches!(
            outcome_of(&report, 0),
            ItemOutcome::Failed {
                kind: FailureKind::SourceChanged,
                ..
            }
        ));
        assert!(!out.join("report.md").exists(), "no output was published");
        assert!(!report.all_published());

        // Re-confirming binds the new version; only then can it be exported.
        app.reconfirm_delivery_version(task, &root.join("report.md"))
            .unwrap();
        let report = app.export_delivery(task, &out);
        assert!(report.all_published(), "{}", report.summary());
        assert_eq!(
            std::fs::read_to_string(out.join("report.md")).unwrap(),
            "newer version\n"
        );

        std::fs::remove_dir_all(&root).unwrap();
        std::fs::remove_dir_all(&out).unwrap();
    }

    #[test]
    fn a_rewrite_during_the_copy_produces_no_output() {
        let root = tempdir("midcopy");
        let out = tempdir("midcopy-out");
        let body = "a".repeat(4 * COPY_CHUNK);
        std::fs::write(root.join("data.bin"), &body).unwrap();

        let (mut app, task) = app_with_root(&root);
        select(&mut app, task, &root, "data.bin");

        let mut hook = Hook::new().during_copy(|source| {
            std::fs::write(source, "b".repeat(8 * COPY_CHUNK)).unwrap();
        });
        let report = app.export_delivery_with(task, &out, &mut hook);
        assert_eq!(report.items.len(), 1);
        assert!(
            !outcome_of(&report, 0).is_published(),
            "a source rewritten mid-copy must not publish"
        );
        assert!(!out.join("data.bin").exists(), "no wrong version on disk");
        assert!(
            std::fs::read_dir(&out)
                .unwrap()
                .all(|entry| !entry
                    .unwrap()
                    .file_name()
                    .to_string_lossy()
                    .starts_with(TEMP_PREFIX)),
            "no temporary output is left behind"
        );

        std::fs::remove_dir_all(&root).unwrap();
        std::fs::remove_dir_all(&out).unwrap();
    }

    #[test]
    fn an_existing_target_is_a_conflict_and_is_never_overwritten() {
        let root = tempdir("conflict");
        let out = tempdir("conflict-out");
        std::fs::write(root.join("report.md"), "new content\n").unwrap();
        std::fs::write(out.join("report.md"), "already there\n").unwrap();

        let (mut app, task) = app_with_root(&root);
        select(&mut app, task, &root, "report.md");

        let report = app.export_delivery(task, &out);
        assert_eq!(report.conflicts(), 1);
        assert!(!report.all_published());
        assert_eq!(
            std::fs::read_to_string(out.join("report.md")).unwrap(),
            "already there\n",
            "the existing target is untouched"
        );

        std::fs::remove_dir_all(&root).unwrap();
        std::fs::remove_dir_all(&out).unwrap();
    }

    #[test]
    fn a_target_created_between_the_check_and_the_publish_is_a_conflict() {
        let root = tempdir("race");
        let out = tempdir("race-out");
        std::fs::write(root.join("report.md"), "mine\n").unwrap();

        let (mut app, task) = app_with_root(&root);
        select(&mut app, task, &root, "report.md");

        let mut hook = Hook::new().before_publish(|target| {
            std::fs::write(target, "theirs\n").unwrap();
        });
        let report = app.export_delivery_with(task, &out, &mut hook);
        assert_eq!(report.conflicts(), 1, "{}", report.summary());
        assert!(!report.all_published());
        assert_eq!(
            std::fs::read_to_string(out.join("report.md")).unwrap(),
            "theirs\n",
            "the publish action itself must not overwrite"
        );

        std::fs::remove_dir_all(&root).unwrap();
        std::fs::remove_dir_all(&out).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn a_target_reaching_outside_through_a_symlink_is_refused() {
        let root = tempdir("escape");
        let out = tempdir("escape-out");
        let elsewhere = tempdir("escape-elsewhere");
        std::fs::write(root.join("report.md"), "content\n").unwrap();
        // The destination holds a link that points outside it.
        std::os::unix::fs::symlink(&elsewhere, out.join("linked")).unwrap();

        let (mut app, task) = app_with_root(&root);
        app.tasks[task].files.report(
            &root,
            &FileTouch {
                path: "report.md".into(),
                action: FileAction::Write,
            },
        );
        app.mark_delivery_final(task, &root.join("report.md"), true)
            .unwrap();
        app.bind_delivery_version(task, &root.join("report.md"))
            .unwrap();

        // The source keeps its workspace-relative shape, so the escape has
        // to come from the destination side: a link standing where a
        // directory component is expected.
        std::fs::create_dir_all(root.join("sub")).unwrap();
        std::fs::write(root.join("sub/inner.md"), "inner\n").unwrap();
        report(&mut app, task, &root, "sub/inner.md");
        app.mark_delivery_final(task, &root.join("sub/inner.md"), true)
            .unwrap();
        app.bind_delivery_version(task, &root.join("sub/inner.md"))
            .unwrap();
        std::os::unix::fs::symlink(&elsewhere, out.join("sub")).unwrap();

        let report = app.export_delivery(task, &out);
        let inner = report
            .items
            .iter()
            .find(|item| item.source.ends_with("sub/inner.md"))
            .expect("the nested file is part of the batch");
        assert!(
            matches!(
                inner.outcome,
                ItemOutcome::Failed {
                    kind: FailureKind::TargetEscaped,
                    ..
                }
            ),
            "a symlinked directory component must not receive output: {:?}",
            inner.outcome
        );
        assert!(
            !elsewhere.join("inner.md").exists(),
            "nothing is written outside the chosen directory"
        );

        std::fs::remove_dir_all(&root).unwrap();
        std::fs::remove_dir_all(&out).unwrap();
        std::fs::remove_dir_all(&elsewhere).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn a_target_symlink_pointing_outside_is_refused_even_when_it_dangles() {
        let root = tempdir("dangling");
        let out = tempdir("dangling-out");
        let elsewhere = tempdir("dangling-elsewhere");
        std::fs::write(root.join("report.md"), "content\n").unwrap();
        std::os::unix::fs::symlink(elsewhere.join("report.md"), out.join("report.md")).unwrap();

        let (mut app, task) = app_with_root(&root);
        select(&mut app, task, &root, "report.md");

        let report = app.export_delivery(task, &out);
        assert!(
            matches!(
                outcome_of(&report, 0),
                ItemOutcome::Failed {
                    kind: FailureKind::TargetEscaped,
                    ..
                }
            ),
            "{:?}",
            outcome_of(&report, 0)
        );
        assert!(!elsewhere.join("report.md").exists());

        std::fs::remove_dir_all(&root).unwrap();
        std::fs::remove_dir_all(&out).unwrap();
        std::fs::remove_dir_all(&elsewhere).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn a_source_that_cannot_be_read_reports_a_permission_failure_per_item() {
        use std::os::unix::fs::PermissionsExt;
        let root = tempdir("perm");
        let out = tempdir("perm-out");
        std::fs::write(root.join("locked.md"), "secret\n").unwrap();
        std::fs::write(root.join("open.md"), "fine\n").unwrap();

        let (mut app, task) = app_with_root(&root);
        select(&mut app, task, &root, "locked.md");
        select(&mut app, task, &root, "open.md");
        std::fs::set_permissions(root.join("locked.md"), std::fs::Permissions::from_mode(0o000))
            .unwrap();

        let report = app.export_delivery(task, &out);
        assert_eq!(report.items.len(), 2);
        let locked = report
            .items
            .iter()
            .find(|item| item.source.ends_with("locked.md"))
            .unwrap();
        assert!(
            matches!(
                locked.outcome,
                ItemOutcome::Failed {
                    kind: FailureKind::PermissionDenied,
                    ..
                }
            ),
            "{:?}",
            locked.outcome
        );
        assert!(
            !out.join("locked.md").exists(),
            "an unreadable source produces no output"
        );
        assert_eq!(report.published(), 1, "the readable file still exports");
        assert!(!report.all_published(), "a partial failure is not a success");

        std::fs::set_permissions(root.join("locked.md"), std::fs::Permissions::from_mode(0o644))
            .unwrap();
        std::fs::remove_dir_all(&root).unwrap();
        std::fs::remove_dir_all(&out).unwrap();
    }

    #[test]
    fn a_source_that_disappears_after_the_selection_fails_without_output() {
        let root = tempdir("gone");
        let out = tempdir("gone-out");
        std::fs::write(root.join("report.md"), "content\n").unwrap();

        let (mut app, task) = app_with_root(&root);
        select(&mut app, task, &root, "report.md");
        std::fs::remove_file(root.join("report.md")).unwrap();

        let report = app.export_delivery(task, &out);
        assert!(matches!(
            outcome_of(&report, 0),
            ItemOutcome::Failed {
                kind: FailureKind::SourceMissing,
                ..
            }
        ));
        assert!(!out.join("report.md").exists());

        std::fs::remove_dir_all(&root).unwrap();
        std::fs::remove_dir_all(&out).unwrap();
    }

    #[test]
    fn an_unauthorized_outside_file_is_refused_before_anything_is_written() {
        let root = tempdir("unauth");
        let outside = tempdir("unauth-src");
        let out = tempdir("unauth-out");
        std::fs::write(outside.join("notes.txt"), "outside\n").unwrap();

        let (mut app, task) = app_with_root(&root);
        let source = outside.join("notes.txt");
        app.tasks[task].files.report(
            &root,
            &FileTouch {
                path: source.display().to_string(),
                action: FileAction::Write,
            },
        );
        app.mark_delivery_final(task, &source, true).unwrap();
        let refused = app.bind_delivery_version(task, &source);
        assert!(refused.is_err(), "an ungranted file must not bind a version");

        let report = app.export_delivery(task, &out);
        assert_eq!(report.items.len(), 1);
        assert!(matches!(
            outcome_of(&report, 0),
            ItemOutcome::Failed {
                kind: FailureKind::NotAuthorized,
                ..
            }
        ));
        assert!(!out.join("notes.txt").exists());

        std::fs::remove_dir_all(&root).unwrap();
        std::fs::remove_dir_all(&outside).unwrap();
        std::fs::remove_dir_all(&out).unwrap();
    }

    #[test]
    fn two_sources_landing_on_one_target_conflict_within_the_batch() {
        let root = tempdir("dupe");
        let outside = tempdir("dupe-src");
        let out = tempdir("dupe-out");
        std::fs::create_dir_all(root.join("a")).unwrap();
        std::fs::write(root.join("a/notes.txt"), "workspace\n").unwrap();
        std::fs::write(outside.join("notes.txt"), "outside\n").unwrap();

        let (mut app, task) = app_with_root(&root);
        // A workspace file whose relative shape collapses onto the same
        // target as an authorized outside file of the same name.
        std::fs::write(root.join("notes.txt"), "workspace root\n").unwrap();
        select(&mut app, task, &root, "notes.txt");
        let source = outside.join("notes.txt");
        app.tasks[task].files.report(
            &root,
            &FileTouch {
                path: source.display().to_string(),
                action: FileAction::Write,
            },
        );
        app.grant_artifact_file(task, &source);
        app.mark_delivery_final(task, &source, true).unwrap();
        app.bind_delivery_version(task, &source).unwrap();

        let report = app.export_delivery(task, &out);
        assert_eq!(report.items.len(), 2);
        assert_eq!(report.conflicts(), 1, "{}", report.summary());
        assert_eq!(report.published(), 1);
        assert!(!report.all_published());
        assert_eq!(
            std::fs::read_to_string(out.join("notes.txt")).unwrap(),
            "workspace root\n",
            "the first item keeps the target; the second one conflicts"
        );

        std::fs::remove_dir_all(&root).unwrap();
        std::fs::remove_dir_all(&outside).unwrap();
        std::fs::remove_dir_all(&out).unwrap();
    }

    #[test]
    fn marking_alone_never_exports_and_a_report_lists_every_item() {
        let root = tempdir("markonly");
        let out = tempdir("markonly-out");
        std::fs::write(root.join("a.md"), "a\n").unwrap();
        std::fs::write(root.join("b.md"), "b\n").unwrap();

        let (mut app, task) = app_with_root(&root);
        report(&mut app, task, &root, "a.md");
        report(&mut app, task, &root, "b.md");
        app.mark_delivery_final(task, &root.join("a.md"), true).unwrap();
        app.mark_delivery_final(task, &root.join("b.md"), true).unwrap();
        // Only one of the two has a bound version.
        app.bind_delivery_version(task, &root.join("a.md")).unwrap();

        let rows = app.delivery_rows(task);
        assert_eq!(rows.len(), 2);
        assert!(rows.iter().all(|row| row.final_artifact));
        assert!(rows[0].bound.is_some() && rows[0].blocked.is_none());
        assert!(rows[1].bound.is_none() && rows[1].blocked.is_some());

        let report = app.export_delivery(task, &out);
        assert_eq!(report.items.len(), 2, "every marked item is reported");
        assert_eq!(report.published(), 1);
        assert_eq!(report.failures(), 1);
        assert!(!report.all_published());

        std::fs::remove_dir_all(&root).unwrap();
        std::fs::remove_dir_all(&out).unwrap();
    }

    #[test]
    fn a_replaced_source_object_is_refused_instead_of_exporting_the_new_object() {
        let root = tempdir("replaced");
        let out = tempdir("replaced-out");
        std::fs::write(root.join("report.md"), "selected\n").unwrap();

        let (mut app, task) = app_with_root(&root);
        select(&mut app, task, &root, "report.md");

        // Delete and recreate: a different object at the same path.
        std::fs::remove_file(root.join("report.md")).unwrap();
        std::fs::write(root.join("report.md"), "recreated\n").unwrap();
        app.tasks[task].files.refresh();

        let report = app.export_delivery(task, &out);
        assert!(
            !outcome_of(&report, 0).is_published(),
            "a replaced object must not be exported as the selected version"
        );
        assert!(!out.join("report.md").exists());

        std::fs::remove_dir_all(&root).unwrap();
        std::fs::remove_dir_all(&out).unwrap();
    }

    #[test]
    fn binding_requires_a_reliably_reported_file() {
        let root = tempdir("unknown");
        let (mut app, task) = app_with_root(&root);
        std::fs::write(root.join("stray.md"), "stray\n").unwrap();
        let refused = app.bind_delivery_version(task, &root.join("stray.md"));
        assert!(refused.is_err());
        assert!(app.mark_delivery_final(task, &root.join("stray.md"), true).is_err());

        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn a_version_bound_from_a_complete_snapshot_exports_the_same_bytes() {
        let root = tempdir("snapshot");
        let out = tempdir("snapshot-out");
        std::fs::write(root.join("report.md"), "snapshot bytes\n").unwrap();

        let (mut app, task) = app_with_root(&root);
        report(&mut app, task, &root, "report.md");
        app.open_reading(
            task,
            &root.join("report.md"),
            crate::reading::ReadIntent::Explicit,
            &crate::reading::FsBackend,
        );
        app.mark_delivery_final(task, &root.join("report.md"), true)
            .unwrap();
        app.bind_delivery_version_from_snapshot(task, &root.join("report.md"))
            .unwrap();

        let report = app.export_delivery(task, &out);
        assert!(report.all_published(), "{}", report.summary());
        assert_eq!(
            std::fs::read_to_string(out.join("report.md")).unwrap(),
            "snapshot bytes\n"
        );

        std::fs::remove_dir_all(&root).unwrap();
        std::fs::remove_dir_all(&out).unwrap();
    }

    #[test]
    fn an_unusable_destination_fails_every_item_without_writing() {
        let root = tempdir("nodest");
        std::fs::write(root.join("report.md"), "content\n").unwrap();
        let (mut app, task) = app_with_root(&root);
        select(&mut app, task, &root, "report.md");

        let missing = root.join("does-not-exist");
        let report = app.export_delivery(task, &missing);
        assert_eq!(report.items.len(), 1);
        assert!(matches!(outcome_of(&report, 0), ItemOutcome::Failed { .. }));
        assert!(!missing.exists());

        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn a_full_destination_is_reported_as_out_of_space_not_as_success() {
        let no_space = std::io::Error::from_raw_os_error(28);
        let (kind, reason) = classify_io(&no_space);
        assert_eq!(kind, FailureKind::NoSpace);
        assert!(reason.contains("空间不足"), "{reason}");

        let denied = std::io::Error::from_raw_os_error(13);
        let (kind, _) = classify_io(&denied);
        assert_eq!(kind, FailureKind::PermissionDenied);

        let missing = std::io::Error::from_raw_os_error(2);
        let (kind, _) = classify_io(&missing);
        assert_eq!(kind, FailureKind::SourceMissing);
    }

    #[test]
    fn the_exclusive_publish_copies_the_verified_output_and_never_overwrites() {
        let dir = tempdir("exclusive");
        let temp = dir.join("temp.bin");
        std::fs::write(&temp, b"verified bytes").unwrap();
        let target = dir.join("out.bin");

        assert!(matches!(
            publish_exclusive_copy(&temp, &target),
            Ok(())
        ));
        assert_eq!(std::fs::read(&target).unwrap(), b"verified bytes");

        // A second publish onto the same target is a conflict, not an
        // overwrite.
        assert!(matches!(
            publish_exclusive_copy(&temp, &target),
            Err(PublishError::Exists)
        ));
        assert_eq!(std::fs::read(&target).unwrap(), b"verified bytes");

        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn a_destination_that_cannot_be_written_fails_the_item_without_output() {
        use std::os::unix::fs::PermissionsExt;
        let root = tempdir("ro-dest");
        let out = tempdir("ro-dest-out");
        std::fs::write(root.join("report.md"), "content\n").unwrap();
        let (mut app, task) = app_with_root(&root);
        select(&mut app, task, &root, "report.md");

        std::fs::set_permissions(&out, std::fs::Permissions::from_mode(0o555)).unwrap();
        let report = app.export_delivery(task, &out);
        assert_eq!(report.items.len(), 1);
        assert!(
            matches!(outcome_of(&report, 0), ItemOutcome::Failed { .. }),
            "{:?}",
            outcome_of(&report, 0)
        );
        assert!(!report.all_published());
        assert!(!out.join("report.md").exists());

        std::fs::set_permissions(&out, std::fs::Permissions::from_mode(0o755)).unwrap();
        std::fs::remove_dir_all(&root).unwrap();
        std::fs::remove_dir_all(&out).unwrap();
    }
}
