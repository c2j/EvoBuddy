//! Artifact V1 step 2: per-task reading snapshots, versions and quoting.
//!
//! A [`Reading`] is the right panel's current file for one task: the bytes
//! actually read, the version those bytes hash to, the truncation state and
//! the authorization/state flags around them. It is a snapshot of what was
//! read — never a live view of the file — so a quote taken from it cannot
//! silently pick up bytes the user never saw.
//!
//! Discovery and identity stay in [`crate::files`]; this module only reads
//! what the registry already knows and keeps the panel honest about it:
//!
//! - **caps follow the request** — [`ReadIntent::AgentPreview`] reads at
//!   most [`AGENT_PREVIEW_CAP`] (512 KiB) for agent-write-triggered probes;
//!   [`ReadIntent::Explicit`] reads at [`USER_READ_CAP`] (5 MiB) for `Read`
//!   row clicks, list opens and 「查看新版」. Merging sources never re-reads.
//! - **no focus stealing** — agent writes only set `pending_update` (and
//!   probe at the agent cap to confirm the displayed version still matches);
//!   the snapshot is replaced only by an explicit user open or reload.
//! - **one snapshot per task** — pinned state and the current snapshot live
//!   on [`crate::model::Task`], survive task switches and panel collapse,
//!   and are never persisted.
//! - **global budget** — [`SnapshotBudget`] caps snapshot count and bytes
//!   across all tasks. Eviction drops the least-recently-viewed snapshot of
//!   a *non-current* task first; the open task's reading is never evicted,
//!   and a load that still does not fit degrades to a status instead of
//!   silently dropping what the user is reading.

use std::path::{Path, PathBuf};

use crate::files::{
    self, Access, ContentEvidence, FileAction, FileTouch, GrantedBaseline, ObjectId, ObjectState,
};
use crate::media::{self, ImageMeta};
use crate::model::{App, Route};

/// Cap for reads an agent write event triggers: a probe to learn whether the
/// displayed version still matches, never a user-facing open.
pub const AGENT_PREVIEW_CAP: usize = 512 * 1024;
/// Cap for explicit user reads: `Read` row clicks, list opens, 「查看新版」.
/// Images are held to the same encoded-byte cap; their *decoded* size is
/// checked separately against [`IMAGE_DECODED_HARD_CAP`] and the snapshot
/// budget.
pub const USER_READ_CAP: usize = 5 * 1024 * 1024;
/// Hard stop on decoded image size (RGBA bytes). A tiny encoded PNG can
/// still expand without bound, so the header dimensions are checked before
/// the snapshot is even budgeted. The global budget's `max_bytes` is the
/// real limit in practice; this only guards a raised budget.
pub const IMAGE_DECODED_HARD_CAP: u64 = 256 * 1024 * 1024;

/// Global snapshot budget defaults. Eight 5 MiB snapshots would be 40 MiB;
/// the byte cap bites first at 24 MiB. TODO(V1): revisit with image decode
/// budgets when V3 lands — decoded images count toward `max_bytes` too.
pub const DEFAULT_MAX_SNAPSHOTS: usize = 8;
pub const DEFAULT_MAX_SNAPSHOT_BYTES: usize = 24 * 1024 * 1024;

/// What asked for the read. The cap follows the request, not the entry, so
/// the same file previews smaller for the agent and fuller for the user.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum ReadIntent {
    /// Agent-write-triggered probe: [`AGENT_PREVIEW_CAP`].
    AgentPreview,
    /// User asked (`Read` row, list open, 「查看新版」): [`USER_READ_CAP`].
    Explicit,
}

impl ReadIntent {
    pub fn cap(self) -> usize {
        match self {
            ReadIntent::AgentPreview => AGENT_PREVIEW_CAP,
            ReadIntent::Explicit => USER_READ_CAP,
        }
    }
}

/// The display state of a reading. Every variant has a label — the panel
/// never shows a blank for a file it cannot display.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum ReadStatus {
    /// Snapshot holds the complete file (within the request's cap).
    Ready,
    /// Snapshot holds only the first `cap` bytes; the tail is unverified.
    Truncated,
    /// The path does not resolve right now. A kept snapshot still shows —
    /// it is the last bytes actually read, labelled as such.
    Missing,
    /// Outside the workspace with no live per-object grant.
    Unauthorized,
    /// IO error or non-UTF-8 text (`detail` carries the reason).
    Unreadable,
    /// The snapshot budget could not fit this read; nothing was loaded.
    OverBudget,
    /// Bytes were evicted to make room elsewhere. Path, pin and version
    /// hints survive; the panel offers a reload instead of silently
    /// showing a newer version.
    Released,
}

impl ReadStatus {
    pub fn label(self) -> &'static str {
        match self {
            ReadStatus::Ready => "Ready",
            ReadStatus::Truncated => "Truncated",
            ReadStatus::Missing => "Missing",
            ReadStatus::Unauthorized => "Not authorized",
            ReadStatus::Unreadable => "Unreadable",
            ReadStatus::OverBudget => "Over snapshot budget",
            ReadStatus::Released => "Snapshot released",
        }
    }
}

/// Bytes actually read, plus what proves which version they are. `version`
/// hashes the displayed bytes — path, inode and mtime alone never stand in
/// for content (issue #54: 「所见即所引」).
#[derive(Clone, Debug)]
pub struct Snapshot {
    /// Bytes that were read, already cut to the request's cap: UTF-8 text,
    /// or the encoded PNG/JPEG when [`Self::image`] is set.
    pub bytes: Vec<u8>,
    /// The file was longer than the cap; only the displayed part is known.
    pub truncated: bool,
    /// Content version: FNV-1a over `bytes` mixed with `truncated`.
    pub version: u64,
    /// Which request produced this snapshot.
    pub intent: ReadIntent,
    /// Filesystem object observed at read time, for replacement checks.
    pub object: Option<ObjectId>,
    /// (size, mtime) observed at read time; together with `object` it is
    /// the identity re-checked before a reload or an external open.
    pub stamp: Option<(u64, i64, i64)>,
    /// File size observed at read time, for "showing X of Y" notices.
    pub file_size: u64,
    /// Set for PNG/JPEG snapshots. `bytes` then holds the *encoded* image;
    /// the budget charges [`ImageMeta::decoded_bytes`] instead of
    /// `bytes.len()`.
    pub image: Option<ImageMeta>,
    /// Set for PDF snapshots. `bytes` then holds the document itself and the
    /// policy — which page, at what size, and whether the request is allowed
    /// at all — lives in [`crate::pdf`]. The host rasterizes; nothing here
    /// decodes a page.
    pub pdf: Option<crate::pdf::PdfDocument>,
    /// Set for DOCX snapshots. `bytes` then holds the container; the block
    /// model lives in [`crate::office`]. A container cut by the read cap is
    /// refused rather than half-parsed, so this is only ever a whole
    /// document.
    pub office: Option<crate::office::DocxDocument>,
    /// Set for HTML and SVG snapshots. `bytes` then holds the source; the
    /// blocks and the list of what was deliberately not shown live in
    /// [`crate::web`]. Nothing in that module executes or loads.
    pub web: Option<crate::web::WebDocument>,
}

impl Snapshot {
    /// Display text for text snapshots; `None` for image, PDF, document and
    /// markup snapshots, whose bytes are not selectable text.
    pub fn text(&self) -> Option<&str> {
        if self.image.is_some()
            || self.pdf.is_some()
            || self.office.is_some()
            || self.web.is_some()
        {
            return None;
        }
        std::str::from_utf8(&self.bytes).ok()
    }

    /// What this snapshot costs the budget: decoded RGBA bytes for images
    /// (the cache the user actually holds), encoded bytes for text.
    pub fn charge(&self) -> usize {
        match self.image {
            Some(image) => usize::try_from(image.decoded_bytes()).unwrap_or(usize::MAX),
            None => self.bytes.len(),
        }
    }

    pub fn status(&self) -> ReadStatus {
        if self.truncated {
            ReadStatus::Truncated
        } else {
            ReadStatus::Ready
        }
    }
}

/// The task's current file reading: pinned path, latest snapshot, and the
/// hints that say the disk moved on without touching what is displayed.
#[derive(Clone, Debug)]
pub struct Reading {
    /// Canonical target path — the same identity the registry merges by.
    pub path: PathBuf,
    /// Display label (workspace-relative when inside, full path outside).
    pub label: String,
    /// What the panel shows right now.
    pub status: ReadStatus,
    /// Human-readable reason for `status` when it is not self-evident.
    pub detail: Option<String>,
    /// The displayed snapshot. `None` for Released/OverBudget/Unauthorized
    /// reads, or kept alongside `Missing`/`Unreadable` as last-known bytes.
    pub snapshot: Option<Snapshot>,
    /// A write/delete was reported for this path since the snapshot was
    /// taken — 「查看新版」offers the newer version.
    pub pending_update: bool,
    /// The filesystem object behind `path` is not the snapshot's object:
    /// deleted-and-recreated or a retargeted link. Grants never carried.
    pub object_replaced: bool,
    /// The user fixed this file; nothing moves it but an explicit action.
    pub pinned: bool,
    /// Logical clock of the last user-visible interaction, for LRU eviction.
    pub last_viewed: u64,
    /// Read clock of the load that produced `snapshot`. Change review
    /// compares it with the clock a change was reported at: a snapshot
    /// loaded before the report still holds the bytes the change started
    /// from, so it can never vouch for the version the change left behind.
    pub snapshot_clock: u64,
    /// Decoded bytes the UI reported for this reading's rendered view —
    /// markdown-embedded images live outside the snapshot but are still a
    /// decoded-image cache, so they count toward the same budget. Reset
    /// whenever a new snapshot lands; the UI re-reports after rendering.
    pub aux_bytes: usize,
}

impl Reading {
    /// Snapshot text for display, `None` when there is nothing to show
    /// (released, image, or non-text payload).
    pub fn text(&self) -> Option<&str> {
        self.snapshot.as_ref().and_then(Snapshot::text)
    }

    /// Whether selection quoting is possible: needs displayed *text*
    /// bytes — image snapshots have none.
    pub fn quotable(&self) -> bool {
        self.text().is_some()
    }
}

/// Global budget for snapshots across every task. Counted in snapshots
/// that hold bytes; status-only readings cost nothing.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SnapshotBudget {
    pub max_snapshots: usize,
    pub max_bytes: usize,
}

impl Default for SnapshotBudget {
    fn default() -> Self {
        SnapshotBudget {
            max_snapshots: DEFAULT_MAX_SNAPSHOTS,
            max_bytes: DEFAULT_MAX_SNAPSHOT_BYTES,
        }
    }
}

/// Where snapshot bytes come from. The filesystem implementation is the
/// default; tests inject a stub to prove quoting never touches disk.
pub trait ReadBackend {
    fn read_capped(&self, path: &Path, cap: usize) -> Result<RawRead, ReadFailure>;
}

/// What a backend returns for one capped read. `bytes` are raw — UTF-8
/// validity and image classification happen in [`App::load_reading`], so
/// binary files reach the image path instead of dying at the backend.
#[derive(Clone, Debug)]
pub struct RawRead {
    /// The path this read came from. Routing needs it: a `.pdf` extension is
    /// half of what makes a read a document preview, and bytes alone cannot
    /// say it.
    pub path: PathBuf,
    /// Bytes kept, at most `cap` (a text snapshot later trims a split
    /// trailing char; an image needs the cap intact to stay decodable).
    pub bytes: Vec<u8>,
    /// The file was longer than `cap`.
    pub truncated: bool,
    /// File size at read time.
    pub size: u64,
    /// Filesystem object at read time.
    pub object: Option<ObjectId>,
    /// (size, mtime) fingerprint at read time — with `object` it is the
    /// identity external-open and reload re-checks on disk.
    pub stamp: Option<(u64, i64, i64)>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ReadFailure {
    /// Path does not resolve to a file.
    Missing,
    /// Bytes are not UTF-8 and not a PNG/JPEG — a backend that can tell
    /// early may still report this; [`FsBackend`] leaves the call to the
    /// load path, which classifies raw bytes itself.
    NotUtf8,
    /// Any other IO failure; the string is the reason.
    Io(String),
}

/// The production backend: the same capped read `preview_session::
/// read_preview` performs, minus its UTF-8 gate — binary files are images
/// now, and non-UTF-8 text is rejected by the caller with a reason.
pub struct FsBackend;

impl ReadBackend for FsBackend {
    fn read_capped(&self, path: &Path, cap: usize) -> Result<RawRead, ReadFailure> {
        let meta = std::fs::metadata(path).map_err(|error| {
            if error.kind() == std::io::ErrorKind::NotFound {
                ReadFailure::Missing
            } else {
                ReadFailure::Io(error.to_string())
            }
        })?;
        if meta.is_dir() {
            return Err(ReadFailure::Io("is a directory".into()));
        }
        let file = std::fs::File::open(path).map_err(|error| {
            if error.kind() == std::io::ErrorKind::NotFound {
                ReadFailure::Missing
            } else {
                ReadFailure::Io(error.to_string())
            }
        })?;
        let mut buf = Vec::new();
        use std::io::Read;
        file.take(cap as u64 + 1)
            .read_to_end(&mut buf)
            .map_err(|error| ReadFailure::Io(error.to_string()))?;
        let truncated = buf.len() > cap;
        if truncated {
            buf.truncate(cap);
        }
        Ok(RawRead {
            path: path.to_path_buf(),
            bytes: buf,
            truncated,
            size: meta.len(),
            object: files::object_id(path),
            stamp: Some(files::stamp_of(&meta)),
        })
    }
}

/// FNV-1a over the displayed bytes plus the truncation flag. Deliberately
/// not a cryptographic hash: it identifies "the bytes on screen", nothing
/// more.
fn content_version(bytes: &[u8], truncated: bool) -> u64 {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for &byte in bytes {
        hash ^= u64::from(byte);
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    hash ^= u64::from(truncated);
    hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    hash
}

fn snapshot_of(raw: RawRead, intent: ReadIntent) -> Snapshot {
    let version = content_version(&raw.bytes, raw.truncated);
    Snapshot {
        bytes: raw.bytes,
        truncated: raw.truncated,
        version,
        intent,
        object: raw.object,
        stamp: raw.stamp,
        file_size: raw.size,
        image: None,
        pdf: None,
        office: None,
        web: None,
    }
}

/// UTF-8 bytes for a text snapshot. A read cut mid-character at the cap
/// trims the partial char; genuinely invalid bytes — including a file that
/// simply ends mid-sequence — are not text.
fn utf8_text_bytes(bytes: &[u8], truncated: bool) -> Option<Vec<u8>> {
    match std::str::from_utf8(bytes) {
        Ok(_) => Some(bytes.to_vec()),
        Err(error) if error.error_len().is_none() && truncated => {
            Some(bytes[..error.valid_up_to()].to_vec())
        }
        Err(_) => None,
    }
}

/// The bytes a snapshot of this raw read would hash: UTF-8 text trimmed to
/// a char boundary, encoded image and PDF bytes kept whole. `None` when the
/// read yields nothing displayable — mirrors [`payload_of`] without the
/// status.
fn version_bytes(raw: &RawRead) -> Option<Vec<u8>> {
    if media::image_format(&raw.bytes).is_some() {
        // An image snapshot only exists for a complete read; a truncated
        // probe can never match it.
        return (!raw.truncated).then(|| raw.bytes.clone());
    }
    if crate::pdf::routes_to_pdf(&raw.path, &raw.bytes) {
        return match pdf_route(raw) {
            PdfRoute::Document(_) => (!raw.truncated).then(|| raw.bytes.clone()),
            PdfRoute::Text => utf8_text_bytes(&raw.bytes, raw.truncated),
            PdfRoute::Refused(_, _) => None,
        };
    }
    // A container or a markup preview only exists when it parsed whole, so a
    // refused read hashes to nothing rather than to bytes nothing displays.
    if crate::office::routes_to_docx(&raw.path, &raw.bytes) {
        return office_document(raw).is_ready().then(|| raw.bytes.clone());
    }
    if let Some(kind) = crate::web::routes_to_web(&raw.path, &raw.bytes) {
        return web_document(kind, raw).is_ready().then(|| raw.bytes.clone());
    }
    utf8_text_bytes(&raw.bytes, raw.truncated)
}

/// The DOCX preview this raw read yields, or the refusal that says why it
/// yields none.
fn office_document(raw: &RawRead) -> crate::office::DocxDocument {
    crate::office::DocxDocument::parse(
        &raw.bytes,
        raw.truncated,
        &crate::office::DocxLimits::default(),
    )
}

/// The markup preview this raw read yields, or the refusal that says why it
/// yields none.
fn web_document(kind: crate::web::WebKind, raw: &RawRead) -> crate::web::WebDocument {
    crate::web::WebDocument::parse_bytes(
        kind,
        &raw.bytes,
        raw.truncated,
        &crate::web::WebLimits::default(),
    )
}

/// The content version a raw read proves, computed exactly the way a
/// snapshot's `version` is. `None` when the read yields nothing
/// displayable. Review uses this so a verified target version and a
/// displayed snapshot version are the same number.
pub(crate) fn read_version(raw: &RawRead) -> Option<u64> {
    version_bytes(raw).map(|bytes| content_version(&bytes, raw.truncated))
}

/// The display text of a raw read: the same bytes a text snapshot would
/// keep. `None` for image, PDF, document and markup payloads, and for
/// non-UTF-8 content.
pub(crate) fn read_text(raw: &RawRead) -> Option<String> {
    if media::image_format(&raw.bytes).is_some()
        || is_pdf_document(raw)
        || crate::office::routes_to_docx(&raw.path, &raw.bytes)
        || crate::web::routes_to_web(&raw.path, &raw.bytes).is_some()
    {
        return None;
    }
    utf8_text_bytes(&raw.bytes, raw.truncated).and_then(|bytes| String::from_utf8(bytes).ok())
}

/// Whether this read is previewed as a PDF document rather than as text.
pub(crate) fn is_pdf_document(raw: &RawRead) -> bool {
    crate::pdf::routes_to_pdf(&raw.path, &raw.bytes)
        && matches!(pdf_route(raw), PdfRoute::Document(_))
}

/// What a successful capped read becomes: a snapshot plus the status and
/// reason to show. `None` snapshot means "read happened, nothing displayable"
/// — the caller keeps last-known bytes on a same-path reload.
fn payload_of(raw: RawRead, intent: ReadIntent) -> (Option<Snapshot>, ReadStatus, Option<String>) {
    if media::image_format(&raw.bytes).is_some() {
        return image_payload(raw, intent);
    }
    if crate::pdf::routes_to_pdf(&raw.path, &raw.bytes) {
        let route = pdf_route(&raw);
        return match route {
            PdfRoute::Document(document) => {
                let mut snapshot = snapshot_of(raw, intent);
                snapshot.pdf = Some(document);
                (Some(snapshot), ReadStatus::Ready, None)
            }
            PdfRoute::Text => text_payload(raw, intent),
            PdfRoute::Refused(status, reason) => (None, status, Some(reason)),
        };
    }
    if crate::office::routes_to_docx(&raw.path, &raw.bytes) {
        let document = office_document(&raw);
        return match document.status() {
            crate::office::DocxStatus::Ready => {
                let mut snapshot = snapshot_of(raw, intent);
                snapshot.office = Some(document);
                (Some(snapshot), ReadStatus::Ready, None)
            }
            crate::office::DocxStatus::Truncated => (
                None,
                ReadStatus::Truncated,
                Some("文档超过读取上限，只读到前一部分，无法预览".to_string()),
            ),
            crate::office::DocxStatus::Refused(reason) => {
                (None, ReadStatus::Unreadable, Some(reason.clone()))
            }
        };
    }
    if let Some(kind) = crate::web::routes_to_web(&raw.path, &raw.bytes) {
        let document = web_document(kind, &raw);
        return match document.status() {
            crate::web::WebStatus::Ready => {
                let mut snapshot = snapshot_of(raw, intent);
                snapshot.web = Some(document);
                (Some(snapshot), ReadStatus::Ready, None)
            }
            crate::web::WebStatus::Truncated => (
                None,
                ReadStatus::Truncated,
                Some("文件超过读取上限，只读到前一部分，无法预览".to_string()),
            ),
            crate::web::WebStatus::Refused(reason) => {
                (None, ReadStatus::Unreadable, Some(reason.clone()))
            }
        };
    }
    text_payload(raw, intent)
}

/// The text path: UTF-8 bytes become the snapshot, anything else is refused
/// with a reason. A `.pdf` that is neither a document nor text says so.
fn text_payload(raw: RawRead, intent: ReadIntent) -> (Option<Snapshot>, ReadStatus, Option<String>) {
    match utf8_text_bytes(&raw.bytes, raw.truncated) {
        Some(bytes) => {
            let snapshot = snapshot_of(
                RawRead {
                    bytes,
                    ..raw
                },
                intent,
            );
            let status = snapshot.status();
            (Some(snapshot), status, None)
        }
        None => (
            None,
            ReadStatus::Unreadable,
            Some(if crate::pdf::is_pdf_path(&raw.path) {
                "不是 PDF 文档（缺少 %PDF- 文件头），也不是可显示的文本".to_string()
            } else {
                "file is not UTF-8 text".to_string()
            }),
        ),
    }
}

/// The baseline a grant on `path` acknowledges right now: cap-independent
/// evidence of the bytes an explicit read would take in, or
/// [`GrantedBaseline::Undisplayable`] when the read fails or yields
/// nothing displayable. Binding at grant time is what keeps a swap
/// between the grant and the first read from quietly becoming the
/// baseline — and the undisplayable tag keeps a swap *out of*
/// undisplayable content from doing the same.
pub(crate) fn baseline_at(path: &Path) -> GrantedBaseline {
    match FsBackend.read_capped(path, USER_READ_CAP) {
        Ok(raw) => {
            let evidence = ContentEvidence::of(&raw.bytes);
            match payload_of(raw, ReadIntent::Explicit).0 {
                Some(_) => GrantedBaseline::Content(evidence),
                None => GrantedBaseline::Undisplayable,
            }
        }
        Err(_) => GrantedBaseline::Undisplayable,
    }
}

/// PNG/JPEG path. The encoded bytes are already capped by the request; a
/// truncated image cannot be trusted to decode, and the decoded size is
/// checked against [`IMAGE_DECODED_HARD_CAP`] before the budget ever sees
/// it — a small file must not expand into an unbounded decode.
fn image_payload(raw: RawRead, intent: ReadIntent) -> (Option<Snapshot>, ReadStatus, Option<String>) {
    if raw.truncated {
        return (
            None,
            ReadStatus::Truncated,
            Some("image is larger than the read cap; only the first part was read".into()),
        );
    }
    let Some(meta) = media::image_meta(&raw.bytes) else {
        return (
            None,
            ReadStatus::Unreadable,
            Some("not a readable PNG or JPEG image".into()),
        );
    };
    if meta.decoded_bytes() > IMAGE_DECODED_HARD_CAP {
        return (
            None,
            ReadStatus::Unreadable,
            Some(format!(
                "image is {}x{} — too large to decode within the image limit",
                meta.width, meta.height
            )),
        );
    }
    let mut snapshot = snapshot_of(raw, intent);
    snapshot.image = Some(meta);
    (Some(snapshot), ReadStatus::Ready, None)
}

/// What a read routed to the PDF preview becomes. Decided once, so the
/// snapshot, its version and its display text can never disagree about it.
enum PdfRoute {
    /// A document the panel rasterizes.
    Document(crate::pdf::PdfDocument),
    /// Bytes that are text after all — shown as text rather than left blank.
    Text,
    /// Refused, with the status and the reason the panel shows verbatim.
    Refused(ReadStatus, String),
}

/// A PDF becomes a snapshot only when the bytes describe a document the
/// panel may render. A document cut by the read cap, one past a limit, or
/// one whose bytes say nothing about its pages comes back as a refusal with
/// the reason the panel shows verbatim — a partial render is never invented.
///
/// A `.pdf` whose bytes describe no page and read as text is text: routing it
/// into the renderer would leave the user staring at a page that never
/// renders, with the content permanently out of reach.
fn pdf_route(raw: &RawRead) -> PdfRoute {
    let document =
        crate::pdf::PdfDocument::parse(&raw.bytes, raw.truncated, &crate::pdf::PdfLimits::default());
    let status = document.status().clone();
    match status {
        crate::pdf::PdfStatus::Ready => {
            // Page objects inside compressed streams say nothing about the
            // count, so a document that does not read as text stays a
            // document and the renderer reports the authoritative count.
            if document.pages() > 0 || utf8_text_bytes(&raw.bytes, raw.truncated).is_none() {
                PdfRoute::Document(document)
            } else {
                PdfRoute::Text
            }
        }
        crate::pdf::PdfStatus::Truncated => PdfRoute::Refused(
            ReadStatus::Truncated,
            "PDF 未完整读取：文件超过读取上限，无法预览".to_string(),
        ),
        crate::pdf::PdfStatus::OverLimit(reason) | crate::pdf::PdfStatus::Invalid(reason) => {
            PdfRoute::Refused(ReadStatus::Unreadable, reason)
        }
    }
}

/// Pure resolution half of [`App::markdown_image`]: `markdown` is the
/// path of the file being rendered, `root` the task workspace root.
/// Returns the canonical target only when it stays inside `root`.
pub fn markdown_image_target(
    root: &Path,
    markdown: &Path,
    src: &str,
) -> Result<PathBuf, String> {
    let raw = src.trim();
    // `![a](<my img.png>)` may bracket spaces; unbracketed src ends at the
    // first whitespace (an optional "title" may follow it).
    let inner = if let Some(bracketed) = raw
        .strip_prefix('<')
        .and_then(|inner| inner.strip_suffix('>'))
    {
        bracketed.trim().to_string()
    } else {
        raw.split_whitespace()
            .next()
            .unwrap_or(raw)
            .to_string()
    };
    if inner.is_empty() {
        return Err("empty image source".into());
    }
    if inner.starts_with('#') {
        return Err("fragment links are not images".into());
    }
    let lower = inner.to_ascii_lowercase();
    if lower.contains("://") || lower.starts_with("//") {
        return Err("remote images are not loaded".into());
    }
    if ["data:", "javascript:", "vbscript:", "file:"]
        .iter()
        .any(|scheme| lower.starts_with(scheme))
    {
        return Err("only relative image paths inside the workspace are loaded".into());
    }
    let decoded = percent_decode(&inner);
    // Absolute before *and* after decoding: `%2Fws%2Fimg.png` is still an
    // absolute path, just spelled indirectly.
    if Path::new(&inner).is_absolute() || Path::new(&decoded).is_absolute() {
        return Err("absolute image paths are not loaded".into());
    }
    let canon_root = files::canonical_root(root);
    let md = files::canonicalize_lenient(markdown);
    if !md.starts_with(&canon_root) {
        return Err(
            "the markdown file is outside the workspace; its images are not authorized".into(),
        );
    }
    let base = md.parent().ok_or("markdown path has no parent")?;
    // Normalize *before* canonicalizing so `..` collapses lexically —
    // otherwise a not-yet-existing path could smuggle an escape past the
    // containment check.
    let joined = files::normalize(&base.join(decoded));
    let target = files::canonicalize_lenient(&joined);
    if !target.starts_with(&canon_root) {
        return Err("image path escapes the workspace".into());
    }
    // A dangling symlink keeps the link path here (lenient canonicalize
    // re-appends the missing leaf). The link still *names* a target
    // outside the workspace that may appear later, so it cannot be judged
    // by its actual target — refuse it; a resolvable link is already
    // judged by its real target above.
    if target.is_symlink() {
        return Err(
            "symlink target cannot be resolved; it may point outside the workspace".into(),
        );
    }
    Ok(target)
}

fn hex_val(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}

/// Decode `%XX` escapes in a URL-ish image source. Invalid escapes pass
/// through literally; the result is interpreted as a path either way.
fn percent_decode(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == b'%' && index + 3 <= bytes.len() {
            if let (Some(high), Some(low)) = (
                hex_val(bytes[index + 1]),
                hex_val(bytes[index + 2]),
            ) {
                out.push(high * 16 + low);
                index += 3;
                continue;
            }
        }
        out.push(bytes[index]);
        index += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// A selection range in *source* coordinates: 0-based lines, columns in
/// chars within the line. The UI maps its guttered view back to these; the
/// model slices the snapshot, so the quote can only contain bytes the user
/// actually saw.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct QuoteRange {
    pub start_line: usize,
    pub start_col: usize,
    pub end_line: usize,
    pub end_col: usize,
}

/// What quoting produced: the text to insert plus the identity of the
/// snapshot it came from.
#[derive(Clone, Debug)]
pub struct Quote {
    /// Ready to insert into the composer — file name, line span, version
    /// and the `> `-quoted selection. Never auto-sent.
    pub insert: String,
    pub label: String,
    pub version: u64,
    /// 1-based, inclusive.
    pub start_line: usize,
    pub end_line: usize,
}

/// Byte offset of the start of every line (the `\n` belongs to the
/// previous line's span).
fn line_starts(text: &str) -> Vec<usize> {
    let mut starts = vec![0];
    for (index, byte) in text.bytes().enumerate() {
        if byte == b'\n' {
            starts.push(index + 1);
        }
    }
    starts
}

/// Map (line, col-in-chars) to a byte offset, clamped to the line's end.
fn offset_at(text: &str, starts: &[usize], line: usize, col_chars: usize) -> Option<usize> {
    let start = *starts.get(line)?;
    let rest = &text[start..];
    let line_end = rest.find('\n').map(|i| start + i).unwrap_or(text.len());
    let mut offset = start;
    for (seen, ch) in rest[..line_end - start].chars().enumerate() {
        if seen == col_chars {
            break;
        }
        offset += ch.len_utf8();
    }
    Some(offset.min(line_end))
}

/// One registry entry as the panel lists it.
#[derive(Clone, Debug)]
pub struct FileRow {
    pub path: PathBuf,
    pub label: String,
    pub access: Access,
    pub state: ObjectState,
    pub sources: files::FileSources,
}

impl App {
    /// The task's registry entries as panel rows, in report order.
    pub fn artifact_file_rows(&self, task: usize) -> Vec<FileRow> {
        let Some(task) = self.tasks.get(task) else {
            return Vec::new();
        };
        let root = task.files.root();
        task.files
            .entries()
            .iter()
            .map(|entry| FileRow {
                path: entry.path.clone(),
                label: root
                    .map(|root| entry.label(root))
                    .unwrap_or_else(|| entry.path.display().to_string()),
                access: root
                    .map(|root| entry.access(root))
                    .unwrap_or(Access::External),
                state: entry.state,
                sources: entry.sources,
            })
            .collect()
    }

    /// The task's current reading, if any.
    pub fn reading(&self, task: usize) -> Option<&Reading> {
        self.tasks.get(task)?.reading.as_ref()
    }

    /// The route's task index — the "current" task whose snapshot the
    /// budget protects from eviction.
    fn current_task(&self) -> Option<usize> {
        match self.route {
            Route::Task(index) => Some(index),
            _ => None,
        }
    }

    /// (snapshot count, charged bytes) across all tasks. Images charge
    /// their decoded size; markdown-embedded image caches the UI reported
    /// via [`Self::set_reading_aux`] count too.
    fn budget_used(&self) -> (usize, usize) {
        let mut count = 0;
        let mut bytes = 0usize;
        for task in &self.tasks {
            if let Some(reading) = &task.reading {
                if let Some(snapshot) = &reading.snapshot {
                    count += 1;
                    bytes = bytes.saturating_add(snapshot.charge());
                }
                bytes = bytes.saturating_add(reading.aux_bytes);
            }
        }
        (count, bytes)
    }

    /// Drop the least-recently-viewed snapshot belonging to a task other
    /// than `protected`, until `needed_bytes`/`needed_count` fit or nothing
    /// evictable remains. Returns whether the budget now fits.
    ///
    /// Eviction only starts after proving the load CAN fit: if even
    /// releasing every non-protected snapshot would not make room, the
    /// answer is `false` with nothing evicted — a doomed load must not
    /// destroy readings it can never replace (review fix 5).
    fn make_room(
        &mut self,
        protected: Option<usize>,
        needed_bytes: usize,
        needed_count: usize,
    ) -> bool {
        let budget = self.read_budget;
        // Phase 1: the best case is every evictable snapshot gone.
        let (count, bytes) = self.budget_used();
        let (evictable_count, evictable_bytes) = self
            .tasks
            .iter()
            .enumerate()
            .filter(|(index, _)| Some(*index) != protected)
            .filter_map(|(_, task)| {
                let reading = task.reading.as_ref()?;
                let snapshot = reading.snapshot.as_ref()?;
                Some((1usize, snapshot.charge().saturating_add(reading.aux_bytes)))
            })
            .fold((0usize, 0usize), |(c, b), (dc, db)| {
                (c + dc, b.saturating_add(db))
            });
        let fits_if_all_evicted = count - evictable_count + needed_count <= budget.max_snapshots
            && bytes.saturating_sub(evictable_bytes) + needed_bytes <= budget.max_bytes;
        if !fits_if_all_evicted {
            return false;
        }
        // Phase 2: evict least-recently-viewed first, as before.
        loop {
            let (count, bytes) = self.budget_used();
            if count + needed_count <= budget.max_snapshots
                && bytes + needed_bytes <= budget.max_bytes
            {
                return true;
            }
            // Oldest-viewed evictable reading: any task but the protected
            // (current) one, holding bytes. Non-pinned snapshots go first
            // (a pin is the user's explicit "keep this"); pinned ones are
            // evicted only as a last resort so the budget can never
            // deadlock on pins alone.
            let victim = self
                .tasks
                .iter()
                .enumerate()
                .filter(|(index, _)| Some(*index) != protected)
                .filter_map(|(index, task)| {
                    let reading = task.reading.as_ref()?;
                    reading.snapshot.as_ref()?;
                    Some((index, reading.pinned, reading.last_viewed))
                })
                .min_by_key(|(_, pinned, viewed)| (*pinned, *viewed))
                .map(|(index, pinned, _)| (index, pinned));
            let Some((victim, was_pinned)) = victim else {
                return false;
            };
            if let Some(reading) = self.tasks[victim].reading.as_mut() {
                reading.snapshot = None;
                reading.aux_bytes = 0;
                reading.status = ReadStatus::Released;
                reading.detail = Some(if was_pinned {
                    "pinned snapshot released to stay within the memory budget; reopen to reload"
                        .into()
                } else {
                    "snapshot released to stay within the memory budget; reopen to reload".into()
                });
            }
        }
    }

    fn touch(&mut self) {
        self.read_clock += 1;
    }

    /// Open `reported` as the task's current reading. `reported` resolves
    /// like every registry path (relative to the task workspace). Explicit
    /// opens are the only way the displayed snapshot changes besides
    /// 「查看新版」 — agent writes never reach this method.
    pub fn open_reading(
        &mut self,
        task_index: usize,
        reported: &Path,
        intent: ReadIntent,
        backend: &dyn ReadBackend,
    ) -> Option<ReadStatus> {
        let task = self.tasks.get(task_index)?;
        let root = crate::model::task_file_root(&self.workspaces, task);
        let canon = files::resolve_reported(&root, &reported.to_string_lossy())?;
        self.load_reading(task_index, canon, intent, backend, true)
    }

    /// 「查看新版」: re-read the current reading's path at the explicit cap
    /// and replace the snapshot. Keeps the old bytes on failure — a missing
    /// or unreadable file shows its state over the last good snapshot.
    pub fn view_reading_latest(
        &mut self,
        task_index: usize,
        backend: &dyn ReadBackend,
    ) -> Option<ReadStatus> {
        let path = self.tasks.get(task_index)?.reading.as_ref()?.path.clone();
        self.load_reading(task_index, path, ReadIntent::Explicit, backend, false)
    }

    /// Pin or unpin the current reading. Pinning is what the user does by
    /// choosing to look; it survives task switches with the task.
    pub fn set_reading_pinned(&mut self, task: usize, pinned: bool) {
        if let Some(reading) = self.tasks.get_mut(task).and_then(|t| t.reading.as_mut()) {
            reading.pinned = pinned;
        }
    }

    /// UI-reported decoded bytes a reading's rendered view is holding —
    /// markdown-embedded images decode outside the snapshot but are still
    /// a decoded-image cache, so they count toward the same budget. Keyed
    /// by path because the UI reports on an idle tick, after the user may
    /// already have switched tasks. The value resets on every new
    /// snapshot; the UI re-reports after rendering.
    ///
    /// The report is enforced against the budget: bytes that would push
    /// the total over `max_bytes` are refused — already-counted bytes are
    /// never dropped to make room, so the running total cannot exceed the
    /// cap through this path.
    pub fn set_reading_aux(&mut self, path: &Path, bytes: usize) -> Result<(), String> {
        let (_, mut used_bytes) = self.budget_used();
        let mut changed = false;
        let mut matched = false;
        let mut rejected = false;
        for task in &mut self.tasks {
            let Some(reading) = task.reading.as_mut() else {
                continue;
            };
            if reading.path != path {
                continue;
            }
            matched = true;
            if reading.aux_bytes == bytes {
                continue;
            }
            if used_bytes - reading.aux_bytes + bytes > self.read_budget.max_bytes {
                rejected = true;
                continue;
            }
            used_bytes = used_bytes - reading.aux_bytes + bytes;
            reading.aux_bytes = bytes;
            changed = true;
        }
        if changed {
            self.touch();
        }
        if !matched {
            // No reading owns this path anymore (evicted or replaced
            // between render and the idle report): refuse so the UI
            // rebuilds and releases the decoded widgets it is holding.
            Err("no reading at this path".into())
        } else if rejected {
            Err("embedded images exceed the snapshot memory budget".into())
        } else {
            Ok(())
        }
    }

    /// Would `bytes` of UI-reported decoded images still fit the budget
    /// for the reading at `path`? The UI asks BEFORE decoding so an
    /// over-budget embedded image is refused with a reason instead of
    /// decoded and then dropped after the fact. An unmatched path is
    /// answered conservatively against the whole budget — the report it
    /// belongs to is about to be refused anyway.
    pub fn aux_fits(&self, path: &Path, bytes: usize) -> bool {
        let (_, mut used_bytes) = self.budget_used();
        let mut matched = false;
        for task in &self.tasks {
            let Some(reading) = task.reading.as_ref() else {
                continue;
            };
            if reading.path != path {
                continue;
            }
            matched = true;
            if used_bytes - reading.aux_bytes + bytes > self.read_budget.max_bytes {
                return false;
            }
            used_bytes = used_bytes - reading.aux_bytes + bytes;
        }
        matched || used_bytes + bytes <= self.read_budget.max_bytes
    }

    /// Decide whether the current reading may be handed to the OS "open"
    /// verb, and return the path to open. Re-checks authorization *and*
    /// object identity at action time: a file deleted, replaced or
    /// de-authorized since it was read refuses with a reason instead of
    /// opening something other than what the user saw.
    pub fn external_open_target(&mut self, task_index: usize) -> Result<PathBuf, String> {
        let task = self.tasks.get(task_index).ok_or("no such task")?;
        let reading = task.reading.as_ref().ok_or("nothing is open")?;
        let path = reading.path.clone();
        let root = crate::model::task_file_root(&self.workspaces, task);
        let canon_root = files::canonical_root(&root);
        let entry = task
            .files
            .entries()
            .iter()
            .find(|entry| entry.path == path);
        let access = entry.map(|entry| entry.access(&canon_root)).unwrap_or_else(|| {
            if path.starts_with(&canon_root) {
                Access::Workspace
            } else {
                Access::External
            }
        });
        if access == Access::External {
            return Err("outside the workspace and not authorized".into());
        }
        if let Some(entry) = entry {
            match entry.state {
                ObjectState::Missing => return Err("the file no longer exists".into()),
                ObjectState::Replaced => {
                    return Err("the file was replaced since it was read".into());
                }
                ObjectState::Present => {}
            }
        }
        // Identity is the object id plus observation history — NOT the
        // content stamp (issue #54: object identity ≠ content version).
        // A same-object content change is a new version the grant still
        // covers; only a different object refuses the open.
        let expected_object = reading
            .snapshot
            .as_ref()
            .and_then(|snapshot| snapshot.object)
            .or_else(|| entry.and_then(|entry| entry.object));
        let expected_stamp = reading
            .snapshot
            .as_ref()
            .and_then(|snapshot| snapshot.stamp)
            .or_else(|| entry.and_then(|entry| entry.stamp()));
        match files::probe(&path) {
            files::Probe::Missing => Err("the file no longer exists".into()),
            files::Probe::Present { is_dir: true, .. } => {
                Err("the path is now a directory".into())
            }
            files::Probe::Present {
                object: now_object,
                stamp: now_stamp,
                ..
            } => {
                let object_ok = match (expected_object, now_object) {
                    (Some(expected), Some(now)) => expected == now,
                    _ => true,
                };
                // Weak identity on a GRANTED file (`btime == 0`): the
                // stamp is forgeable (`touch -r` reproduces size+mtime),
                // so this is only a best-effort conservative check — the
                // reload path byte-compares content, which is the real
                // enforcement. Erring toward refusal is the safe
                // direction for an external open.
                let stamp_ok = !(access == Access::Granted
                    && now_object.is_some_and(|object| self.weak_identity(&object)))
                    || expected_stamp.is_none_or(|expected| expected == now_stamp);
                if object_ok && stamp_ok {
                    Ok(path)
                } else {
                    Err("the file was replaced since it was read".into())
                }
            }
            files::Probe::Unknown => Err("could not verify the file on disk".into()),
        }
    }

    /// Resolve a `![alt](src)` reference from the current reading's
    /// markdown file to an authorized local path. Only *relative* sources
    /// whose canonical target stays inside the task workspace resolve —
    /// remote URLs, absolute paths, `data:` URIs, `../` escapes and
    /// symlink escapes all refuse, and a markdown file outside the
    /// workspace never auto-authorizes its images.
    pub fn markdown_image(&self, task_index: usize, src: &str) -> Result<PathBuf, String> {
        let task = self.tasks.get(task_index).ok_or("no such task")?;
        let reading = task.reading.as_ref().ok_or("nothing is open")?;
        let root = crate::model::task_file_root(&self.workspaces, task);
        markdown_image_target(&root, &reading.path, src)
    }

    /// Shared load path for [`Self::open_reading`] and
    /// [`Self::view_reading_latest`]. `replace_slot` distinguishes a fresh
    /// open (the old reading is gone either way) from a reload of the same
    /// path (the old snapshot survives a failed reload).
    fn load_reading(
        &mut self,
        task_index: usize,
        canon: PathBuf,
        intent: ReadIntent,
        backend: &dyn ReadBackend,
        replace_slot: bool,
    ) -> Option<ReadStatus> {
        // Re-resolve the live target: a symlink retargeted since the path
        // was canonicalized is judged where it points NOW — a workspace
        // file swapped for a link to an outside file must not read as
        // workspace content.
        let canon = files::canonicalize_lenient(&canon);
        let (root, old) = {
            let task = self.tasks.get(task_index)?;
            let root = crate::model::task_file_root(&self.workspaces, task);
            (root, task.reading.clone())
        };
        // A reload whose path now resolves elsewhere is a retarget: judge
        // it as a new target would need an explicit open, so refuse and
        // keep the old reading (bytes and path) with a reason — never
        // silently swap the slot for the new location.
        if !replace_slot {
            if let Some(old_reading) = &old {
                if old_reading.path != canon {
                    let mut kept = old_reading.clone();
                    kept.status = ReadStatus::Unauthorized;
                    kept.detail =
                        Some("the file at this path now resolves elsewhere; reopen it explicitly".into());
                    kept.pending_update = false;
                    self.store_reading(task_index, kept);
                    return Some(ReadStatus::Unauthorized);
                }
            }
        }
        let same_path = old.as_ref().is_some_and(|r| r.path == canon);
        let entry_pos = {
            let task = &self.tasks[task_index];
            task.files
                .entries()
                .iter()
                .position(|entry| entry.path == canon)
        };
        let label = {
            let task = &self.tasks[task_index];
            let canon_root = files::canonical_root(&root);
            entry_pos
                .map(|index| task.files.entries()[index].label(&canon_root))
                .unwrap_or_else(|| {
                    canon
                        .file_name()
                        .map(|name| name.to_string_lossy().to_string())
                        .unwrap_or_else(|| canon.display().to_string())
                })
        };
        let access = {
            let task = &self.tasks[task_index];
            let canon_root = files::canonical_root(&root);
            match entry_pos {
                Some(index) => task.files.entries()[index].access(&canon_root),
                None if canon.starts_with(&canon_root) => Access::Workspace,
                None => Access::External,
            }
        };

        let mut reading = Reading {
            path: canon.clone(),
            label,
            status: ReadStatus::Missing,
            detail: None,
            snapshot: None,
            pending_update: false,
            object_replaced: false,
            pinned: old.as_ref().is_some_and(|r| r.path == canon && r.pinned),
            last_viewed: 0,
            snapshot_clock: 0,
            aux_bytes: 0,
        };

        // A dangling symlink cannot be judged — same refusal
        // `markdown_image_target` gives embedded images.
        if canon.is_symlink() && canon.canonicalize().is_err() {
            return self.store_failure(
                task_index,
                old,
                same_path,
                reading,
                ReadStatus::Unreadable,
                Some("link target cannot be resolved".into()),
            );
        }

        if access == Access::External {
            // A replaced entry keeps its replacement notice — "never
            // authorized" would misdescribe a file the user already
            // granted and that was then swapped out from under it.
            let replaced = entry_pos.is_some_and(|index| {
                self.tasks[task_index].files.entries()[index].state == ObjectState::Replaced
            });
            // A reload that lost authorization keeps the last bytes on
            // screen — they were read while authorized — with the notice.
            return self.store_failure(
                task_index,
                old,
                same_path && !replace_slot,
                reading,
                ReadStatus::Unauthorized,
                Some(if replaced {
                    "the file was replaced; authorize it again to read the new version".into()
                } else {
                    "outside the workspace; the user must grant this file explicitly".into()
                }),
            );
        }

        // Live re-check before any bytes are read: a granted external file
        // must still be the granted object on disk, and a same-path reload
        // must not silently swap in a replaced object — both refuse with
        // a reason instead of reading something other than what was
        // authorized or shown.
        let found = files::probe(&canon);
        // Weak identity (`btime == 0`, or the test override): the object
        // id cannot prove a recreate, so a granted file's swap check is
        // deferred to a byte-compare of the fresh read against the
        // snapshot's content version below — the stamp is forgeable and
        // decides nothing.
        let weak_granted = access == Access::Granted
            && matches!(
                &found,
                files::Probe::Present {
                    object: Some(object),
                    ..
                } if self.weak_identity(object)
            );
        // The weak-identity baseline lives on the registry entry, not on
        // this task's single reading slot: viewing another file, a
        // refresh or an evicted snapshot must not hand a swapped file
        // back its old grant.
        let baseline = self.tasks[task_index].files.granted_baseline_for(&canon);
        // A baseline of acknowledged bytes is betrayed by any read that
        // disagrees with them, and a read that produced nothing cannot be
        // checked at all — bytes we cannot vouch for are not the bytes
        // that were authorized, so the grant goes. An undisplayable
        // baseline can only be betrayed by content that becomes
        // displayable, which the compare below refuses.
        let swap_on_unreadable = weak_granted && matches!(baseline, GrantedBaseline::Content(_));
        if access == Access::Granted {
            let granted = entry_pos.and_then(|index| {
                self.tasks[task_index].files.entries()[index].granted_object()
            });
            if let (Some(granted), files::Probe::Present {
                object: Some(now), ..
            }) = (granted, &found)
            {
                // Object identity (dev + ino + btime) is the primary
                // signal: a stamp change on the same object is a new
                // content version, not a replacement — the grant stands.
                // On weak identity the byte-compare after the read is
                // the swap check instead.
                if granted != *now {
                    self.tasks[task_index].files.clear_grant_for(&canon);
                    self.tasks[task_index].files.mark_replaced_for(&canon);
                    return self.store_failure(
                        task_index,
                        old,
                        same_path && !replace_slot,
                        reading,
                        ReadStatus::Unauthorized,
                        Some("the granted file was replaced; authorize it again".into()),
                    );
                }
            }
        }
        if same_path && !replace_slot {
            let seen = old
                .as_ref()
                .and_then(|r| r.snapshot.as_ref())
                .and_then(|s| s.object);
            if let (Some(seen), files::Probe::Present {
                object: Some(now), ..
            }) = (seen, &found)
            {
                if seen != *now {
                    // The object behind the path is not the snapshot's —
                    // keep the old reading whole and say why, never swap
                    // bytes the user did not ask to replace. The registry
                    // row says so too, without waiting for a refresh.
                    self.tasks[task_index].files.mark_replaced_for(&canon);
                    let mut kept = old.expect("same_path implies old");
                    kept.object_replaced = true;
                    kept.detail = Some(
                        "the file was replaced since this snapshot; open it again to load the new version"
                            .into(),
                    );
                    let status = kept.status;
                    self.store_reading(task_index, kept);
                    return Some(status);
                }
            }
        }

        let raw = match backend.read_capped(&canon, intent.cap()) {
            Ok(raw) => raw,
            Err(failure) => {
                // Weak identity: the file is there but cannot be read —
                // bytes we cannot vouch for are not the bytes that were
                // authorized, so the grant goes (a `Missing` path keeps
                // its current behaviour: nothing was read to compare).
                if swap_on_unreadable && !matches!(failure, ReadFailure::Missing) {
                    return self.weak_swap_refusal(task_index, &canon, old, reading, same_path);
                }
                let (status, detail) = match failure {
                    ReadFailure::Missing => (ReadStatus::Missing, None),
                    ReadFailure::NotUtf8 => (
                        ReadStatus::Unreadable,
                        Some("file is not UTF-8 text".to_string()),
                    ),
                    ReadFailure::Io(reason) => (ReadStatus::Unreadable, Some(reason)),
                };
                // Reload of the same path keeps the last snapshot under
                // the failure notice; a fresh open of a missing file
                // simply has nothing to show.
                return self.store_failure(task_index, old, same_path, reading, status, detail);
            }
        };

        // Weak identity: evidence of what this read actually took in,
        // captured before `payload_of` consumes the raw bytes, together
        // with whether the cap cut it short. The truncation flag is what
        // tells "the file is longer than this read" from "the file itself
        // changed": an untruncated read covers the whole file and must
        // match the acknowledged bytes exactly, so a replacement that is
        // merely shorter cannot slip through (review round 9).
        let fresh_evidence = weak_granted.then(|| (ContentEvidence::of(&raw.bytes), raw.truncated));
        if let (true, Some((evidence, _))) = (weak_granted, &fresh_evidence) {
            // A grant that never bound a baseline binds to what this read
            // acknowledges; the registry only records while unbound, so a
            // later read can never re-anchor a baseline.
            self.tasks[task_index]
                .files
                .record_granted_baseline_for(&canon, GrantedBaseline::Content(evidence.clone()));
        }
        let swap_by_bytes = match (&baseline, &fresh_evidence) {
            (GrantedBaseline::Content(acknowledged), Some((fresh, truncated))) => {
                !acknowledged.matches(fresh, *truncated)
            }
            _ => false,
        };

        let (snapshot, payload_status, payload_detail) = payload_of(raw, intent);
        let had_snapshot = old.as_ref().is_some_and(|r| r.snapshot.is_some());
        let protected = self.current_task();

        let Some(snapshot) = snapshot else {
            // Weak identity: content that exists but is not displayable
            // (non-UTF-8 text, corrupt or oversized image). The bytes
            // decide: content that is not what was authorized costs the
            // grant, while the acknowledged bytes that merely cannot be
            // shown at this cap — a truncated image preview — do not.
            if swap_by_bytes {
                return self.weak_swap_refusal(task_index, &canon, old, reading, same_path);
            }
            // Read succeeded but nothing displayable came of it (non-UTF-8
            // text, oversized/corrupt/truncated image). A same-path reload
            // keeps the last good bytes under the reason; a fresh open just
            // shows the status.
            return self.store_failure(
                task_index,
                old,
                same_path,
                reading,
                payload_status,
                payload_detail,
            );
        };

        // Weak identity: the object id could not prove the granted file
        // was not swapped, so on EVERY read — an explicit open as much as
        // a reload, whatever else this task is currently showing — the
        // fresh bytes are checked against the entry's granted baseline.
        // Unchanged bytes pass — a same-content swap carries no new
        // information; anything else may be a replacement, so the grant is
        // revoked and re-authorization required. A baseline that
        // acknowledged undisplayable content has nothing to match, so any
        // displayable read is refused outright: it cannot be the file the
        // user authorized. The accepted conservative trade: a legitimate
        // rewrite costs one extra grant on weak-identity platforms. A
        // re-grant rebinds the baseline to what the user acknowledged, so
        // re-authorizing does not dead-loop. Residual: byte-identical
        // swaps are undetectable (and harmless), a truncated read cannot
        // vouch for its sub-block remainder, and the grant's probe and
        // binding read are two syscalls apart; the stronger held-fd +
        // nlink check is future work — see files.rs.
        let swapped = match &baseline {
            GrantedBaseline::Unbound => false,
            GrantedBaseline::Undisplayable => true,
            GrantedBaseline::Content(_) => swap_by_bytes,
        };
        if weak_granted && swapped {
            return self.weak_swap_refusal(task_index, &canon, old, reading, same_path);
        }

        // The slot being replaced frees its old bytes first; the budget
        // only has to find room for the delta plus evictions elsewhere.
        if had_snapshot {
            if let Some(current) = self.tasks[task_index].reading.as_mut() {
                current.snapshot = None;
                current.aux_bytes = 0;
            }
        }
        let charge = snapshot.charge();
        let fits = self.make_room(protected, charge, 1);
        if !fits {
            // No room even after evicting. Whatever reading the task had
            // stays whole — a different-path open must not drop the
            // snapshot the user was looking at, and a same-path reload
            // keeps the previous bytes under the reason.
            if let Some(mut kept) = old {
                kept.detail = Some(if same_path {
                    "new version did not fit the snapshot budget; still showing the previous one"
                        .into()
                } else {
                    "the file did not fit the snapshot budget; keeping the current reading"
                        .into()
                });
                self.store_reading(task_index, kept);
                return Some(ReadStatus::OverBudget);
            }
            reading.status = ReadStatus::OverBudget;
            reading.detail = Some(format!(
                "snapshot needs {charge} bytes; budget is {} bytes across {} snapshots",
                self.read_budget.max_bytes, self.read_budget.max_snapshots
            ));
            self.store_reading(task_index, reading);
            return Some(ReadStatus::OverBudget);
        }

        // V2: the workspace default authorization covers whatever object now
        // lives at an in-workspace path, so a user who opens the file again
        // acknowledges the replacement and the entry is re-anchored to it —
        // later changes to that path are verifiable again. Outside-workspace
        // grants are never carried over: `grant()` stays the only way back.
        if access == Access::Workspace {
            self.tasks[task_index].files.reanchor_workspace_for(&canon);
        }

        let status = snapshot.status();
        let object_replaced = {
            let task = &self.tasks[task_index];
            task.files
                .entries()
                .iter()
                .find(|entry| entry.path == canon)
                .is_some_and(|entry| entry.state == ObjectState::Replaced)
        };
        reading.status = status;
        reading.snapshot = Some(snapshot);
        // Only a snapshot this load produced carries a clock of its own, and
        // that clock has to be strictly newer than every value observed
        // before the load: a change reported at the clock this load started
        // from predates these bytes. A kept or refused reading keeps the
        // clock of the bytes it still shows.
        self.touch();
        reading.snapshot_clock = self.read_clock;
        reading.object_replaced = object_replaced;
        self.store_reading(task_index, reading);
        Some(status)
    }

    /// Weak identity: what is on disk is not the content that was
    /// authorized (different bytes, or bytes that cannot be read or
    /// displayed at all). Revoke the grant, mark the row `Replaced` and
    /// refuse — keeping the old reading whole, since the bytes on screen
    /// were read while the file was authorized.
    fn weak_swap_refusal(
        &mut self,
        task_index: usize,
        canon: &Path,
        old: Option<Reading>,
        reading: Reading,
        same_path: bool,
    ) -> Option<ReadStatus> {
        self.tasks[task_index].files.clear_grant_for(canon);
        self.tasks[task_index].files.mark_replaced_for(canon);
        self.store_failure(
            task_index,
            old,
            same_path,
            reading,
            ReadStatus::Unauthorized,
            Some("the granted file was replaced; authorize it again".into()),
        )
    }

    /// Whether the probed object counts as weak identity — `btime == 0`
    /// on the filesystem, or the test-only `force_weak_identity` hook.
    fn weak_identity(&self, object: &files::ObjectId) -> bool {
        object.btime == 0 || self.force_weak_identity
    }

    /// Store a failed load. When the failure keeps the previous snapshot
    /// (`keep_old`), the WHOLE old reading is cloned — `aux_bytes`,
    /// `last_viewed` and `pinned` survive — and only status/detail
    /// change; rebuilding a fresh `Reading` here would silently drop the
    /// decoded-image bytes from the budget (review fix 4).
    fn store_failure(
        &mut self,
        task_index: usize,
        old: Option<Reading>,
        keep_old: bool,
        mut reading: Reading,
        status: ReadStatus,
        detail: Option<String>,
    ) -> Option<ReadStatus> {
        if keep_old {
            if let Some(mut kept) = old {
                kept.status = status;
                kept.detail = detail;
                self.store_reading(task_index, kept);
                return Some(status);
            }
        }
        reading.status = status;
        reading.detail = detail;
        self.store_reading(task_index, reading);
        Some(status)
    }

    fn store_reading(&mut self, task_index: usize, mut reading: Reading) {
        self.touch();
        reading.last_viewed = self.read_clock;
        // `aux_bytes` is deliberately NOT reset here: a freshly built
        // reading starts at 0, and a kept reading's rendered cache still
        // matches its unchanged snapshot.
        if let Some(task) = self.tasks.get_mut(task_index) {
            task.reading = Some(reading);
        }
    }

    /// Quote the current snapshot's selection. Pure: the bytes come from
    /// the stored snapshot, so quoting can never re-read the disk — a test
    /// stub proves no backend call happens.
    pub fn quote_reading(&mut self, task_index: usize, range: QuoteRange) -> Option<Quote> {
        let (insert, label, version, first, last) = {
            let reading = self.tasks.get(task_index)?.reading.as_ref()?;
            let snapshot = reading.snapshot.as_ref()?;
            let text = snapshot.text()?;
            let starts = line_starts(text);
            let start = offset_at(text, &starts, range.start_line, range.start_col)?;
            let end = offset_at(text, &starts, range.end_line, range.end_col)?;
            if end < start {
                return None;
            }
            let selected = &text[start..end];
            let first = range.start_line + 1;
            let last = range.end_line + 1;
            let mut insert = format!(
                "{} (lines {}-{}, snapshot {:016x}):\n",
                reading.label, first, last, snapshot.version
            );
            for line in selected.lines() {
                insert.push_str("> ");
                insert.push_str(line);
                insert.push('\n');
            }
            (insert, reading.label.clone(), snapshot.version, first, last)
        };
        self.touch();
        if let Some(reading) = self
            .tasks
            .get_mut(task_index)
            .and_then(|task| task.reading.as_mut())
        {
            reading.last_viewed = self.read_clock;
        }
        Some(Quote {
            insert,
            label,
            version,
            start_line: first,
            end_line: last,
        })
    }

    /// Agent file touches landed on this task's registry: mark the current
    /// reading when they concern its path. Writes additionally probe at the
    /// agent cap — if the displayed bytes still hash the same and the
    /// snapshot was not truncated, the write changed nothing visible and
    /// `pending_update` clears; anything else (or a failed probe) keeps the
    /// 「查看新版」 hint. The snapshot itself is never touched here.
    pub(crate) fn note_file_touches(&mut self, task_index: usize, touches: &[FileTouch]) {
        self.note_file_touches_with(task_index, touches, &[]);
    }

    /// [`Self::note_file_touches`] for a batch that also carried diff
    /// blocks: review binds each block to the report its own touch lands on.
    pub(crate) fn note_file_touches_with(
        &mut self,
        task_index: usize,
        touches: &[FileTouch],
        diffs: &[crate::review::BlockDiff],
    ) {
        // V2 change review records every reliable change report, whether or
        // not a reading is open — the review unit is the change event, not
        // the file on screen.
        self.record_review_reports(task_index, touches, diffs);
        /// What a matching touch asks the reading to do.
        enum Hit {
            /// Re-probe at the agent cap to learn whether the displayed
            /// version still matches.
            Probe {
                path: PathBuf,
                version: u64,
                was_truncated: bool,
            },
            /// Just flag that a newer version may exist.
            Mark,
        }
        let mut hits = Vec::new();
        {
            let Some(task) = self.tasks.get(task_index) else {
                return;
            };
            let Some(reading) = task.reading.as_ref() else {
                return;
            };
            let root = crate::model::task_file_root(&self.workspaces, task);
            for touch in touches {
                if touch.action == FileAction::Read {
                    continue;
                }
                let Some(target) = files::resolve_reported(&root, &touch.path) else {
                    continue;
                };
                if target != reading.path {
                    continue;
                }
                match touch.action {
                    FileAction::Write => hits.push(match &reading.snapshot {
                        Some(snapshot) => Hit::Probe {
                            path: reading.path.clone(),
                            version: snapshot.version,
                            was_truncated: snapshot.truncated,
                        },
                        None => Hit::Mark,
                    }),
                    FileAction::Delete => hits.push(Hit::Mark),
                    FileAction::Read => unreachable!(),
                }
            }
        }
        for hit in hits {
            match hit {
                Hit::Mark => {
                    if let Some(reading) = self.tasks[task_index].reading.as_mut() {
                        reading.pending_update = true;
                    }
                }
                Hit::Probe {
                    path,
                    version,
                    was_truncated,
                } => {
                    let raw = FsBackend.read_capped(&path, AGENT_PREVIEW_CAP).ok();
                    let still_current = raw.is_some_and(|raw| {
                        !was_truncated
                            && version_bytes(&raw)
                                .is_some_and(|bytes| {
                                    content_version(&bytes, raw.truncated) == version
                                })
                    });
                    if let Some(reading) = self.tasks[task_index].reading.as_mut() {
                        reading.pending_update = !still_current;
                    }
                }
            }
        }
        self.sync_reading(task_index);
    }

    /// Reconcile the reading's flags with the registry's freshest object
    /// state: missing paths mark `Missing` (kept bytes stay), replaced
    /// objects set `object_replaced`, and a restored object clears a stale
    /// `Missing` back to the snapshot's own status.
    pub(crate) fn sync_reading(&mut self, task_index: usize) {
        let Some(task) = self.tasks.get(task_index) else {
            return;
        };
        let Some(reading) = task.reading.as_ref() else {
            return;
        };
        let path = reading.path.clone();
        let snapshot_object = reading.snapshot.as_ref().and_then(|s| s.object);
        let snapshot_truncated = reading.snapshot.as_ref().is_some_and(|s| s.truncated);
        let had_missing = reading.status == ReadStatus::Missing;
        let entry = task
            .files
            .entries()
            .iter()
            .find(|entry| entry.path == path)
            .map(|entry| (entry.state, entry.object));
        let Some((state, object)) = entry else {
            return;
        };
        let Some(reading) = self.tasks[task_index].reading.as_mut() else {
            return;
        };
        match state {
            ObjectState::Missing => {
                if reading.status != ReadStatus::Unauthorized
                    && reading.status != ReadStatus::Released
                {
                    reading.status = ReadStatus::Missing;
                }
            }
            ObjectState::Replaced => {
                reading.object_replaced = true;
                reading.pending_update = true;
            }
            ObjectState::Present => {
                if let (Some(seen), Some(now)) = (snapshot_object, object) {
                    if seen != now {
                        reading.object_replaced = true;
                        reading.pending_update = true;
                    }
                }
                if had_missing && reading.snapshot.is_some() {
                    reading.status = if snapshot_truncated {
                        ReadStatus::Truncated
                    } else {
                        ReadStatus::Ready
                    };
                    reading.object_replaced = false;
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::App;

    fn tempdir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("eb-read-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    /// An app whose task lives in a workspace rooted at `root`, with `name`
    /// already registered the way a tool report would register it.
    fn app_with_file(root: &Path, name: &str) -> (App, usize) {
        let mut app = App::new();
        app.workspaces.push(crate::model::Workspace {
            id: "w".into(),
            name: "w".into(),
            root: root.display().to_string(),
            created_at: 0,
            updated_at: 0,
            state: crate::model::WorkspaceState::Kept,
        });
        let task = app.begin_task("read it").unwrap();
        app.tasks[task].workspace_id = Some("w".into());
        app.tasks[task].files.report(
            root,
            &FileTouch {
                path: name.to_string(),
                action: FileAction::Write,
            },
        );
        (app, task)
    }

    #[test]
    fn explicit_open_reads_up_to_five_mib_and_agent_probe_only_512_kib() {
        let root = tempdir("caps");
        // 600 KiB: between the two caps.
        let body = "x".repeat(600 * 1024);
        std::fs::write(root.join("big.txt"), &body).unwrap();

        let mut app = App::new();
        app.workspaces.push(crate::model::Workspace {
            id: "w".into(),
            name: "w".into(),
            root: root.display().to_string(),
            created_at: 0,
            updated_at: 0,
            state: crate::model::WorkspaceState::Kept,
        });
        let task = app.begin_task("caps").unwrap();
        app.tasks[task].workspace_id = Some("w".into());
        app.tasks[task].files.report(
            &root,
            &FileTouch {
                path: "big.txt".into(),
                action: FileAction::Write,
            },
        );

        // Agent-triggered probe: truncated at 512 KiB.
        let status = app.open_reading(
            task,
            &root.join("big.txt"),
            ReadIntent::AgentPreview,
            &FsBackend,
        );
        assert_eq!(status, Some(ReadStatus::Truncated));
        let snap = app.reading(task).unwrap().snapshot.as_ref().unwrap();
        assert_eq!(snap.bytes.len(), AGENT_PREVIEW_CAP);
        assert!(snap.truncated);

        // Explicit open: the full 600 KiB fits under 5 MiB — no truncation.
        let status = app.open_reading(
            task,
            &root.join("big.txt"),
            ReadIntent::Explicit,
            &FsBackend,
        );
        assert_eq!(status, Some(ReadStatus::Ready));
        let snap = app.reading(task).unwrap().snapshot.as_ref().unwrap();
        assert_eq!(snap.bytes.len(), body.len());
        assert!(!snap.truncated);
        assert_eq!(snap.intent, ReadIntent::Explicit);

        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn consecutive_updates_keep_the_old_snapshot_until_view_latest() {
        let root = tempdir("versions");
        std::fs::write(root.join("doc.md"), "version one").unwrap();
        let (mut app, task) = app_with_file(&root, "doc.md");
        app.open_reading(task, &root.join("doc.md"), ReadIntent::Explicit, &FsBackend);
        let first = app
            .reading(task)
            .unwrap()
            .snapshot
            .as_ref()
            .unwrap()
            .version;

        // The agent rewrites the file and reports it: the display keeps v1.
        std::fs::write(root.join("doc.md"), "version two").unwrap();
        app.tasks[task].files.report(
            &root,
            &FileTouch {
                path: "doc.md".into(),
                action: FileAction::Write,
            },
        );
        app.note_file_touches(
            task,
            &[FileTouch {
                path: "doc.md".into(),
                action: FileAction::Write,
            }],
        );
        let reading = app.reading(task).unwrap();
        assert_eq!(
            reading.snapshot.as_ref().unwrap().version,
            first,
            "the old snapshot stays"
        );
        assert_eq!(reading.snapshot.as_ref().unwrap().text(), Some("version one"));
        assert!(reading.pending_update, "a newer version is hinted");

        // 「查看新版」 is the only way the new bytes appear.
        app.view_reading_latest(task, &FsBackend);
        let reading = app.reading(task).unwrap();
        assert_eq!(reading.snapshot.as_ref().unwrap().text(), Some("version two"));
        assert_ne!(reading.snapshot.as_ref().unwrap().version, first);
        assert!(!reading.pending_update);

        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn quoting_comes_from_the_snapshot_and_never_reads_disk() {
        let root = tempdir("quote");
        std::fs::write(root.join("q.txt"), "alpha\nbeta\ngamma\n").unwrap();
        let (mut app, task) = app_with_file(&root, "q.txt");
        app.open_reading(task, &root.join("q.txt"), ReadIntent::Explicit, &FsBackend);

        // Change the file on disk; the quote must still serve v1. The quote
        // API takes no backend at all — it can only slice stored bytes.
        std::fs::write(root.join("q.txt"), "changed on disk\n").unwrap();

        let quote = app
            .quote_reading(
                task,
                QuoteRange {
                    start_line: 1,
                    start_col: 0,
                    end_line: 1,
                    end_col: 4,
                },
            )
            .expect("selection inside the snapshot");
        assert!(quote.insert.contains("beta"), "{}", quote.insert);
        assert!(quote.insert.contains("q.txt"));
        assert_eq!(quote.start_line, 2);
        assert_eq!(quote.end_line, 2);
        assert_eq!(
            quote.version,
            app.reading(task)
                .unwrap()
                .snapshot
                .as_ref()
                .unwrap()
                .version
        );

        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn merging_sources_does_not_replace_the_current_snapshot() {
        let root = tempdir("merge");
        std::fs::write(root.join("m.md"), "body").unwrap();
        let (mut app, task) = app_with_file(&root, "m.md");
        app.open_reading(task, &root.join("m.md"), ReadIntent::Explicit, &FsBackend);
        let version = app
            .reading(task)
            .unwrap()
            .snapshot
            .as_ref()
            .unwrap()
            .version;

        // Read then Write reports merge into one registry entry — and must
        // not touch the reading.
        for action in [FileAction::Read, FileAction::Write] {
            app.tasks[task].files.report(
                &root,
                &FileTouch {
                    path: "m.md".into(),
                    action,
                },
            );
        }
        app.note_file_touches(
            task,
            &[FileTouch {
                path: "m.md".into(),
                action: FileAction::Write,
            }],
        );
        // The write probe re-read identical bytes: no new version is hinted
        // because the displayed content did not change.
        let reading = app.reading(task).unwrap();
        assert_eq!(reading.snapshot.as_ref().unwrap().version, version);
        assert!(!reading.pending_update);

        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn task_switch_and_panel_collapse_keep_the_snapshot() {
        let root = tempdir("persist");
        std::fs::write(root.join("keep.txt"), "still here").unwrap();
        let (mut app, task) = app_with_file(&root, "keep.txt");
        app.open_reading(
            task,
            &root.join("keep.txt"),
            ReadIntent::Explicit,
            &FsBackend,
        );

        // Switch away and back; collapse is just detail_visible — neither
        // touches Task.reading.
        app.open_task(task);
        app.detail_visible = false;
        app.open_task(task);
        assert_eq!(
            app.reading(task).unwrap().snapshot.as_ref().unwrap().text(),
            Some("still here")
        );

        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn budget_evicts_the_oldest_non_current_snapshot_but_never_the_current_one() {
        let root = tempdir("budget");
        for name in ["a.txt", "b.txt", "c.txt"] {
            std::fs::write(root.join(name), format!("{name} body")).unwrap();
        }
        let mut app = App::new();
        app.read_budget = SnapshotBudget {
            max_snapshots: 2,
            max_bytes: 1 << 20,
        };
        app.workspaces.push(crate::model::Workspace {
            id: "w".into(),
            name: "w".into(),
            root: root.display().to_string(),
            created_at: 0,
            updated_at: 0,
            state: crate::model::WorkspaceState::Kept,
        });
        let mut tasks = Vec::new();
        for _ in 0..3 {
            let task = app.begin_task("t").unwrap();
            app.tasks[task].workspace_id = Some("w".into());
            app.tasks[task].files.report(
                &root,
                &FileTouch {
                    path: "a.txt".into(),
                    action: FileAction::Write,
                },
            );
            tasks.push(task);
        }
        // Each task opens a different file; only two snapshots fit.
        for (task, name) in tasks.iter().zip(["a.txt", "b.txt", "c.txt"]) {
            app.open_reading(*task, &root.join(name), ReadIntent::Explicit, &FsBackend);
        }
        // Route on the last task: its snapshot is protected, the oldest of
        // the others was evicted.
        app.open_task(tasks[2]);
        app.open_reading(
            tasks[2],
            &root.join("c.txt"),
            ReadIntent::Explicit,
            &FsBackend,
        );
        let states: Vec<ReadStatus> = tasks
            .iter()
            .map(|task| app.reading(*task).unwrap().status)
            .collect();
        assert_eq!(states[2], ReadStatus::Ready, "current task keeps its read");
        assert!(
            states[..2].contains(&ReadStatus::Released),
            "one older snapshot was evicted: {states:?}"
        );

        // A load that still cannot fit becomes OverBudget, and the current
        // reading is untouched.
        app.read_budget = SnapshotBudget {
            max_snapshots: 1,
            max_bytes: 1 << 20,
        };
        let big = "y".repeat(4096);
        std::fs::write(root.join("big.txt"), &big).unwrap();
        app.tasks[tasks[0]].files.report(
            &root,
            &FileTouch {
                path: "big.txt".into(),
                action: FileAction::Write,
            },
        );
        let status = app.open_reading(
            tasks[0],
            &root.join("big.txt"),
            ReadIntent::Explicit,
            &FsBackend,
        );
        assert_eq!(status, Some(ReadStatus::OverBudget));
        assert_eq!(app.reading(tasks[2]).unwrap().status, ReadStatus::Ready);

        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn unauthorized_and_missing_have_labels_not_blanks() {
        let root = tempdir("states");
        let outside = tempdir("outside");
        std::fs::write(outside.join("secret.txt"), "shh").unwrap();
        let (mut app, task) = app_with_file(&root, "gone.txt");
        // Report then delete: the entry exists but the file is missing.
        std::fs::remove_file(root.join("gone.txt")).ok();

        let status = app.open_reading(
            task,
            &root.join("gone.txt"),
            ReadIntent::Explicit,
            &FsBackend,
        );
        assert_eq!(status, Some(ReadStatus::Missing));
        assert_eq!(app.reading(task).unwrap().status.label(), "Missing");

        // A path outside the workspace with no grant is Unauthorized.
        app.tasks[task].files.report(
            &root,
            &FileTouch {
                path: outside.join("secret.txt").display().to_string(),
                action: FileAction::Read,
            },
        );
        let status = app.open_reading(
            task,
            &outside.join("secret.txt"),
            ReadIntent::Explicit,
            &FsBackend,
        );
        assert_eq!(status, Some(ReadStatus::Unauthorized));
        assert!(app.reading(task).unwrap().snapshot.is_none());

        std::fs::remove_dir_all(&root).unwrap();
        std::fs::remove_dir_all(&outside).unwrap();
    }

    /// Minimal PNG: signature + IHDR with the given dimensions. Not a
    /// decodable image — the model only reads the header.
    fn png_bytes(width: u32, height: u32) -> Vec<u8> {
        let mut bytes = b"\x89PNG\r\n\x1a\n".to_vec();
        bytes.extend_from_slice(&13u32.to_be_bytes());
        bytes.extend_from_slice(b"IHDR");
        bytes.extend_from_slice(&width.to_be_bytes());
        bytes.extend_from_slice(&height.to_be_bytes());
        bytes.extend_from_slice(&[8, 6, 0, 0, 0, 0, 0, 0, 0]);
        bytes
    }

    #[test]
    fn png_and_jpeg_open_as_image_snapshots_charged_by_decoded_size() {
        let root = tempdir("img");
        std::fs::write(root.join("pic.png"), png_bytes(64, 32)).unwrap();
        let mut jpeg = vec![0xFF, 0xD8, 0xFF, 0xE0, 0x00, 0x10];
        jpeg.extend_from_slice(b"JFIF\0\x01\x01\0\0\x01\0\x01\0\0");
        jpeg.extend_from_slice(&[0xFF, 0xC0, 0x00, 0x11, 0x08]);
        jpeg.extend_from_slice(&480u16.to_be_bytes());
        jpeg.extend_from_slice(&640u16.to_be_bytes());
        jpeg.extend_from_slice(&[3, 1, 0x22, 0, 2, 0x11, 1, 3, 0x11, 1]);
        std::fs::write(root.join("photo.jpg"), &jpeg).unwrap();

        for (name, width, height) in [("pic.png", 64, 32), ("photo.jpg", 640, 480)] {
            let (mut app, task) = app_with_file(&root, name);
            let status = app.open_reading(
                task,
                &root.join(name),
                ReadIntent::Explicit,
                &FsBackend,
            );
            assert_eq!(status, Some(ReadStatus::Ready), "{name}");
            let reading = app.reading(task).unwrap();
            let snapshot = reading.snapshot.as_ref().unwrap();
            let image = snapshot.image.expect("image snapshot");
            assert_eq!((image.width, image.height), (width, height));
            // The budget charges decoded RGBA bytes, not the tiny header.
            assert_eq!(snapshot.charge(), (width * height * 4) as usize);
            // No text to quote or copy from an image.
            assert!(snapshot.text().is_none());
            assert!(!reading.quotable());
        }

        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn corrupt_and_oversized_images_fail_with_reasons() {
        let root = tempdir("img-bad");
        // PNG signature but a header too short to parse.
        std::fs::write(root.join("corrupt.png"), b"\x89PNG\r\n\x1a\nshort").unwrap();
        // Tiny encoded file claiming a gigantic decode.
        std::fs::write(root.join("huge.png"), png_bytes(100_000, 100_000)).unwrap();
        let (mut app, task) = app_with_file(&root, "doc.txt");
        std::fs::write(root.join("doc.txt"), "keep me").unwrap();
        app.open_reading(task, &root.join("doc.txt"), ReadIntent::Explicit, &FsBackend);

        for (name, status) in [
            ("corrupt.png", ReadStatus::Unreadable),
            ("huge.png", ReadStatus::Unreadable),
        ] {
            app.tasks[task].files.report(
                &root,
                &FileTouch {
                    path: name.into(),
                    action: FileAction::Write,
                },
            );
            let got = app.open_reading(
                task,
                &root.join(name),
                ReadIntent::Explicit,
                &FsBackend,
            );
            assert_eq!(got, Some(status), "{name}");
            let reading = app.reading(task).unwrap();
            assert!(reading.detail.is_some(), "{name} needs a reason");
            assert!(reading.snapshot.is_none(), "{name} holds no snapshot");
        }

        // A same-path reload that turns corrupt keeps the last good bytes.
        std::fs::write(root.join("doc.txt"), "still fine").unwrap();
        app.open_reading(task, &root.join("doc.txt"), ReadIntent::Explicit, &FsBackend);
        std::fs::write(root.join("doc.txt"), b"\x89PNG\r\n\x1a\nshort").unwrap();
        app.view_reading_latest(task, &FsBackend);
        let reading = app.reading(task).unwrap();
        assert_eq!(reading.status, ReadStatus::Unreadable);
        assert_eq!(
            reading.snapshot.as_ref().unwrap().text(),
            Some("still fine")
        );

        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn huge_decoded_image_over_budget_is_rejected_without_losing_current() {
        let root = tempdir("img-budget");
        // 3000x3000 RGBA = 36 MB decoded — over the 24 MiB default budget,
        // from a header-only file.
        std::fs::write(root.join("dense.png"), png_bytes(3000, 3000)).unwrap();
        std::fs::write(root.join("v1.png"), png_bytes(8, 8)).unwrap();

        let (mut app, task) = app_with_file(&root, "v1.png");
        app.open_reading(task, &root.join("v1.png"), ReadIntent::Explicit, &FsBackend);
        let version = app
            .reading(task)
            .unwrap()
            .snapshot
            .as_ref()
            .unwrap()
            .version;

        // Replace v1.png with the huge-dims version and reload the same
        // path. Written in place — NOT fs::copy: copyfile_3 on macOS
        // rewrites the destination's birthtime to the source's, which
        // would (correctly) read as a different object, not a new
        // content version of the same one.
        std::fs::write(
            root.join("v1.png"),
            std::fs::read(root.join("dense.png")).unwrap(),
        )
        .unwrap();
        let status = app.view_reading_latest(task, &FsBackend);
        assert_eq!(status, Some(ReadStatus::OverBudget));
        // The previous snapshot survives — nothing was silently dropped.
        let reading = app.reading(task).unwrap();
        assert_eq!(reading.snapshot.as_ref().unwrap().version, version);

        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn image_larger_than_the_read_cap_is_truncated_not_decoded() {
        let root = tempdir("img-trunc");
        let mut bytes = png_bytes(4, 4);
        bytes.resize(USER_READ_CAP + 16, 0);
        std::fs::write(root.join("big.png"), &bytes).unwrap();
        let (mut app, task) = app_with_file(&root, "big.png");
        let status = app.open_reading(
            task,
            &root.join("big.png"),
            ReadIntent::Explicit,
            &FsBackend,
        );
        assert_eq!(status, Some(ReadStatus::Truncated));
        let reading = app.reading(task).unwrap();
        assert!(reading.snapshot.is_none());
        assert!(reading.detail.is_some());

        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn markdown_images_resolve_only_relative_paths_inside_the_workspace() {
        let root = tempdir("md-img");
        std::fs::create_dir_all(root.join("assets")).unwrap();
        std::fs::write(root.join("assets/pic.png"), png_bytes(4, 4)).unwrap();
        std::fs::write(root.join("doc.md"), "# hi\n").unwrap();
        let outside = tempdir("md-outside");
        std::fs::write(outside.join("ext.png"), png_bytes(4, 4)).unwrap();
        #[cfg(unix)]
        std::os::unix::fs::symlink(outside.join("ext.png"), root.join("link.png")).unwrap();

        let md = files::canonicalize_lenient(&root.join("doc.md"));
        let assets = files::canonicalize_lenient(&root.join("assets/pic.png"));

        // Relative paths that stay inside resolve, including `./`,
        // subdirectory hops that never leave, and percent-escapes.
        assert_eq!(
            markdown_image_target(&root, &md, "assets/pic.png").unwrap(),
            assets
        );
        assert_eq!(
            markdown_image_target(&root, &md, "./assets/../assets/pic.png").unwrap(),
            assets
        );
        assert_eq!(
            markdown_image_target(&root, &md, "assets%2Fpic.png").unwrap(),
            assets
        );

        // Every escape hatch refuses.
        for (src, why) in [
            ("../outside.png", "escapes"),
            ("assets/../../outside.png", "escapes"),
            ("/etc/passwd", "absolute"),
            ("https://example.com/x.png", "remote"),
            ("//example.com/x.png", "remote"),
            ("data:image/png;base64,AAAA", "relative"),
            ("file:///etc/passwd", "relative"),
            ("%2Fetc%2Fpasswd", "absolute"),
            ("%2e%2e%2foutside.png", "escapes"),
        ] {
            let result = markdown_image_target(&root, &md, src);
            assert!(result.is_err(), "{src} must refuse ({why})");
        }
        #[cfg(unix)]
        {
            // A symlink inside the workspace pointing outside resolves to
            // its real target — outside — and refuses.
            assert!(markdown_image_target(&root, &md, "link.png").is_err());
        }
        // A markdown file outside the workspace never auto-authorizes its
        // images, even for a perfectly relative source.
        let outside_md = files::canonicalize_lenient(&outside.join("doc.md"));
        std::fs::write(outside.join("doc.md"), "![x](ext.png)\n").unwrap();
        assert!(markdown_image_target(&root, &outside_md, "ext.png").is_err());

        std::fs::remove_dir_all(&root).unwrap();
        std::fs::remove_dir_all(&outside).unwrap();
    }

    #[test]
    fn markdown_image_uses_the_current_reading_as_base() {
        let root = tempdir("md-base");
        std::fs::create_dir_all(root.join("sub")).unwrap();
        std::fs::write(root.join("sub/pic.png"), png_bytes(4, 4)).unwrap();
        std::fs::write(root.join("sub/doc.md"), "![p](pic.png)\n").unwrap();
        let (mut app, task) = app_with_file(&root, "sub/doc.md");
        app.open_reading(
            task,
            &root.join("sub/doc.md"),
            ReadIntent::Explicit,
            &FsBackend,
        );
        let resolved = app.markdown_image(task, "pic.png").unwrap();
        assert!(resolved.ends_with("pic.png"));
        assert!(resolved.starts_with(files::canonical_root(&root)));

        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn external_open_rechecks_authorization_and_identity() {
        let root = tempdir("ext-open");
        std::fs::write(root.join("ok.txt"), "fine").unwrap();
        let (mut app, task) = app_with_file(&root, "ok.txt");
        app.open_reading(task, &root.join("ok.txt"), ReadIntent::Explicit, &FsBackend);
        assert!(app.external_open_target(task).is_ok());

        // Deleted after the read: refuse.
        std::fs::remove_file(root.join("ok.txt")).unwrap();
        assert!(app.external_open_target(task).is_err());
        std::fs::write(root.join("ok.txt"), "fine").unwrap();
        // Recreated with NO observation in between: btime differs even
        // when the inode is reused, so this is a different object —
        // refuse as replaced.
        assert!(app.external_open_target(task).is_err());

        // Unauthorized external file: the reading itself refuses to load,
        // and the open decision refuses too.
        let outside = tempdir("ext-outside");
        std::fs::write(outside.join("secret.txt"), "shh").unwrap();
        app.tasks[task].files.report(
            &root,
            &FileTouch {
                path: outside.join("secret.txt").display().to_string(),
                action: FileAction::Read,
            },
        );
        app.open_reading(
            task,
            &outside.join("secret.txt"),
            ReadIntent::Explicit,
            &FsBackend,
        );
        assert!(app.external_open_target(task).is_err());
        // After an explicit grant the same file opens.
        assert!(app.grant_artifact_file(task, &outside.join("secret.txt")));
        app.open_reading(
            task,
            &outside.join("secret.txt"),
            ReadIntent::Explicit,
            &FsBackend,
        );
        assert!(app.external_open_target(task).is_ok());

        std::fs::remove_dir_all(&root).unwrap();
        std::fs::remove_dir_all(&outside).unwrap();
    }

    #[test]
    fn embedded_image_bytes_count_toward_the_budget_and_reset() {
        let root = tempdir("aux");
        std::fs::write(root.join("doc.md"), "![p](pic.png)\n").unwrap();
        let (mut app, task) = app_with_file(&root, "doc.md");
        app.open_reading(task, &root.join("doc.md"), ReadIntent::Explicit, &FsBackend);
        let path = app.reading(task).unwrap().path.clone();

        // 20 MiB of decoded embedded images + snapshots must fit 24 MiB.
        app.set_reading_aux(&path, 20 * 1024 * 1024).unwrap();
        assert_eq!(app.reading(task).unwrap().aux_bytes, 20 * 1024 * 1024);

        // A second task's read cannot fit alongside the aux charge: the
        // oldest non-current snapshot is evicted instead. 4.5 MiB stays
        // under the 5 MiB read cap but pushes total charged bytes over
        // the 24 MiB budget (20 MiB aux + ~4.5 MiB + small snapshots).
        let app2_root = tempdir("aux2");
        std::fs::write(app2_root.join("big.txt"), "z".repeat(4_718_592)).unwrap();
        app.workspaces.push(crate::model::Workspace {
            id: "w2".into(),
            name: "w2".into(),
            root: app2_root.display().to_string(),
            created_at: 0,
            updated_at: 0,
            state: crate::model::WorkspaceState::Kept,
        });
        let task2 = app.begin_task("other").unwrap();
        app.tasks[task2].workspace_id = Some("w2".into());
        app.tasks[task2].files.report(
            &app2_root,
            &FileTouch {
                path: "big.txt".into(),
                action: FileAction::Write,
            },
        );
        // Route onto the new task so the first task's reading is evictable.
        app.open_task(task2);
        let status = app.open_reading(
            task2,
            &app2_root.join("big.txt"),
            ReadIntent::Explicit,
            &FsBackend,
        );
        assert_eq!(status, Some(ReadStatus::Ready));
        // task's snapshot was evicted to pay for task2's read + the aux.
        assert_eq!(app.reading(task).unwrap().status, ReadStatus::Released);

        // A reload resets the aux charge — the UI re-reports after render.
        let (mut app3, task3) = app_with_file(&root, "doc.md");
        app3.open_reading(task3, &root.join("doc.md"), ReadIntent::Explicit, &FsBackend);
        let path3 = app3.reading(task3).unwrap().path.clone();
        app3.set_reading_aux(&path3, 4096).unwrap();
        app3.view_reading_latest(task3, &FsBackend);
        assert_eq!(app3.reading(task3).unwrap().aux_bytes, 0);

        std::fs::remove_dir_all(&root).unwrap();
        std::fs::remove_dir_all(&app2_root).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn a_retargeted_symlink_is_judged_at_its_live_target() {
        let root = tempdir("retarget");
        let outside = tempdir("retarget-out");
        let real = root.join("doc.md");
        std::fs::write(&real, "# inside\n").unwrap();
        let link = root.join("link.md");
        std::os::unix::fs::symlink(&real, &link).unwrap();
        std::fs::write(outside.join("secret.md"), "# secret\n").unwrap();

        let (mut app, task) = app_with_file(&root, "link.md");
        let status = app.open_reading(task, &link, ReadIntent::Explicit, &FsBackend);
        assert_eq!(status, Some(ReadStatus::Ready));

        // The workspace path is swapped for a symlink pointing outside:
        // the live target — not the reported one — decides access.
        std::fs::remove_file(&real).unwrap();
        std::os::unix::fs::symlink(outside.join("secret.md"), &real).unwrap();
        let status = app.view_reading_latest(task, &FsBackend);
        assert_eq!(
            status,
            Some(ReadStatus::Unauthorized),
            "a retargeted symlink must not read outside content"
        );
        std::fs::remove_dir_all(&root).unwrap();
        std::fs::remove_dir_all(&outside).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn a_dangling_symlink_is_refused_not_missing() {
        let root = tempdir("dangling");
        let link = root.join("ghost.md");
        std::os::unix::fs::symlink(root.join("nowhere.md"), &link).unwrap();

        let mut app = App::new();
        app.workspaces.push(crate::model::Workspace {
            id: "w".into(),
            name: "w".into(),
            root: root.display().to_string(),
            created_at: 0,
            updated_at: 0,
            state: crate::model::WorkspaceState::Kept,
        });
        let task = app.begin_task("dangling").unwrap();
        app.tasks[task].workspace_id = Some("w".into());
        app.tasks[task].files.report(
            &root,
            &FileTouch {
                path: "ghost.md".into(),
                action: FileAction::Read,
            },
        );
        let status = app.open_reading(task, &link, ReadIntent::Explicit, &FsBackend);
        assert_eq!(status, Some(ReadStatus::Unreadable));
        assert!(app
            .reading(task)
            .unwrap()
            .detail
            .as_deref()
            .unwrap_or_default()
            .contains("cannot be resolved"));
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn a_swapped_granted_file_is_unauthorized_on_reload() {
        let root = tempdir("grant-swap");
        let outside = tempdir("grant-swap-out");
        let file = outside.join("data.txt");
        std::fs::write(&file, "v1").unwrap();

        let mut app = App::new();
        app.workspaces.push(crate::model::Workspace {
            id: "w".into(),
            name: "w".into(),
            root: root.display().to_string(),
            created_at: 0,
            updated_at: 0,
            state: crate::model::WorkspaceState::Kept,
        });
        let task = app.begin_task("grant swap").unwrap();
        app.tasks[task].workspace_id = Some("w".into());
        app.tasks[task].files.report(
            &root,
            &FileTouch {
                path: file.display().to_string(),
                action: FileAction::Write,
            },
        );
        assert!(app.grant_artifact_file(task, &file));
        let status = app.open_reading(task, &file, ReadIntent::Explicit, &FsBackend);
        assert_eq!(status, Some(ReadStatus::Ready));

        // The granted object is swapped behind the app's back with NO
        // observation in between: the live probe's object id (btime
        // included) no longer matches the grant, which is revoked on the
        // spot — an unobserved recreate is still a different object.
        std::fs::remove_file(&file).unwrap();
        std::fs::write(&file, "v2-replaced").unwrap();
        let status = app.view_reading_latest(task, &FsBackend);
        assert_eq!(status, Some(ReadStatus::Unauthorized));
        let entry = &app.tasks[task].files.entries()[0];
        assert_eq!(entry.access(app.tasks[task].files.root().unwrap()), Access::External);
        std::fs::remove_dir_all(&root).unwrap();
        std::fs::remove_dir_all(&outside).unwrap();
    }

    #[test]
    fn aux_reports_cannot_push_the_total_over_budget() {
        let root = tempdir("aux-cap");
        std::fs::write(root.join("doc.md"), "hi\n").unwrap();
        let (mut app, task) = app_with_file(&root, "doc.md");
        app.read_budget = SnapshotBudget {
            max_snapshots: 8,
            max_bytes: 1024 * 1024,
        };
        app.open_reading(task, &root.join("doc.md"), ReadIntent::Explicit, &FsBackend);
        let path = app.reading(task).unwrap().path.clone();

        // Over the remaining budget: refused, nothing counted.
        assert!(app.set_reading_aux(&path, 2 * 1024 * 1024).is_err());
        assert_eq!(app.reading(task).unwrap().aux_bytes, 0);
        // aux_fits agrees before decode.
        assert!(!app.aux_fits(&path, 2 * 1024 * 1024));
        assert!(app.aux_fits(&path, 512 * 1024));

        // Within budget: counted.
        app.set_reading_aux(&path, 512 * 1024).unwrap();
        assert_eq!(app.reading(task).unwrap().aux_bytes, 512 * 1024);
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn a_different_path_over_budget_keeps_the_current_reading() {
        let root = tempdir("keep-old");
        std::fs::write(root.join("a.txt"), "small-a").unwrap();
        std::fs::write(root.join("b.txt"), "b".repeat(4096)).unwrap();
        let (mut app, task) = app_with_file(&root, "a.txt");
        app.tasks[task].files.report(
            &root,
            &FileTouch {
                path: "b.txt".into(),
                action: FileAction::Write,
            },
        );
        app.open_reading(task, &root.join("a.txt"), ReadIntent::Explicit, &FsBackend);
        let a_path = app.reading(task).unwrap().path.clone();

        // Budget fits a.txt but not b.txt — and nothing else can be
        // evicted (same task is protected), so the open must keep a.txt.
        app.read_budget = SnapshotBudget {
            max_snapshots: 8,
            max_bytes: 2048,
        };
        let status = app.open_reading(task, &root.join("b.txt"), ReadIntent::Explicit, &FsBackend);
        assert_eq!(status, Some(ReadStatus::OverBudget));
        let reading = app.reading(task).unwrap();
        assert_eq!(reading.path, a_path, "the old reading stays, not a blank");
        assert!(reading.snapshot.is_some());
        assert!(reading.detail.as_deref().unwrap_or_default().contains("budget"));
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn pinned_snapshots_evict_only_as_a_last_resort() {
        let root = tempdir("pinned-evict");
        std::fs::write(root.join("a.txt"), "aaa").unwrap();
        std::fs::write(root.join("b.txt"), "bbb");
        let (mut app, tasks) = {
            let mut app = App::new();
            app.workspaces.push(crate::model::Workspace {
                id: "w".into(),
                name: "w".into(),
                root: root.display().to_string(),
                created_at: 0,
                updated_at: 0,
                state: crate::model::WorkspaceState::Kept,
            });
            let a = app.begin_task("a").unwrap();
            app.tasks[a].workspace_id = Some("w".into());
            let b = app.begin_task("b").unwrap();
            app.tasks[b].workspace_id = Some("w".into());
            for task in [a, b] {
                for name in ["a.txt", "b.txt"] {
                    app.tasks[task].files.report(
                        &root,
                        &FileTouch {
                            path: name.into(),
                            action: FileAction::Write,
                        },
                    );
                }
            }
            (app, vec![a, b])
        };
        let [a, b] = [tasks[0], tasks[1]];
        app.read_budget = SnapshotBudget {
            max_snapshots: 1,
            max_bytes: 1024 * 1024,
        };

        app.open_task(a);
        app.open_reading(a, &root.join("a.txt"), ReadIntent::Explicit, &FsBackend);
        app.set_reading_pinned(a, true);

        // b's read cannot fit beside a's pinned snapshot; with only the
        // pin left evictable, it is released — with the reason saying so —
        // rather than deadlocking the budget.
        app.open_task(b);
        app.open_reading(b, &root.join("b.txt"), ReadIntent::Explicit, &FsBackend);
        let evicted = app.reading(a).unwrap();
        assert_eq!(evicted.status, ReadStatus::Released);
        assert!(evicted.detail.as_deref().unwrap_or_default().contains("pinned"));
        assert!(app.reading(b).unwrap().snapshot.is_some());
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn switching_tasks_counts_as_viewing_the_reading() {
        let root = tempdir("viewed");
        std::fs::write(root.join("a.txt"), "aaa").unwrap();
        std::fs::write(root.join("b.txt"), "bbb").unwrap();
        let mut app = App::new();
        app.workspaces.push(crate::model::Workspace {
            id: "w".into(),
            name: "w".into(),
            root: root.display().to_string(),
            created_at: 0,
            updated_at: 0,
            state: crate::model::WorkspaceState::Kept,
        });
        let a = app.begin_task("a").unwrap();
        app.tasks[a].workspace_id = Some("w".into());
        let b = app.begin_task("b").unwrap();
        app.tasks[b].workspace_id = Some("w".into());
        for task in [a, b] {
            for name in ["a.txt", "b.txt"] {
                app.tasks[task].files.report(
                    &root,
                    &FileTouch {
                        path: name.into(),
                        action: FileAction::Write,
                    },
                );
            }
        }
        app.open_task(a);
        app.open_reading(a, &root.join("a.txt"), ReadIntent::Explicit, &FsBackend);
        let viewed_at_open = app.reading(a).unwrap().last_viewed;
        app.open_task(b);
        app.open_task(a);
        assert!(app.reading(a).unwrap().last_viewed > viewed_at_open);
        std::fs::remove_dir_all(&root).unwrap();
    }

    /// Review fix 3: an Artifact event is a file report, not a preview
    /// replacement — writing ANOTHER file keeps the Read preview, the
    /// panel state and the snapshot exactly as they were. Only a write
    /// to the file being read earns a `pending_update` hint.
    #[test]
    fn an_artifact_for_another_file_keeps_preview_panel_and_snapshot() {
        let root = tempdir("artifact-keep");
        std::fs::write(root.join("notes.md"), "# notes\n").unwrap();
        std::fs::write(root.join("out.rs"), "fn main() {}\n").unwrap();
        let (mut app, task) = app_with_file(&root, "notes.md");
        app.tasks[task].files.report(
            &root,
            &FileTouch {
                path: "out.rs".into(),
                action: FileAction::Write,
            },
        );
        app.open_reading(task, &root.join("notes.md"), ReadIntent::Explicit, &FsBackend);
        let bytes = app
            .reading(task)
            .unwrap()
            .snapshot
            .as_ref()
            .unwrap()
            .bytes
            .clone();

        app.tool_preview = Some(crate::model::Artifact {
            name: "notes.md".into(),
            code: "preview".into(),
        });
        app.tool_preview_task = Some(task);
        app.detail_visible = false;

        app.apply_agent_event(
            task,
            crate::AgentEvent::Artifact {
                artifact: crate::model::Artifact {
                    name: "out.rs".into(),
                    code: "fn main() {}".into(),
                },
            },
        );
        assert!(app.tool_preview.is_some());
        assert_eq!(app.tool_preview_task, Some(task));
        assert!(!app.detail_visible, "artifact must not pop the panel");
        let reading = app.reading(task).unwrap();
        assert_eq!(reading.status, ReadStatus::Ready);
        assert_eq!(reading.snapshot.as_ref().unwrap().bytes, bytes);
        assert!(!reading.pending_update);

        // A write to the file being read surfaces ONLY as pending_update —
        // the stored snapshot is untouched until 「查看新版」.
        std::fs::write(root.join("notes.md"), "# notes v2\n").unwrap();
        app.apply_agent_event(
            task,
            crate::AgentEvent::FileReport {
                touches: vec![FileTouch {
                    path: "notes.md".into(),
                    action: FileAction::Write,
                }],
            },
        );
        let reading = app.reading(task).unwrap();
        assert!(reading.pending_update);
        assert_eq!(reading.snapshot.as_ref().unwrap().bytes, bytes);
        std::fs::remove_dir_all(&root).unwrap();
    }

    /// Review fix 4: a failed reload that keeps the old snapshot clones
    /// the whole Reading — `aux_bytes` (the decoded-image cache) stays
    /// counted instead of silently dropping out of the budget.
    #[test]
    fn a_failed_reload_keeps_aux_bytes_counted() {
        let root = tempdir("aux-keep");
        std::fs::write(root.join("doc.txt"), "body").unwrap();
        let (mut app, task) = app_with_file(&root, "doc.txt");
        app.open_reading(task, &root.join("doc.txt"), ReadIntent::Explicit, &FsBackend);
        let path = app.reading(task).unwrap().path.clone();
        app.set_reading_aux(&path, 20 * 1024 * 1024).unwrap();

        std::fs::remove_file(root.join("doc.txt")).unwrap();
        let status = app.view_reading_latest(task, &FsBackend);
        assert_eq!(status, Some(ReadStatus::Missing));
        let reading = app.reading(task).unwrap();
        assert!(reading.snapshot.is_some(), "old bytes stay on screen");
        assert_eq!(
            reading.aux_bytes, 20 * 1024 * 1024,
            "the decoded cache must stay counted through the failure"
        );
        let (_, used) = app.budget_used();
        assert!(used >= 20 * 1024 * 1024);
        std::fs::remove_dir_all(&root).unwrap();
    }

    /// Review fix 3 (round 3): aux reports for a path no reading owns
    /// are refused conservatively — `aux_fits` answers against the whole
    /// budget and `set_reading_aux` errors so the UI releases decoded
    /// widgets — while another task's counted aux stays charged.
    #[test]
    fn unmatched_aux_paths_are_refused_conservatively() {
        let root = tempdir("aux-unmatched");
        std::fs::write(root.join("a.txt"), "a").unwrap();
        std::fs::write(root.join("b.txt"), "b").unwrap();
        let (mut app, task) = app_with_file(&root, "a.txt");
        // A second task holds a reading with a large aux charge.
        let other = app.begin_task("other").unwrap();
        app.tasks[other].workspace_id = Some("w".into());
        app.tasks[other].files.report(
            &root,
            &FileTouch {
                path: "b.txt".into(),
                action: FileAction::Write,
            },
        );
        app.read_budget = SnapshotBudget {
            max_snapshots: 8,
            max_bytes: 24 * 1024 * 1024,
        };
        app.open_reading(task, &root.join("a.txt"), ReadIntent::Explicit, &FsBackend);
        app.open_reading(other, &root.join("b.txt"), ReadIntent::Explicit, &FsBackend);
        app.set_reading_aux(&app.reading(other).unwrap().path.clone(), 20 * 1024 * 1024).unwrap();

        // No reading owns this path: small reports still fit the whole
        // budget, big ones do not — and the write path always refuses.
        let stray = root.join("ghost.png");
        assert!(app.aux_fits(&stray, 1024));
        assert!(!app.aux_fits(&stray, 8 * 1024 * 1024));
        assert!(app.set_reading_aux(&stray, 1024).is_err());

        // The other task's aux is still counted toward the budget.
        let (_, used) = app.budget_used();
        assert!(used >= 20 * 1024 * 1024, "used was {used}");
        assert_eq!(app.reading(other).unwrap().aux_bytes, 20 * 1024 * 1024);
        std::fs::remove_dir_all(&root).unwrap();
    }

    /// Review fix 4 (round 3): a reload refused because the file was
    /// REPLACED says so — "outside the workspace" is reserved for files
    /// that were never authorized.
    #[test]
    fn a_replaced_file_reports_replacement_not_missing_grant() {
        let root = tempdir("replaced-detail");
        let outside = tempdir("replaced-detail-out");
        let file = outside.join("ext.txt");
        std::fs::write(&file, "v1").unwrap();
        let (mut app, task) = app_with_file(&root, "a.txt");
        std::fs::write(root.join("a.txt"), "a").unwrap();
        app.tasks[task].files.report(
            &root,
            &FileTouch {
                path: file.display().to_string(),
                action: FileAction::Write,
            },
        );
        assert!(app.grant_artifact_file(task, &file));
        app.open_reading(task, &file, ReadIntent::Explicit, &FsBackend);

        // Observed delete + recreate: Replaced, grant revoked.
        std::fs::remove_file(&file).unwrap();
        app.refresh_artifact_files(task);
        std::fs::write(&file, "v2").unwrap();
        app.refresh_artifact_files(task);

        let status = app.view_reading_latest(task, &FsBackend);
        assert_eq!(status, Some(ReadStatus::Unauthorized));
        let detail = app.reading(task).unwrap().detail.clone().unwrap_or_default();
        assert!(detail.contains("replaced"), "detail was: {detail}");
        assert!(!detail.contains("outside the workspace"), "detail was: {detail}");
        std::fs::remove_dir_all(&root).unwrap();
        std::fs::remove_dir_all(&outside).unwrap();
    }

    /// Review fix 5: a load that cannot fit even after evicting every
    /// other snapshot is refused WITHOUT evicting — doomed loads must
    /// not destroy readings they can never replace.
    #[test]
    fn an_impossible_load_evicts_nothing() {
        let root = tempdir("doomed");
        std::fs::write(root.join("a.txt"), "a".repeat(1024)).unwrap();
        std::fs::write(root.join("b.txt"), "b".repeat(1024)).unwrap();
        std::fs::write(root.join("big.txt"), "x".repeat(4096)).unwrap();
        let mut app = App::new();
        app.workspaces.push(crate::model::Workspace {
            id: "w".into(),
            name: "w".into(),
            root: root.display().to_string(),
            created_at: 0,
            updated_at: 0,
            state: crate::model::WorkspaceState::Kept,
        });
        let mut tasks = Vec::new();
        for _ in 0..3 {
            let task = app.begin_task("t").unwrap();
            app.tasks[task].workspace_id = Some("w".into());
            tasks.push(task);
        }
        app.read_budget = SnapshotBudget {
            max_snapshots: 8,
            max_bytes: 2048,
        };
        app.open_reading(tasks[0], &root.join("a.txt"), ReadIntent::Explicit, &FsBackend);
        app.open_reading(tasks[1], &root.join("b.txt"), ReadIntent::Explicit, &FsBackend);

        // 4 KiB can never fit a 2048-byte budget: refused, and BOTH held
        // snapshots survive untouched.
        let status =
            app.open_reading(tasks[2], &root.join("big.txt"), ReadIntent::Explicit, &FsBackend);
        assert_eq!(status, Some(ReadStatus::OverBudget));
        for task in [tasks[0], tasks[1]] {
            let reading = app.reading(task).unwrap();
            assert_eq!(reading.status, ReadStatus::Ready);
            assert!(reading.snapshot.is_some(), "evicted by a doomed load");
        }
        std::fs::remove_dir_all(&root).unwrap();
    }

    /// A document the host rasterizes: plain page dictionaries, one page.
    fn pdf_bytes(pages: usize) -> Vec<u8> {
        let mut out = b"%PDF-1.4\n".to_vec();
        for page in 0..pages {
            out.extend_from_slice(
                format!(
                    "{} 0 obj\n<< /Type /Page /MediaBox [0 0 200 100] >>\nendobj\n",
                    page + 3
                )
                .as_bytes(),
            );
        }
        out
    }

    /// A PDF is opened as a document the panel renders, not as text: the
    /// snapshot carries the parsed document and nothing quotable, so a
    /// selection can never quote bytes that are not on screen.
    #[test]
    fn a_pdf_opens_as_a_document_without_selectable_text() {
        let root = tempdir("pdf");
        std::fs::write(root.join("doc.pdf"), pdf_bytes(1)).unwrap();
        let (mut app, task) = app_with_file(&root, "doc.pdf");

        let status = app.open_reading(
            task,
            &root.join("doc.pdf"),
            ReadIntent::Explicit,
            &FsBackend,
        );
        assert_eq!(status, Some(ReadStatus::Ready));
        let reading = app.reading(task).expect("the document is open");
        let snapshot = reading.snapshot.as_ref().expect("a rendered snapshot");
        let document = snapshot.pdf.as_ref().expect("a PDF snapshot keeps its document");
        assert_eq!(document.pages(), 1);
        assert!(snapshot.image.is_none());
        assert!(snapshot.text().is_none(), "a rasterized page has no text");
        assert!(!reading.quotable());
        assert!(app
            .quote_reading(
                task,
                QuoteRange {
                    start_line: 0,
                    start_col: 0,
                    end_line: 0,
                    end_col: 0,
                },
            )
            .is_none());
        std::fs::remove_dir_all(&root).unwrap();
    }

    /// A PDF cut by the read cap is never rendered: a partial document would
    /// show pages that are not the file's, so the reading refuses with words.
    #[test]
    fn a_pdf_the_read_cap_cut_is_refused_with_a_reason() {
        let root = tempdir("pdf-cut");
        let mut bytes = pdf_bytes(2);
        bytes.resize(600 * 1024, b'\n');
        std::fs::write(root.join("big.pdf"), &bytes).unwrap();
        let (mut app, task) = app_with_file(&root, "big.pdf");

        let status = app.open_reading(
            task,
            &root.join("big.pdf"),
            ReadIntent::AgentPreview,
            &FsBackend,
        );
        assert_eq!(status, Some(ReadStatus::Truncated));
        let reading = app.reading(task).expect("a reading exists");
        assert!(reading.snapshot.is_none(), "a partial PDF is never rendered");
        assert!(reading
            .detail
            .as_deref()
            .is_some_and(|detail| detail.contains("PDF")));
        std::fs::remove_dir_all(&root).unwrap();
    }

    /// A text file that merely mentions the header is text. Routing it into
    /// the renderer would show a page that never renders and hide the content
    /// for good.
    #[test]
    fn a_text_file_that_mentions_the_header_stays_text() {
        let root = tempdir("pdf-mention");
        let mut text = b"Notes on the %PDF- header, and what follows it.\n".to_vec();
        text.extend_from_slice(&vec![b'a'; 2048]);
        std::fs::write(root.join("notes.txt"), &text).unwrap();
        // The same bytes under a `.pdf` name are not a document either: the
        // header is not at offset 0.
        std::fs::write(root.join("renamed.pdf"), &text).unwrap();

        for name in ["notes.txt", "renamed.pdf"] {
            let (mut app, task) = app_with_file(&root, name);
            let path = root.join(name);
            let status = app.open_reading(task, &path, ReadIntent::Explicit, &FsBackend);
            assert_eq!(status, Some(ReadStatus::Ready), "{name}");
            let reading = app.reading(task).expect("the file is open");
            let snapshot = reading.snapshot.as_ref().expect("a text snapshot");
            assert!(snapshot.pdf.is_none(), "{name} must not reach the renderer");
            assert!(snapshot.text().is_some(), "{name} shows its text");
        }
        std::fs::remove_dir_all(&root).unwrap();
    }

    /// A `.pdf` whose bytes describe no page and read as text is shown as
    /// text: a document preview of it would be a blank page, forever.
    #[test]
    fn a_pdf_path_whose_bytes_are_text_falls_back_to_text() {
        let root = tempdir("pdf-text");
        std::fs::write(
            root.join("fake.pdf"),
            b"%PDF-1.4\nthis file only says it is a document\n",
        )
        .unwrap();
        let (mut app, task) = app_with_file(&root, "fake.pdf");

        let status = app.open_reading(
            task,
            &root.join("fake.pdf"),
            ReadIntent::Explicit,
            &FsBackend,
        );
        assert_eq!(status, Some(ReadStatus::Ready));
        let reading = app.reading(task).expect("the file is open");
        let snapshot = reading.snapshot.as_ref().expect("a snapshot");
        assert!(snapshot.pdf.is_none(), "no page the renderer could draw");
        assert!(snapshot.text().is_some(), "the text is on screen");
        std::fs::remove_dir_all(&root).unwrap();
    }

    /// A `.pdf` that is neither a document nor text is refused with a reason
    /// that says what it is not.
    #[test]
    fn a_pdf_path_with_unusable_content_is_refused_with_a_reason() {
        let root = tempdir("pdf-invalid");
        std::fs::write(root.join("broken.pdf"), [0xffu8, 0xfe, 0x00, 0x01]).unwrap();
        let (mut app, task) = app_with_file(&root, "broken.pdf");

        let status = app.open_reading(
            task,
            &root.join("broken.pdf"),
            ReadIntent::Explicit,
            &FsBackend,
        );
        assert_eq!(status, Some(ReadStatus::Unreadable));
        let reading = app.reading(task).expect("a reading exists");
        assert!(reading.snapshot.is_none());
        assert!(reading
            .detail
            .as_deref()
            .is_some_and(|detail| detail.contains("PDF")));
        std::fs::remove_dir_all(&root).unwrap();
    }
    /// V3 format extension: a DOCX read becomes a document preview, and its
    /// bytes are never offered as selectable text.
    #[test]
    fn a_docx_read_becomes_a_document_snapshot_rather_than_text() {
        let root = tempdir("docx");
        let archive = crate::office::fixture::document(
            "<w:p><w:r><w:t>Report</w:t></w:r></w:p>",
        );
        std::fs::write(root.join("report.docx"), &archive).unwrap();
        let (mut app, task) = app_with_file(&root, "report.docx");

        let status = app.open_reading(
            task,
            &root.join("report.docx"),
            ReadIntent::Explicit,
            &FsBackend,
        );
        assert_eq!(status, Some(ReadStatus::Ready));
        let reading = app.reading(task).expect("a reading exists");
        let snapshot = reading.snapshot.as_ref().expect("a snapshot exists");
        let document = snapshot.office.as_ref().expect("a document preview");
        assert!(document.is_ready(), "{:?}", document.status());
        assert_eq!(document.text(), "Report\n");
        assert!(snapshot.text().is_none(), "container bytes are not text");
        std::fs::remove_dir_all(&root).unwrap();
    }

    /// A container cut by the read cap is refused with words: half a ZIP is
    /// not a document, and inventing the rest would show content the file
    /// never held.
    #[test]
    fn a_docx_the_read_cap_cut_is_refused_with_a_reason() {
        let root = tempdir("docx-cut");
        let body = crate::office::fixture::body_xml("<w:p><w:r><w:t>hi</w:t></w:r></w:p>");
        let padding = vec![0u8; 600 * 1024];
        let archive = crate::office::fixture::zip(&[
            crate::office::fixture::stored("word/document.xml", &body),
            crate::office::fixture::stored("padding.bin", &padding),
        ]);
        std::fs::write(root.join("big.docx"), &archive).unwrap();
        let (mut app, task) = app_with_file(&root, "big.docx");

        let status = app.open_reading(
            task,
            &root.join("big.docx"),
            ReadIntent::AgentPreview,
            &FsBackend,
        );
        assert_eq!(status, Some(ReadStatus::Truncated));
        let reading = app.reading(task).expect("a reading exists");
        assert!(reading.snapshot.is_none(), "a partial container is never parsed");
        assert!(reading.detail.is_some());
        std::fs::remove_dir_all(&root).unwrap();
    }

    /// V3 format extension: an HTML read becomes a static preview that says
    /// what it refused to run.
    #[test]
    fn an_html_read_becomes_a_static_preview_that_lists_what_it_dropped() {
        let root = tempdir("html");
        std::fs::write(
            root.join("page.html"),
            "<h1>Report</h1><script>alert(1)</script><img src=\"https://example.com/a.png\" alt=\"chart\">",
        )
        .unwrap();
        let (mut app, task) = app_with_file(&root, "page.html");

        let status = app.open_reading(
            task,
            &root.join("page.html"),
            ReadIntent::Explicit,
            &FsBackend,
        );
        assert_eq!(status, Some(ReadStatus::Ready));
        let reading = app.reading(task).expect("a reading exists");
        let snapshot = reading.snapshot.as_ref().expect("a snapshot exists");
        let preview = snapshot.web.as_ref().expect("a markup preview");
        assert!(preview.is_ready(), "{:?}", preview.status());
        assert!(preview.text().contains("Report"));
        assert!(!preview.text().contains("alert"));
        assert!(preview
            .dropped()
            .iter()
            .any(|item| matches!(item, crate::web::Dropped::Script { .. })));
        assert!(preview
            .dropped()
            .iter()
            .any(|item| matches!(item, crate::web::Dropped::Resource { .. })));
        assert!(snapshot.text().is_none(), "markup source is not the preview");
        std::fs::remove_dir_all(&root).unwrap();
    }

    /// A file merely named `.html` is text. Routing it into the markup
    /// preview would show an empty page and hide the content for good.
    #[test]
    fn a_file_named_html_that_is_not_markup_stays_text() {
        let root = tempdir("html-plain");
        std::fs::write(root.join("notes.html"), "just some notes\n").unwrap();
        let (mut app, task) = app_with_file(&root, "notes.html");

        let status = app.open_reading(
            task,
            &root.join("notes.html"),
            ReadIntent::Explicit,
            &FsBackend,
        );
        assert_eq!(status, Some(ReadStatus::Ready));
        let reading = app.reading(task).expect("a reading exists");
        let snapshot = reading.snapshot.as_ref().expect("a snapshot exists");
        assert!(snapshot.web.is_none());
        assert_eq!(snapshot.text(), Some("just some notes\n"));
        std::fs::remove_dir_all(&root).unwrap();
    }
}
