//! Artifact V1: the per-task file registry behind the right-hand panel.
//!
//! Discovery is deliberately narrow (issue #54, acceptance step 1): only
//! files an agent or tool *reliably* identifies are registered — the
//! `fs_read`/`fs_write`/`fs_edit` built-ins through
//! [`AgentEvent::FileReport`](crate::AgentEvent::FileReport), and transcript
//! blocks that carry an explicit path (`Diff`, `Tool` rows). Nothing scans
//! the workspace, and command output is never parsed for paths: when the
//! source cannot be confirmed the file is not guessed.
//!
//! Three identities stay distinct:
//!
//! - **reported path** — the spelling the tool or agent used; kept on the
//!   entry for display and debugging, never used for merging;
//! - **target path** — the canonical path after resolving `.`/`..` and
//!   symlinks in the existing prefix. Entries merge by this path, so two
//!   `report.md` files in different directories stay separate rows while a
//!   symlink and its target share one;
//! - **object identity** — the file-system object (`dev`+`ino`+`btime` on
//!   unix, volume+index+creation time on Windows), used only to detect
//!   replacement. It is not a content version: an in-place rewrite keeps
//!   the id, a delete + recreate changes it even when the inode is
//!   recycled. Where btime is unavailable the id is weak: the registry
//!   reports `Present`, and every read path (explicit open as well as
//!   reload) enforces granted files against the entry's `granted_baseline`
//!   — cap-independent evidence of the content the grant acknowledged, or
//!   an undisplayable tag when that content could not be shown at all.
//!   Recorded on the entry, so navigation, refreshes and snapshot eviction
//!   cannot drop it, and only a new grant resets it.
//!
//! Authorization is per object, not per report: inside the task workspace
//! the default allows preview; outside, only a user grant bound to the
//! current object id opens the file. An agent report never grants access,
//! and a replaced object does not inherit the old grant.

use std::path::{Component, Path, PathBuf};

/// What one reliable report did with the file.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum FileAction {
    /// The file was read (`read_file`, a `Read` tool row).
    Read,
    /// The file was created or modified (`write_file`, `replace_in_file`,
    /// a `Diff` block, write-ish tool rows).
    Write,
    /// The file was deleted (`delete_files`).
    Delete,
}

/// One file a tool call or agent report reliably identified. `path` is the
/// path as reported — relative paths resolve against the task workspace.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FileTouch {
    pub path: String,
    pub action: FileAction,
}

/// Source facts an entry accumulates. A path first `Read` then `Write` is
/// one entry carrying both facts.
#[derive(Clone, Copy, Default, PartialEq, Eq, Debug)]
pub struct FileSources(u8);

impl FileSources {
    pub const READ: FileSources = FileSources(1 << 0);
    pub const WRITTEN: FileSources = FileSources(1 << 1);

    pub fn contains(self, flag: FileSources) -> bool {
        self.0 & flag.0 == flag.0
    }

    fn insert(&mut self, flag: FileSources) {
        self.0 |= flag.0;
    }
}

/// Where the entry's current filesystem object stands.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum ObjectState {
    /// The last probe found the reported object in place.
    Present,
    /// The path does not resolve to a file right now. Kept on the list —
    /// V1 does not infer renames, so an old path simply reads as missing.
    Missing,
    /// The path exists again but is a different filesystem object than the
    /// one first observed: deleted and recreated, or a link retargeted onto
    /// a new file. The old object's state and grant do not carry over.
    Replaced,
}

/// Identity of the filesystem object behind a path. Detects replacement;
/// it says nothing about content.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct ObjectId {
    pub dev: u64,
    pub ino: u64,
    /// Creation time (btime) in nanoseconds since the epoch; 0 when the
    /// platform or filesystem cannot report one. A delete + recreate
    /// changes it even when the inode number is reused — the signal that
    /// keeps "rewritten in place" (a new content version) distinct from
    /// "replaced" (a different object) on inode-recycling filesystems.
    /// Caveat: on macOS `copyfile(3)` can rewrite it on copy-over-write.
    pub btime: u64,
}

/// Whether the entry may be previewed/opened.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Access {
    /// The canonical target is inside the task workspace: default preview.
    Workspace,
    /// Outside the workspace, and the user granted this exact object.
    Granted,
    /// Outside the workspace with no live grant. Agent reports never land
    /// here as authorized — listing the row is allowed, reading is not.
    External,
}

/// Bytes per [`ContentEvidence`] block. Both read caps
/// ([`AGENT_PREVIEW_CAP`](crate::reading::AGENT_PREVIEW_CAP) and
/// [`USER_READ_CAP`](crate::reading::USER_READ_CAP)) are whole multiples of
/// it, so a read at either cap covers whole blocks plus at most one short
/// tail.
const EVIDENCE_BLOCK: usize = 64 * 1024;

pub(crate) fn fnv1a(bytes: &[u8]) -> u64 {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for &byte in bytes {
        hash ^= u64::from(byte);
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    hash
}

/// Cap-independent evidence of the bytes a grant acknowledged.
///
/// A single content version cannot serve as the weak-identity baseline: it
/// depends on the cap the read happened at, so an unchanged file previewed
/// at 512 KiB would hash differently from its 5 MiB baseline and be
/// misread as a replacement. The evidence therefore records the raw bytes
/// in fixed blocks — a hash per whole [`EVIDENCE_BLOCK`], plus the trailing
/// partial block's bytes verbatim — so a later read can be checked against
/// every byte it actually took in, at any cap.
///
/// The trailing block is kept as bytes rather than a hash because a
/// truncated read can cut anywhere inside a block: a hash of the whole
/// block cannot vouch for a prefix of it, and comparing an empty slice
/// where no whole block fits would let a shorter replacement through
/// (review round 9). It is a hash list plus under one block of bytes, not
/// a snapshot: at most `USER_READ_CAP / EVIDENCE_BLOCK` words and
/// `EVIDENCE_BLOCK - 1` bytes per granted file.
#[derive(Clone, PartialEq, Eq, Debug)]
pub(crate) struct ContentEvidence {
    /// FNV-1a per whole [`EVIDENCE_BLOCK`] block.
    blocks: Vec<u64>,
    /// The trailing partial block's bytes, fewer than [`EVIDENCE_BLOCK`].
    tail: Vec<u8>,
}

impl ContentEvidence {
    pub(crate) fn of(bytes: &[u8]) -> Self {
        let mut builder = EvidenceBuilder::new();
        builder.update(bytes);
        builder.finish()
    }

    /// Bytes this evidence covers.
    pub(crate) fn len(&self) -> usize {
        self.blocks.len() * EVIDENCE_BLOCK + self.tail.len()
    }

    /// Whether a later read — `fresh`, truncated by its cap or not —
    /// shows what was acknowledged, over every byte it actually read.
    pub(crate) fn matches(&self, fresh: &ContentEvidence, fresh_truncated: bool) -> bool {
        let covered = self.len();
        let read = fresh.len();
        if !fresh_truncated {
            // The read saw the whole file, so the file must be exactly
            // what was acknowledged: shorter, longer or different bytes
            // are all a replacement.
            return read == covered && self.blocks == fresh.blocks && self.tail == fresh.tail;
        }
        // Truncated by the cap: the bytes read are a prefix of the file,
        // so they must be a prefix of what was acknowledged. A read that
        // reaches past the acknowledged bytes cannot be vouched for.
        if read > covered {
            return false;
        }
        if self.blocks[..fresh.blocks.len()] != fresh.blocks[..] {
            return false;
        }
        if fresh.tail.is_empty() {
            return true;
        }
        // The read ends inside a block. Its bytes can only be compared
        // against acknowledged bytes we hold: a whole block is known by
        // hash alone, which cannot vouch for a prefix of it.
        if fresh.blocks.len() < self.blocks.len() {
            return false;
        }
        self.tail.len() >= fresh.tail.len() && self.tail[..fresh.tail.len()] == fresh.tail[..]
    }

    /// A short, stable label for this evidence — the same bytes always
    /// produce the same value, so a bound version can be shown and compared
    /// without holding the bytes.
    pub(crate) fn digest(&self) -> u64 {
        let mut hash = fnv1a(&self.tail);
        for block in &self.blocks {
            hash ^= *block;
            hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
        }
        hash ^ (self.len() as u64)
    }
}

/// Streaming accumulator for [`ContentEvidence`]: a whole file can be
/// evidenced without ever holding its bytes, which is what makes binding a
/// delivery version cheap for a file of any size.
#[derive(Clone, Debug, Default)]
pub(crate) struct EvidenceBuilder {
    blocks: Vec<u64>,
    tail: Vec<u8>,
}

impl EvidenceBuilder {
    pub(crate) fn new() -> Self {
        Self::default()
    }

    pub(crate) fn update(&mut self, mut bytes: &[u8]) {
        while !bytes.is_empty() {
            let room = EVIDENCE_BLOCK - self.tail.len();
            let take = room.min(bytes.len());
            self.tail.extend_from_slice(&bytes[..take]);
            bytes = &bytes[take..];
            if self.tail.len() == EVIDENCE_BLOCK {
                self.blocks.push(fnv1a(&self.tail));
                self.tail.clear();
            }
        }
    }

    pub(crate) fn finish(self) -> ContentEvidence {
        ContentEvidence {
            blocks: self.blocks,
            tail: self.tail,
        }
    }
}

/// What a grant was acknowledged against — the weak-identity baseline.
/// The variants are a domain tag: acknowledged content can never be
/// confused with "content that could not be displayed", so no read can
/// re-anchor a baseline to bytes the user never acknowledged.
#[derive(Clone, PartialEq, Eq, Debug)]
pub(crate) enum GrantedBaseline {
    /// The grant has not bound a baseline yet — only the instant between
    /// `grant()` and its binding read.
    Unbound,
    /// Evidence of the content that was displayable when acknowledged; a
    /// later read must agree with it over the part it covers.
    Content(ContentEvidence),
    /// The acknowledged content cannot be read or displayed at all
    /// (non-UTF-8 bytes, a corrupt or oversized image, a failed read).
    /// Nothing displayable can be that content, so any later displayable
    /// read is a swap — it must be refused, never re-anchored.
    Undisplayable,
}

/// One logical file in a task's artifact list.
#[derive(Clone, Debug)]
pub struct FileEntry {
    /// Canonical target path — the logical identity entries merge by.
    pub path: PathBuf,
    /// Distinct reported spellings seen for this entry, oldest first.
    pub reported: Vec<String>,
    /// Which source facts were reliably reported (read / written).
    pub sources: FileSources,
    /// Object state from the last probe.
    pub state: ObjectState,
    /// The object first observed for this entry; `object` differing from it
    /// is what `Replaced` means.
    pub origin: Option<ObjectId>,
    /// The object observed most recently.
    pub object: Option<ObjectId>,
    /// The object the user explicitly authorized, when outside the
    /// workspace. Compared against `object` on every access check, so a
    /// replaced file silently loses the grant.
    grant: Option<ObjectId>,
    /// A missing state was reported or probed while `origin` was set — or
    /// the read path proved the object behind the path is no longer the
    /// one that was read. The next present object cannot prove it is the
    /// same file, even when the filesystem hands back the same inode.
    seen_missing: bool,
    /// (size, mtime secs+nsecs) last accepted for the live object — a
    /// content-version hint only. Forgeable (`touch -r` reproduces it),
    /// so it never decides identity; the read path byte-compares content
    /// for weak-identity granted files instead.
    stamp: Option<(u64, i64, i64)>,
    /// Content the grant was acknowledged against — the weak identity
    /// baseline, owned by the entry so it survives navigation, refreshes
    /// and snapshot eviction. Bound at grant time; only a new `grant()`
    /// resets it.
    granted_baseline: GrantedBaseline,
}

impl FileEntry {
    /// Whether this entry may be previewed or opened right now.
    pub fn access(&self, root: &Path) -> Access {
        if self.path.starts_with(root) {
            Access::Workspace
        } else if self.object.is_some() && self.grant == self.object {
            Access::Granted
        } else {
            Access::External
        }
    }

    /// Row label: workspace-relative when inside, full path when outside —
    /// two `report.md` files in different directories stay distinguishable.
    pub fn label(&self, root: &Path) -> String {
        match self.path.strip_prefix(root) {
            Ok(rest) if !rest.as_os_str().is_empty() => rest.display().to_string(),
            _ => self.path.display().to_string(),
        }
    }

    /// The object the user granted, for live re-checks on the read path.
    pub(crate) fn granted_object(&self) -> Option<ObjectId> {
        self.grant
    }

    /// Last accepted (size, mtime) fingerprint — a content-version hint,
    /// never an identity decision (forgeable via `touch -r`).
    pub(crate) fn stamp(&self) -> Option<(u64, i64, i64)> {
        self.stamp
    }
}

/// What one filesystem probe found.
pub(crate) enum Probe {
    Missing,
    Present {
        is_dir: bool,
        object: Option<ObjectId>,
        /// (size, mtime secs+nsecs) fingerprint — a content-version
        /// hint, never an identity decision.
        stamp: (u64, i64, i64),
    },
    /// Stat failed for a reason other than absence; the entry keeps its
    /// last known state rather than guessing.
    Unknown,
}

pub(crate) fn probe(path: &Path) -> Probe {
    match std::fs::metadata(path) {
        Ok(meta) => Probe::Present {
            is_dir: meta.is_dir(),
            object: object_id(path),
            stamp: stamp_of(&meta),
        },
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Probe::Missing,
        Err(_) => Probe::Unknown,
    }
}

/// (size, mtime) of a probed file — a content-version hint, never an
/// identity decision (forgeable via `touch -r`). Sub-second mtime
/// precision keeps a delete+recreate inside one second from reading as
/// the same content version in the best-effort external-open check.
pub(crate) fn stamp_of(meta: &std::fs::Metadata) -> (u64, i64, i64) {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        // Sub-second precision keeps a same-second recreate from reading
        // as the same content version.
        (meta.len(), meta.mtime(), meta.mtime_nsec())
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        (meta.len(), meta.last_write_time() as i64, 0)
    }
    #[cfg(not(any(unix, windows)))]
    {
        (meta.len(), 0)
    }
}

/// Filesystem object identity. Unix reads `dev`+`ino`+`btime` from
/// metadata/`statx`; Windows opens the file and asks
/// `GetFileInformationByHandle`, matching `preview_session::file_identity`
/// (the stable `MetadataExt` index APIs are not available there) and takes
/// the NTFS creation time as btime.
///
/// Weak identity: `btime == 0` means the platform/filesystem cannot prove
/// a recreate (no btime support). The registry then cannot distinguish an
/// unobserved swap from an in-place write — granted files are enforced on
/// the read path by byte-comparing content, see [`FileRegistry::apply_probe`].
pub(crate) fn object_id(path: &Path) -> Option<ObjectId> {
    #[cfg(unix)]
    {
        let meta = std::fs::metadata(path).ok()?;
        use std::os::unix::fs::MetadataExt;
        Some(ObjectId {
            dev: meta.dev(),
            ino: meta.ino(),
            btime: birthtime_ns(path, &meta),
        })
    }
    #[cfg(windows)]
    {
        use std::os::windows::io::AsRawHandle;
        use windows_sys::Win32::Storage::FileSystem::{
            GetFileInformationByHandle, BY_HANDLE_FILE_INFORMATION,
        };
        let file = std::fs::File::open(path).ok()?;
        let mut info = BY_HANDLE_FILE_INFORMATION::default();
        let ok = unsafe { GetFileInformationByHandle(file.as_raw_handle(), &mut info) };
        if ok == 0 {
            return None;
        }
        Some(ObjectId {
            dev: u64::from(info.dwVolumeSerialNumber),
            ino: (u64::from(info.nFileIndexHigh) << 32) | u64::from(info.nFileIndexLow),
            // NTFS keeps a real creation time; filesystems that do not
            // report one yield 0 — weak identity, handled conservatively.
            btime: filetime_to_ns(
                info.ftCreationTime.dwLowDateTime,
                info.ftCreationTime.dwHighDateTime,
            ),
        })
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = path;
        None
    }
}

/// Creation time in nanoseconds since the epoch, or 0 when the platform
/// cannot report one. Linux-gnu/musl needs `statx` — `MetadataExt`
/// exposes no btime there — while macOS has `st_birthtime` directly.
/// Other unixes degrade to 0 (weak identity).
#[cfg(unix)]
fn birthtime_ns(path: &Path, meta: &std::fs::Metadata) -> u64 {
    // `libc::statx` exists only for the gnu and musl environments.
    #[cfg(all(target_os = "linux", any(target_env = "gnu", target_env = "musl")))]
    {
        let _ = meta;
        statx_btime(path)
    }
    #[cfg(target_vendor = "apple")]
    {
        let _ = path;
        use std::os::macos::fs::MetadataExt;
        // Whole seconds + nanoseconds kept apart: the f64 seconds alone
        // cannot represent ~1.7e18 ns, and the nsec half is what
        // distinguishes recreates inside one second.
        //
        // Caveat: `copyfile(3)` (what `std::fs::copy` uses) rewrites the
        // destination's birthtime toward the SOURCE's, so a copy-over-
        // write on the same inode reports a different btime. That reads
        // as `Replaced` — conservative, since a copied-over file is new
        // content of external provenance anyway.
        (meta.st_birthtime() as u64) * 1_000_000_000 + meta.st_birthtime_nsec() as u64
    }
    #[cfg(all(
        unix,
        not(all(target_os = "linux", any(target_env = "gnu", target_env = "musl"))),
        not(target_vendor = "apple")
    ))]
    {
        let _ = (path, meta);
        0
    }
}

/// `statx` btime — the only creation-time source on Linux. Returns 0 when
/// the kernel or filesystem does not provide it (`STATX_BTIME` absent
/// from the returned mask), which degrades to weak identity.
#[cfg(all(target_os = "linux", any(target_env = "gnu", target_env = "musl")))]
fn statx_btime(path: &Path) -> u64 {
    use std::os::unix::ffi::OsStrExt;
    let Ok(c_path) = std::ffi::CString::new(path.as_os_str().as_bytes()) else {
        return 0;
    };
    unsafe {
        let mut stx: libc::statx = std::mem::zeroed();
        let rc = libc::statx(
            libc::AT_FDCWD,
            c_path.as_ptr(),
            0,
            libc::STATX_BASIC_STATS | libc::STATX_BTIME,
            &mut stx,
        );
        if rc != 0 || stx.stx_mask & libc::STATX_BTIME == 0 {
            return 0;
        }
        stx.stx_btime.tv_sec as u64 * 1_000_000_000 + stx.stx_btime.tv_nsec as u64
    }
}

/// FILETIME (100 ns ticks since 1601-01-01) → ns since the Unix epoch.
#[cfg(windows)]
fn filetime_to_ns(low: u32, high: u32) -> u64 {
    let ticks = (u64::from(high) << 32) | u64::from(low);
    ticks
        .saturating_sub(116_444_736_000_000_000)
        .saturating_mul(100)
}

/// Lexically normalize an absolute path: drop `.` and resolve `..` against
/// preceding components without touching the filesystem, so a path that
/// does not exist yet still lands on a stable spelling.
pub(crate) fn normalize(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for component in path.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            other => out.push(other.as_os_str()),
        }
    }
    out
}

/// Canonicalize `path`; when it (or its tail) does not exist yet,
/// canonicalize the longest existing ancestor and re-append the missing
/// tail — the same trick `tools::resolve_in` uses for not-yet-written
/// files. Symlinks in the existing prefix resolve here, which is what
/// makes a reported link merge into its target's entry.
pub(crate) fn canonicalize_lenient(path: &Path) -> PathBuf {
    if let Ok(canonical) = path.canonicalize() {
        return canonical;
    }
    let mut existing = path.to_path_buf();
    let mut missing: Vec<std::ffi::OsString> = Vec::new();
    while !existing.exists() {
        match (existing.parent(), existing.file_name()) {
            (Some(parent), Some(name)) => {
                missing.push(name.to_os_string());
                existing = parent.to_path_buf();
            }
            _ => break,
        }
    }
    let base = existing.canonicalize().unwrap_or(existing);
    missing
        .into_iter()
        .rev()
        .fold(base, |acc, part| acc.join(part))
}

/// Resolve a reported path against the workspace root to its canonical
/// target path. Returns `None` for an empty report.
pub(crate) fn resolve_reported(root: &Path, reported: &str) -> Option<PathBuf> {
    let raw = reported.trim();
    if raw.is_empty() {
        return None;
    }
    let path = Path::new(raw);
    let joined = if path.is_absolute() {
        path.to_path_buf()
    } else {
        root.join(path)
    };
    Some(canonicalize_lenient(&normalize(&joined)))
}

/// The canonical workspace root entries are judged against. Falls back to
/// the lexical path when the root itself cannot be canonicalized.
pub(crate) fn canonical_root(root: &Path) -> PathBuf {
    root.canonicalize().unwrap_or_else(|_| root.to_path_buf())
}

/// A task's artifact file list. Runtime-only: never persisted, matching
/// `Task::artifacts` (a restart starts empty).
#[derive(Clone, Debug, Default)]
pub struct FileRegistry {
    /// Canonical workspace root, fixed by the first report. `None` until a
    /// file is reported; authorization then treats everything as external.
    root: Option<PathBuf>,
    entries: Vec<FileEntry>,
    /// V2 change review: the reported change events and the reviewed marks,
    /// keyed by the same canonical identity the entries merge by.
    review: crate::review::ReviewLog,
    /// V3 delivery: the final-artifact marks and the verifiable complete
    /// versions bound to them, keyed by the same canonical identity.
    delivery: crate::delivery::DeliveryPlan,
}

impl FileRegistry {
    /// The task's change-review log (read-only).
    pub fn review(&self) -> &crate::review::ReviewLog {
        &self.review
    }

    pub(crate) fn review_mut(&mut self) -> &mut crate::review::ReviewLog {
        &mut self.review
    }

    /// The task's delivery plan (read-only).
    pub fn delivery(&self) -> &crate::delivery::DeliveryPlan {
        &self.delivery
    }

    pub(crate) fn delivery_mut(&mut self) -> &mut crate::delivery::DeliveryPlan {
        &mut self.delivery
    }

    /// Register one reliable report. `root` is the task workspace root the
    /// reported relative paths resolve against.
    pub fn report(&mut self, root: &Path, touch: &FileTouch) {
        self.root = Some(canonical_root(root));
        let Some(path) = resolve_reported(root, &touch.path) else {
            return;
        };
        // A directory is not a file; a report that lands on one does not
        // become an artifact row.
        if matches!(probe(&path), Probe::Present { is_dir: true, .. }) {
            return;
        }
        let index = match self.entries.iter().position(|e| e.path == path) {
            Some(index) => index,
            None => {
                self.entries.push(FileEntry {
                    path: path.clone(),
                    reported: Vec::new(),
                    sources: FileSources::default(),
                    state: ObjectState::Missing,
                    origin: None,
                    object: None,
                    grant: None,
                    seen_missing: false,
                    stamp: None,
                    granted_baseline: GrantedBaseline::Unbound,
                });
                self.entries.len() - 1
            }
        };
        {
            let entry = &mut self.entries[index];
            if !entry.reported.iter().any(|seen| seen == &touch.path) && entry.reported.len() < 8 {
                entry.reported.push(touch.path.clone());
            }
            if touch.action == FileAction::Delete {
                // A reported delete revokes the grant immediately and marks
                // the missing period: `origin`/`object` stay so a later
                // recreation reads as `Replaced` — even when the filesystem
                // reuses the same inode, which cannot prove it is the same
                // file (issue #54).
                entry.state = ObjectState::Missing;
                entry.seen_missing = true;
                entry.grant = None;
                return;
            }
            entry.sources.insert(match touch.action {
                FileAction::Read => FileSources::READ,
                FileAction::Write => FileSources::WRITTEN,
                FileAction::Delete => unreachable!("handled above"),
            });
        }
        self.observe(index);
    }

    /// Register a batch of reports from one event; each path is its own
    /// entry, in report order.
    pub fn report_all(&mut self, root: &Path, touches: &[FileTouch]) {
        for touch in touches {
            self.report(root, touch);
        }
    }

    /// Re-probe every entry against the filesystem: picks up deletes,
    /// recreations and link retargets that happened since the last report.
    pub fn refresh(&mut self) {
        for index in 0..self.entries.len() {
            self.observe(index);
        }
    }

    /// The user explicitly authorized the file at `reported` — a single
    /// object grant, bound to the object observed now. Returns false when
    /// no such entry exists or the file is not currently on disk.
    pub fn grant(&mut self, reported: &Path) -> bool {
        let Some(root) = self.root.clone() else {
            return false;
        };
        let Some(path) = resolve_reported(&root, &reported.to_string_lossy()) else {
            return false;
        };
        let Some(index) = self.entries.iter().position(|e| e.path == path) else {
            return false;
        };
        match probe(&self.entries[index].path) {
            Probe::Present {
                object: Some(object),
                stamp,
                ..
            } => {
                // Re-authorizing IS re-acknowledging the object now on
                // disk: anchor origin AND object to it — otherwise the
                // next probe would see `origin != object` and flip the
                // entry straight back to Replaced, revoking the fresh
                // grant (the re-grant dead loop).
                let entry = &mut self.entries[index];
                entry.grant = Some(object);
                entry.origin = Some(object);
                entry.object = Some(object);
                entry.stamp = Some(stamp);
                entry.state = ObjectState::Present;
                entry.seen_missing = false;
                // Any baseline recorded before this grant described bytes
                // the user has not acknowledged; the caller binds the new
                // one to what is on disk now.
                entry.granted_baseline = GrantedBaseline::Unbound;
                true
            }
            _ => false,
        }
    }

    /// Re-anchor a workspace entry to the object now on disk.
    ///
    /// The workspace default authorization covers whatever object lives at an
    /// in-workspace path, so a user who opens the file again acknowledges the
    /// replacement and the entry points at the new object from now on. Never
    /// done for an outside-workspace file: its grant is bound to one object
    /// and only [`Self::grant`] re-authorizes it.
    pub fn reanchor_workspace_for(&mut self, path: &Path) -> bool {
        let Some(root) = self.root.clone() else {
            return false;
        };
        let canon_root = canonical_root(&root);
        let Some(index) = self.entries.iter().position(|e| e.path == *path) else {
            return false;
        };
        let entry = &self.entries[index];
        if entry.state != ObjectState::Replaced || entry.access(&canon_root) != Access::Workspace {
            return false;
        }
        match probe(&self.entries[index].path) {
            Probe::Present {
                object: Some(object),
                stamp,
                ..
            } => {
                // Anchor origin AND object to what is on disk now, exactly
                // like a re-grant: otherwise the next probe would see
                // `origin != object` and flip the entry straight back to
                // Replaced.
                let entry = &mut self.entries[index];
                entry.origin = Some(object);
                entry.object = Some(object);
                entry.stamp = Some(stamp);
                entry.state = ObjectState::Present;
                entry.seen_missing = false;
                true
            }
            _ => false,
        }
    }

    pub fn entries(&self) -> &[FileEntry] {
        &self.entries
    }

    /// The canonical root entries are judged against, once reports have
    /// fixed it.
    pub fn root(&self) -> Option<&Path> {
        self.root.as_deref()
    }

    /// Drop the grant on the entry at canonical `path` — a live probe
    /// showed the granted object is no longer the one on disk.
    pub(crate) fn clear_grant_for(&mut self, path: &Path) {
        if let Some(entry) = self.entries.iter_mut().find(|e| e.path == *path) {
            entry.grant = None;
        }
    }

    /// Flag the entry at canonical `path` as `Replaced` without touching
    /// `origin`/`object` — used when the read path proves the object
    /// behind the path is no longer the one that was read, but the
    /// registry has not re-observed the path yet, so the row and later
    /// reloads report the replacement instead of degrading to "never
    /// authorized".
    ///
    /// `seen_missing` is set too: a later probe must not quietly revert
    /// the row to `Present` on a weak-identity filesystem, where the
    /// object id of the replacement is indistinguishable from the
    /// original. Only a re-grant re-anchors the entry.
    pub(crate) fn mark_replaced_for(&mut self, path: &Path) {
        if let Some(entry) = self.entries.iter_mut().find(|e| e.path == *path) {
            entry.state = ObjectState::Replaced;
            entry.seen_missing = true;
        }
    }

    /// The weak-identity baseline recorded for canonical `path`.
    pub(crate) fn granted_baseline_for(&self, path: &Path) -> GrantedBaseline {
        self.entries
            .iter()
            .find(|entry| entry.path == *path)
            .map(|entry| entry.granted_baseline.clone())
            .unwrap_or(GrantedBaseline::Unbound)
    }

    /// Bind the baseline for canonical `path` — only while none is
    /// recorded, so a later read can never silently re-anchor it to
    /// whatever it happened to read.
    pub(crate) fn record_granted_baseline_for(&mut self, path: &Path, baseline: GrantedBaseline) {
        if let Some(entry) = self.entries.iter_mut().find(|e| e.path == *path) {
            if entry.granted_baseline == GrantedBaseline::Unbound {
                entry.granted_baseline = baseline;
            }
        }
    }

    /// Probe the entry's path and fold the result into its object state.
    fn observe(&mut self, index: usize) {
        let path = self.entries[index].path.clone();
        let found = probe(&path);
        self.apply_probe(index, found);
    }

    /// Fold one probe result into the entry's object state. Kept separate
    /// from [`Self::observe`] so tests can inject object ids instead of
    /// relying on the filesystem to hand out fresh inodes.
    ///
    /// Identity is (object id incl. btime, observation history) — issue
    /// #54: object identity is not a content version. The stamp is a
    /// content-version hint that never decides identity: the same object
    /// id with no observed missing period IS the same object, however its
    /// bytes changed. On weak identity (`btime == 0`) an unobserved
    /// delete+recreate that reproduces the whole object id is
    /// indistinguishable from an in-place write — the registry cannot
    /// see content, so it reports `Present` and keeps the grant; the
    /// read path enforces weak-identity granted files on EVERY read
    /// (explicit open and reload) against the entry's `granted_baseline`,
    /// and revokes the grant when the fresh read disagrees with the
    /// acknowledged bytes or when they cannot be read at all (issue #54,
    /// fix rounds 4-8). The baseline lives on the entry, not on the
    /// task's single reading slot, so ordinary navigation, refreshes and
    /// snapshot eviction cannot drop it; only a new `grant()` resets it.
    ///
    /// A grant whose acknowledged content was not displayable binds
    /// [`GrantedBaseline::Undisplayable`] rather than nothing: the
    /// baseline is a domain tag, so no later displayable snapshot can
    /// equal it and the first such read is refused as a swap instead of
    /// whitewashing itself into the baseline (fix round 7).
    ///
    /// The evidence is cap-independent (fix round 8): an unchanged file
    /// previewed at 512 KiB must not look replaced against a 5 MiB
    /// baseline, so a read is compared against the acknowledged bytes it
    /// actually covers — while any change inside that covered part is
    /// still detected. The read's own truncation flag is what separates
    /// the two cases (fix round 9): an untruncated read covers the whole
    /// file and must match the acknowledged content exactly — a
    /// replacement that is merely shorter or longer is a replacement —
    /// and only a cap-truncated read may stop short of it, byte-compared
    /// over everything it read.
    ///
    /// Residual limits: a same-tick recreate can still collide on
    /// coarse-clock btime (Linux reports ~1–10 ms ticks); a swap to
    /// byte-identical content is undetectable — harmless, since identical
    /// bytes carry no new information; a cap-truncated read that stops
    /// inside a whole block cannot be vouched for, since that block is
    /// known by hash alone, and is refused rather than trusted; and the
    /// grant's probe and its binding read are two syscalls, so a swap
    /// landing between them binds the replacement — a window far narrower
    /// than the old grant-to-first-read one, closed for good only by
    /// reading content through the probe's own handle. The stronger
    /// fd+nlink check is future work.
    fn apply_probe(&mut self, index: usize, found: Probe) {
        match found {
            Probe::Missing => {
                let entry = &mut self.entries[index];
                entry.state = ObjectState::Missing;
                entry.seen_missing = true;
                entry.grant = None;
            }
            Probe::Unknown => {}
            Probe::Present {
                is_dir,
                object,
                stamp,
            } => {
                if is_dir {
                    // A file replaced by a directory at the same path is
                    // not the reported object anymore.
                    let entry = &mut self.entries[index];
                    entry.state = ObjectState::Missing;
                    entry.seen_missing = true;
                    entry.grant = None;
                    return;
                }
                let entry = &mut self.entries[index];
                let Some(object) = object else {
                    // No stable object id on this platform: presence is
                    // all we can say.
                    entry.state = ObjectState::Present;
                    entry.seen_missing = false;
                    return;
                };
                let had_origin = entry.origin.is_some();
                if entry.origin.is_none() {
                    entry.origin = Some(object);
                }
                entry.object = Some(object);
                // The stamp tracks the latest observed content version
                // in BOTH branches — a stale pre-replacement stamp must
                // not linger and veto a later re-grant. It is a hint
                // only; identity is the object id plus observation
                // history (a forgeable stamp — `touch -r` reproduces
                // size+mtime — never decides anything here).
                entry.stamp = Some(stamp);
                let same_object = entry.origin == Some(object);
                // A missing period between the origin object and this one
                // breaks continuity: even a reused inode cannot prove this
                // is the same file, so it reads as `Replaced` (issue #54).
                let continuous = !entry.seen_missing || !had_origin;
                if same_object && continuous {
                    entry.state = ObjectState::Present;
                    entry.seen_missing = false;
                } else {
                    // Not provably the same object: no grant carries over.
                    entry.state = ObjectState::Replaced;
                    entry.grant = None;
                }
            }
        }
    }
}

/// Source facts a transcript block reliably carries, for agents whose
/// events arrive as `Block`s rather than `FileReport`s.
///
/// `Diff` blocks always mean a write. `Tool` rows only count when they
/// succeeded (`status == "Ran"`) and the title's verb is a known
/// read/write/delete word — anything else is not guessed. `Exec` output
/// is never scanned for paths.
pub fn touches_in_block(block: &crate::model::Block) -> Vec<FileTouch> {
    use crate::model::Block;
    let mut touches = Vec::new();
    match block {
        Block::Diff { path, .. } => touches.push(FileTouch {
            path: path.clone(),
            action: FileAction::Write,
        }),
        Block::Tool {
            status,
            primary,
            path: Some(path),
            ..
        } if status == "Ran" => {
            if let Some(action) = tool_row_action(primary) {
                touches.push(FileTouch {
                    path: path.clone(),
                    action,
                });
            }
        }
        Block::Group { blocks, .. } => {
            for nested in blocks {
                touches.extend(touches_in_block(nested));
            }
        }
        _ => {}
    }
    touches
}

/// The file action a successful tool row's title verb implies, or `None`
/// when the verb does not identify one.
fn tool_row_action(primary: &str) -> Option<FileAction> {
    let verb = primary.split_whitespace().next()?;
    match verb {
        "Read" | "Viewed" | "Opened" => Some(FileAction::Read),
        "Write" | "Wrote" | "Edit" | "Edited" | "Create" | "Created" | "Replace" | "Replaced" => {
            Some(FileAction::Write)
        }
        "Delete" | "Deleted" | "Remove" | "Removed" => Some(FileAction::Delete),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tempdir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("eb-files-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn touch(path: &str, action: FileAction) -> FileTouch {
        FileTouch {
            path: path.to_string(),
            action,
        }
    }

    #[test]
    fn same_name_in_different_directories_stays_separate() {
        let root = tempdir("same-name");
        std::fs::create_dir_all(root.join("a")).unwrap();
        std::fs::create_dir_all(root.join("b")).unwrap();
        std::fs::write(root.join("a/report.md"), "one").unwrap();
        std::fs::write(root.join("b/report.md"), "two").unwrap();

        let mut registry = FileRegistry::default();
        registry.report(&root, &touch("a/report.md", FileAction::Write));
        registry.report(&root, &touch("b/report.md", FileAction::Write));

        assert_eq!(registry.entries().len(), 2);
        let labels: Vec<String> = registry
            .entries()
            .iter()
            .map(|entry| entry.label(registry.root().unwrap()))
            .collect();
        assert_eq!(labels, ["a/report.md", "b/report.md"]);
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn read_then_write_merges_into_one_entry_with_both_facts() {
        let root = tempdir("read-write");
        std::fs::write(root.join("notes.md"), "v1").unwrap();

        let mut registry = FileRegistry::default();
        registry.report(&root, &touch("notes.md", FileAction::Read));
        std::fs::write(root.join("notes.md"), "v2").unwrap();
        registry.report(&root, &touch("notes.md", FileAction::Write));

        assert_eq!(registry.entries().len(), 1);
        let entry = &registry.entries()[0];
        assert!(entry.sources.contains(FileSources::READ));
        assert!(entry.sources.contains(FileSources::WRITTEN));
        assert_eq!(entry.state, ObjectState::Present);
        assert_eq!(entry.access(registry.root().unwrap()), Access::Workspace);
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn a_batch_report_registers_every_path() {
        let root = tempdir("batch");
        for name in ["one.txt", "two.txt", "three.txt"] {
            std::fs::write(root.join(name), name).unwrap();
        }
        let mut registry = FileRegistry::default();
        registry.report_all(
            &root,
            &[
                touch("one.txt", FileAction::Delete),
                touch("two.txt", FileAction::Write),
                touch("three.txt", FileAction::Read),
            ],
        );
        assert_eq!(registry.entries().len(), 3);
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn a_binary_product_is_registered_without_being_decoded() {
        let root = tempdir("binary");
        let bytes: Vec<u8> = (0u8..=255).cycle().take(4096).collect();
        std::fs::write(root.join("logo.png"), &bytes).unwrap();

        let mut registry = FileRegistry::default();
        registry.report(&root, &touch("logo.png", FileAction::Write));

        assert_eq!(registry.entries().len(), 1);
        let entry = &registry.entries()[0];
        assert_eq!(entry.path, root.join("logo.png").canonicalize().unwrap());
        assert_eq!(entry.state, ObjectState::Present);
        std::fs::remove_dir_all(&root).unwrap();
    }

    /// Inject a probe result for entry `index` — object ids and stamps are
    /// chosen by the test, so nothing depends on the filesystem reusing or
    /// changing inodes.
    fn inject(registry: &mut FileRegistry, index: usize, object: ObjectId, stamp: (u64, i64, i64)) {
        registry.apply_probe(
            index,
            Probe::Present {
                is_dir: false,
                object: Some(object),
                stamp,
            },
        );
    }

    #[test]
    fn delete_report_revokes_the_grant_and_same_object_recreate_is_replaced() {
        let root = tempdir("replaced-inject");
        let outside = tempdir("replaced-inject-outside");
        let target = outside.join("data.bin");
        std::fs::write(&target, b"first").unwrap();

        let mut registry = FileRegistry::default();
        registry.report(
            &root,
            &touch(&target.display().to_string(), FileAction::Write),
        );
        let object = registry.entries()[0].object.expect("probe saw an object");
        assert!(registry.grant(&target));
        assert_eq!(
            registry.entries()[0].access(registry.root().unwrap()),
            Access::Granted
        );

        // The Delete report alone must revoke the grant and mark the gap.
        registry.report(
            &root,
            &touch(&target.display().to_string(), FileAction::Delete),
        );
        let entry = &registry.entries()[0];
        assert_eq!(entry.state, ObjectState::Missing);
        assert_eq!(
            entry.access(registry.root().unwrap()),
            Access::External,
            "a delete report revokes the grant immediately"
        );

        // The path comes back reporting the SAME object id — inode reuse
        // cannot prove it is the same file, so it is still Replaced and
        // the grant stays revoked.
        inject(&mut registry, 0, object, (2, 2, 2));
        let entry = &registry.entries()[0];
        assert_eq!(entry.state, ObjectState::Replaced);
        assert_eq!(entry.access(registry.root().unwrap()), Access::External);
        std::fs::remove_dir_all(&root).unwrap();
        std::fs::remove_dir_all(&outside).unwrap();
    }

    #[test]
    fn same_object_new_stamp_is_a_content_version_not_a_replacement() {
        let root = tempdir("stamp");
        let outside = tempdir("stamp-out");
        let file = outside.join("f.txt");
        std::fs::write(&file, "aaaa").unwrap();

        let mut registry = FileRegistry::default();
        registry.report(
            &root,
            &touch(&file.display().to_string(), FileAction::Write),
        );
        let object = registry.entries()[0].object.unwrap();
        assert!(registry.grant(&file));
        assert_eq!(
            registry.entries()[0].access(registry.root().unwrap()),
            Access::Granted
        );

        // Same object id, different (size, mtime): the file was modified
        // in place. Object identity ≠ content version — this is the SAME
        // object with new content: Present, grant kept, stamp re-based.
        inject(&mut registry, 0, object, (999, 999, 999));
        let entry = &registry.entries()[0];
        assert_eq!(entry.state, ObjectState::Present);
        assert_eq!(entry.stamp, Some((999, 999, 999)));
        assert_eq!(entry.access(registry.root().unwrap()), Access::Granted);
        std::fs::remove_dir_all(&root).unwrap();
        std::fs::remove_dir_all(&outside).unwrap();
    }

    #[test]
    fn regrant_after_replacement_anchors_the_new_object() {
        let root = tempdir("regrant");
        let outside = tempdir("regrant-out");
        let file = outside.join("f.txt");
        std::fs::write(&file, "v1").unwrap();

        let mut registry = FileRegistry::default();
        registry.report(
            &root,
            &touch(&file.display().to_string(), FileAction::Write),
        );
        let old_object = registry.entries()[0].object.unwrap();
        assert!(registry.grant(&file));

        // Delete observed, then a NEW object appears: Replaced, grant gone.
        registry.report(
            &root,
            &touch(&file.display().to_string(), FileAction::Delete),
        );
        let new_object = ObjectId {
            dev: old_object.dev,
            ino: old_object.ino + 1,
            btime: old_object.btime + 1,
        };
        inject(&mut registry, 0, new_object, (5, 5, 5));
        assert_eq!(registry.entries()[0].state, ObjectState::Replaced);
        assert_eq!(
            registry.entries()[0].access(registry.root().unwrap()),
            Access::External
        );

        // Re-granting must anchor the entry to the object now on disk —
        // a stale pre-replacement stamp cannot veto it (review fix 1).
        std::fs::remove_file(&file).unwrap();
        std::fs::write(&file, "v2").unwrap();
        assert!(registry.grant(&file));
        let entry = &registry.entries()[0];
        assert_eq!(entry.state, ObjectState::Present);
        assert_eq!(entry.access(registry.root().unwrap()), Access::Granted);

        // The re-anchored grant survives further probes: origin was
        // re-baselined, so the next observation is the same object —
        // no dead loop back to Replaced.
        registry.refresh();
        let entry = &registry.entries()[0];
        assert_eq!(entry.state, ObjectState::Present);
        assert_eq!(entry.access(registry.root().unwrap()), Access::Granted);
        std::fs::remove_dir_all(&root).unwrap();
        std::fs::remove_dir_all(&outside).unwrap();
    }

    #[test]
    fn first_object_after_a_missing_report_is_present_not_replaced() {
        let root = tempdir("first-object");
        let file = root.join("later.txt");
        // Report a Write for a file that does not exist yet: entry is
        // created Missing with `seen_missing`, but no origin was ever set.
        let mut registry = FileRegistry::default();
        registry.report(&root, &touch("later.txt", FileAction::Write));
        assert_eq!(registry.entries()[0].state, ObjectState::Missing);

        // The file appears: this is its FIRST observed object, not a
        // recreation of a lost one.
        std::fs::write(&file, "new").unwrap();
        registry.refresh();
        assert_eq!(registry.entries()[0].state, ObjectState::Present);
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn delete_then_recreate_marks_replaced_and_drops_the_grant() {
        let root = tempdir("replaced");
        let outside = tempdir("replaced-outside");
        let target = outside.join("data.bin");
        std::fs::write(&target, b"first").unwrap();

        let mut registry = FileRegistry::default();
        // Report through a path outside the workspace: needs a grant.
        registry.report(
            &root,
            &touch(&target.display().to_string(), FileAction::Write),
        );
        assert_eq!(
            registry.entries()[0].access(registry.root().unwrap()),
            Access::External
        );
        assert!(registry.grant(&target));
        assert_eq!(
            registry.entries()[0].access(registry.root().unwrap()),
            Access::Granted
        );

        // Delete and recreate: a different filesystem object.
        std::fs::remove_file(&target).unwrap();
        registry.report(
            &root,
            &touch(&target.display().to_string(), FileAction::Delete),
        );
        assert_eq!(registry.entries()[0].state, ObjectState::Missing);
        std::fs::write(&target, b"second").unwrap();
        registry.refresh();

        let entry = &registry.entries()[0];
        assert_eq!(entry.state, ObjectState::Replaced);
        assert_eq!(
            entry.access(registry.root().unwrap()),
            Access::External,
            "the old object's grant must not transfer"
        );
        std::fs::remove_dir_all(&root).unwrap();
        std::fs::remove_dir_all(&outside).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn a_retargeted_link_is_judged_against_the_new_target() {
        let root = tempdir("link");
        let outside = tempdir("link-outside");
        std::fs::write(root.join("inside.txt"), "in").unwrap();
        std::fs::write(outside.join("away.txt"), "out").unwrap();
        let link = root.join("current.txt");
        std::os::unix::fs::symlink(root.join("inside.txt"), &link).unwrap();

        let mut registry = FileRegistry::default();
        registry.report(&root, &touch("current.txt", FileAction::Read));
        // The link resolves to the in-workspace target: one merged entry,
        // workspace-authorized.
        assert_eq!(registry.entries().len(), 1);
        assert_eq!(
            registry.entries()[0].path,
            root.join("inside.txt").canonicalize().unwrap()
        );
        assert_eq!(
            registry.entries()[0].access(registry.root().unwrap()),
            Access::Workspace
        );

        // Retarget outside the workspace: the next report resolves to the
        // outside target, which is unauthorized until the user grants it.
        std::fs::remove_file(&link).unwrap();
        std::os::unix::fs::symlink(outside.join("away.txt"), &link).unwrap();
        registry.report(&root, &touch("current.txt", FileAction::Read));

        assert_eq!(registry.entries().len(), 2);
        let outside_canonical = outside.canonicalize().unwrap();
        let outside_entry = registry
            .entries()
            .iter()
            .find(|entry| entry.path.starts_with(&outside_canonical))
            .expect("the retargeted link reports its real target");
        assert_eq!(
            outside_entry.access(registry.root().unwrap()),
            Access::External
        );
        std::fs::remove_dir_all(&root).unwrap();
        std::fs::remove_dir_all(&outside).unwrap();
    }

    #[test]
    fn workspace_files_default_to_preview_and_outside_files_need_a_grant() {
        let root = tempdir("access");
        let outside = tempdir("access-outside");
        std::fs::write(root.join("inner.txt"), "in").unwrap();
        std::fs::write(outside.join("outer.txt"), "out").unwrap();

        let mut registry = FileRegistry::default();
        registry.report(&root, &touch("inner.txt", FileAction::Write));
        registry.report(
            &root,
            &touch(
                &outside.join("outer.txt").display().to_string(),
                FileAction::Write,
            ),
        );

        let granted = registry.grant(&outside.join("outer.txt"));
        assert!(granted);
        let root_canon = registry.root().unwrap();
        for entry in registry.entries() {
            let want = if entry.path.starts_with(root_canon) {
                Access::Workspace
            } else {
                Access::Granted
            };
            assert_eq!(entry.access(root_canon), want, "{}", entry.path.display());
        }
        std::fs::remove_dir_all(&root).unwrap();
        std::fs::remove_dir_all(&outside).unwrap();
    }

    #[test]
    fn an_agent_report_is_not_an_authorization() {
        let root = tempdir("no-grant");
        let outside = tempdir("no-grant-outside");
        std::fs::write(outside.join("secret.txt"), "shh").unwrap();

        let mut registry = FileRegistry::default();
        // Even a Write report for an outside path stays unauthorized.
        registry.report(
            &root,
            &touch(
                &outside.join("secret.txt").display().to_string(),
                FileAction::Write,
            ),
        );
        registry.refresh();
        let entry = &registry.entries()[0];
        assert_eq!(entry.state, ObjectState::Present);
        assert_eq!(entry.access(registry.root().unwrap()), Access::External);
        std::fs::remove_dir_all(&root).unwrap();
        std::fs::remove_dir_all(&outside).unwrap();
    }

    #[test]
    fn touches_from_blocks_cover_diff_and_known_tool_verbs() {
        use crate::model::{Block, DiffLine};
        let diff = Block::Diff {
            path: "out.rs".into(),
            added: 1,
            removed: 0,
            lines: vec![DiffLine::Add("x".into())],
        };
        assert_eq!(
            touches_in_block(&diff),
            vec![FileTouch {
                path: "out.rs".into(),
                action: FileAction::Write
            }]
        );

        let read = Block::Tool {
            status: "Ran".into(),
            primary: "Read src/main.rs".into(),
            detail: None,
            path: Some("src/main.rs".into()),
        };
        assert_eq!(
            touches_in_block(&read),
            vec![FileTouch {
                path: "src/main.rs".into(),
                action: FileAction::Read
            }]
        );

        // A failed call and an unknown verb register nothing.
        let failed = Block::Tool {
            status: "Failed".into(),
            primary: "Write x".into(),
            detail: None,
            path: Some("x".into()),
        };
        let searched = Block::Tool {
            status: "Ran".into(),
            primary: "Search \"foo\" in .".into(),
            detail: None,
            path: Some(".".into()),
        };
        assert!(touches_in_block(&failed).is_empty());
        assert!(touches_in_block(&searched).is_empty());
    }

    #[test]
    fn reported_paths_from_other_tasks_stay_out() {
        // The registry is per task; nothing here merges across instances.
        let root = tempdir("isolation-a");
        let other = tempdir("isolation-b");
        let mut mine = FileRegistry::default();
        let mut theirs = FileRegistry::default();
        mine.report(&root, &touch("a.txt", FileAction::Write));
        theirs.report(&other, &touch("b.txt", FileAction::Write));
        assert_eq!(mine.entries().len(), 1);
        assert_eq!(theirs.entries().len(), 1);
        assert_ne!(mine.entries()[0].path, theirs.entries()[0].path);
        std::fs::remove_dir_all(&root).unwrap();
        std::fs::remove_dir_all(&other).unwrap();
    }

    #[test]
    fn spelling_variants_merge_into_one_entry() {
        let root = tempdir("spellings");
        std::fs::write(root.join("f.txt"), "x").unwrap();
        let mut registry = FileRegistry::default();
        for spelling in ["f.txt", "./f.txt", "sub/../f.txt"] {
            registry.report(&root, &touch(spelling, FileAction::Read));
        }
        assert_eq!(registry.entries().len(), 1);
        assert!(registry.entries()[0].reported.len() <= 8);
        std::fs::remove_dir_all(&root).unwrap();
    }

    /// btime is the recreate signal: on platforms/filesystems that report
    /// it (macOS always, Linux via statx on btime-capable filesystems) a
    /// delete + recreate yields a different `ObjectId` even if the inode
    /// number is recycled. Where btime is unavailable the id degrades to
    /// weak identity — documented, handled conservatively for grants.
    #[test]
    fn object_id_distinguishes_a_recreate_when_btime_exists() {
        let root = tempdir("btime");
        let file = root.join("f.txt");
        std::fs::write(&file, "one").unwrap();
        let first = object_id(&file).expect("file exists");
        std::fs::remove_file(&file).unwrap();
        std::fs::write(&file, "two").unwrap();
        let second = object_id(&file).expect("file exists");
        // btime is the recreate signal, and on platforms whose probe MUST
        // report it — Linux (statx) and macOS (st_birthtime) — a zero here
        // means the runner filesystem lacks creation times and the
        // strong-identity path is silently dead. Fail loudly: a green CI
        // must prove statx/st_birthtime actually returned a value. Other
        // unixes may legitimately degrade to weak identity; they warn.
        #[cfg(any(target_os = "linux", target_vendor = "apple"))]
        {
            assert_ne!(
                first.btime, 0,
                "btime missing on this filesystem: {}",
                file.display()
            );
            // btime precision is filesystem-dependent (coarse ticks on
            // some volumes), so the recreate signal is the WHOLE object
            // id. Inode reuse inside one btime tick is the residual weak
            // spot — the same class of limitation as btime == 0.
            assert_ne!(first, second, "recreate must change object identity");
        }
        #[cfg(not(any(target_os = "linux", target_vendor = "apple")))]
        {
            if first.btime != 0 {
                assert_ne!(first, second, "recreate must change object identity");
            } else {
                eprintln!(
                    "warning: no btime on {} — weak identity, recreate-id check skipped",
                    file.display()
                );
            }
        }
        // An in-place rewrite keeps BOTH the inode and the birth time —
        // same object, new content version.
        std::fs::write(&file, "three").unwrap();
        let third = object_id(&file).expect("file exists");
        assert_eq!(second.ino, third.ino);
        assert_eq!(second.btime, third.btime);
        std::fs::remove_dir_all(&root).unwrap();
    }

    /// Weak identity (`btime == 0`): the registry sees metadata only, so
    /// the stamp NEVER decides identity — a stamp change on the same
    /// object id is a content version and the grant stands. Swap
    /// detection for granted files moved to the read path, which
    /// byte-compares freshly read content against the snapshot version.
    #[test]
    fn weak_identity_keeps_the_grant_and_defers_to_the_read_path() {
        let root = tempdir("weak");
        let outside = tempdir("weak-out");
        let file = outside.join("f.txt");
        std::fs::write(&file, "aaaa").unwrap();

        let mut registry = FileRegistry::default();
        registry.report(
            &root,
            &touch(&file.display().to_string(), FileAction::Write),
        );
        // Rewind the entry into a simulated no-btime world: same dev+ino,
        // btime 0, granted, with an accepted stamp.
        let real = registry.entries()[0].object.unwrap();
        let stamp = registry.entries()[0].stamp.unwrap();
        let weak = ObjectId { btime: 0, ..real };
        {
            let entry = &mut registry.entries[0];
            entry.origin = Some(weak);
            entry.object = Some(weak);
            entry.stamp = Some(stamp);
            entry.grant = Some(weak);
            entry.state = ObjectState::Present;
        }

        // Same weak object, same stamp: still the granted file.
        inject(&mut registry, 0, weak, stamp);
        assert_eq!(registry.entries()[0].state, ObjectState::Present);
        assert_eq!(
            registry.entries()[0].access(registry.root().unwrap()),
            Access::Granted
        );

        // Same weak object, CHANGED stamp: still the same object id with
        // no observed missing period — a content version, grant kept.
        // Whether the new bytes are a swap is decided when the file is
        // actually read (byte-compare against the snapshot), not here.
        inject(
            &mut registry,
            0,
            weak,
            (stamp.0 + 1, stamp.1 + 1, stamp.2 + 1),
        );
        assert_eq!(registry.entries()[0].state, ObjectState::Present);
        assert_eq!(
            registry.entries()[0].access(registry.root().unwrap()),
            Access::Granted
        );

        // A workspace file on the same weak identity keeps the
        // content-version reading: same inode + new stamp is Present.
        std::fs::write(root.join("local.txt"), "x").unwrap();
        registry.report(&root, &touch("local.txt", FileAction::Read));
        let local_real = registry.entries()[1].object.unwrap();
        let local_stamp = registry.entries()[1].stamp.unwrap();
        let local_weak = ObjectId {
            btime: 0,
            ..local_real
        };
        {
            let entry = &mut registry.entries[1];
            entry.origin = Some(local_weak);
            entry.object = Some(local_weak);
            entry.stamp = Some(local_stamp);
        }
        inject(
            &mut registry,
            1,
            local_weak,
            (local_stamp.0 + 9, local_stamp.1, local_stamp.2),
        );
        assert_eq!(registry.entries()[1].state, ObjectState::Present);
        std::fs::remove_dir_all(&root).unwrap();
        std::fs::remove_dir_all(&outside).unwrap();
    }
}
