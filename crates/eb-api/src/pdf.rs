//! Artifact V2: PDF preview model.
//!
//! Everything here is pure byte inspection plus a state machine — no decoder,
//! no GTK, no IO. The host rasterizes a page through the platform's own PDF
//! engine and asks this module *which* page, at *what* size, and *whether the
//! request is allowed at all*. Keeping the policy here is what makes 翻页 /
//! 缩放 / 页码跳转 and the over-limit refusals testable without a display.
//!
//! Two rules shape the module:
//!
//! - **A request outside the document is refused, never clamped.** 「下一页」
//!   past the last page, a page number the document does not have, a zoom
//!   past the bounds and a render larger than the pixel cap all come back as
//!   reasons the panel shows verbatim.
//! - **A document the bytes cannot describe is not invented.** Page count
//!   and page boxes are read from the document's own page dictionaries; when
//!   they live in compressed object streams the count is reported as unknown
//!   and 页码跳转 refuses with that reason instead of guessing a range.

/// The header every PDF starts with (the version follows it).
const PDF_MAGIC: &[u8] = b"%PDF-";

/// Whether the bytes open with the PDF header at offset 0.
///
/// A header anywhere else in the file is not enough: text legitimately
/// contains the literal `%PDF-` — a log line, a quoted mail body, a document
/// about PDFs — and routing those into the renderer would hide the text for
/// good behind a page that never renders.
pub fn has_pdf_magic(bytes: &[u8]) -> bool {
    bytes.starts_with(PDF_MAGIC)
}

/// Whether `path` claims to be a PDF by extension.
pub fn is_pdf_path(path: &std::path::Path) -> bool {
    path.extension()
        .and_then(|extension| extension.to_str())
        .is_some_and(|extension| extension.eq_ignore_ascii_case("pdf"))
}

/// Whether a read of `path` holding `bytes` is previewed as a PDF.
///
/// Both halves are required, because either alone hides content: an
/// extension alone turns a renamed text file into a blank page, a header
/// alone turns every file that merely mentions `%PDF-` into one.
pub fn routes_to_pdf(path: &std::path::Path, bytes: &[u8]) -> bool {
    is_pdf_path(path) && has_pdf_magic(bytes)
}

/// Hard limits for one preview. They bound the work a single document can
/// cost; anything past a limit is refused with a reason.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct PdfLimits {
    /// Bytes a document may hold before it is refused outright.
    pub max_bytes: usize,
    /// Pages a document may have before paging is refused.
    pub max_pages: usize,
    /// Pixels (width × height) one rendered page may occupy.
    pub max_page_pixels: u64,
}

impl Default for PdfLimits {
    fn default() -> Self {
        PdfLimits {
            max_bytes: 32 * 1024 * 1024,
            max_pages: 2_000,
            max_page_pixels: 16_000_000,
        }
    }
}

/// Why a preview is not simply ready. Every variant has words — the panel
/// never shows a blank for a document it cannot render.
#[derive(Clone, PartialEq, Eq, Debug)]
pub enum PdfStatus {
    /// The document parsed within the limits.
    Ready,
    /// The snapshot was cut by the read cap: the tail was never read, so the
    /// document cannot be trusted to render.
    Truncated,
    /// Past a limit; the reason says which.
    OverLimit(String),
    /// Not a PDF, or unreadable.
    Invalid(String),
}

/// A page box in PDF points (1/72 inch).
#[derive(Clone, Copy, PartialEq, Debug)]
pub struct PageBox {
    pub width_pt: f64,
    pub height_pt: f64,
}

impl PageBox {
    /// US Letter — what a renderer assumes when the document declares no box.
    pub const LETTER: PageBox = PageBox {
        width_pt: 612.0,
        height_pt: 792.0,
    };
}

/// A parsed PDF document: how many pages it has and how big they are.
#[derive(Clone, Debug)]
pub struct PdfDocument {
    status: PdfStatus,
    /// `0` when the bytes do not say (page objects inside compressed object
    /// streams). The renderer may report the authoritative count later.
    pages: usize,
    boxes: Vec<PageBox>,
}

impl PdfDocument {
    /// Inspect `bytes`. `truncated` says the snapshot was cut by the read
    /// cap: a partial PDF is never rendered, only reported.
    pub fn parse(bytes: &[u8], truncated: bool, limits: &PdfLimits) -> PdfDocument {
        if truncated {
            return PdfDocument {
                status: PdfStatus::Truncated,
                pages: 0,
                boxes: Vec::new(),
            };
        }
        if !has_pdf_magic(bytes) {
            return PdfDocument {
                status: PdfStatus::Invalid("不是 PDF 文档".to_string()),
                pages: 0,
                boxes: Vec::new(),
            };
        }
        if bytes.len() > limits.max_bytes {
            return PdfDocument {
                status: PdfStatus::OverLimit(format!(
                    "PDF 超过 {} MiB 的预览上限，未加载",
                    limits.max_bytes / (1024 * 1024)
                )),
                pages: 0,
                boxes: Vec::new(),
            };
        }
        let pages = count_page_objects(bytes);
        if pages > limits.max_pages {
            return PdfDocument {
                status: PdfStatus::OverLimit(format!(
                    "页数超过 {}，超出预览上限",
                    limits.max_pages
                )),
                pages,
                boxes: Vec::new(),
            };
        }
        PdfDocument {
            status: PdfStatus::Ready,
            pages,
            boxes: media_boxes(bytes, pages),
        }
    }

    pub fn status(&self) -> &PdfStatus {
        &self.status
    }

    /// Page count, or `0` when the bytes do not say.
    pub fn pages(&self) -> usize {
        self.pages
    }

    /// The box of a 1-based page. Falls back to the first box in the document
    /// (most documents use one size) and then to US Letter.
    pub fn page_box(&self, page: usize) -> PageBox {
        self.boxes
            .get(page.saturating_sub(1))
            .or_else(|| self.boxes.first())
            .copied()
            .unwrap_or(PageBox::LETTER)
    }
}

/// Page dictionaries the document holds in plain sight: `/Type` followed by
/// `/Page` — never `/Pages`, which is the tree node that holds them.
///
/// Documents that keep their objects in compressed object streams show
/// nothing here, which is why the count may come back `0`: an unknown count
/// is reported as unknown, never guessed.
fn count_page_objects(bytes: &[u8]) -> usize {
    let needle = b"/Type";
    let mut count = 0;
    let mut index = 0;
    while let Some(found) = find(&bytes[index..], needle) {
        let mut cursor = index + found + needle.len();
        while matches!(bytes.get(cursor), Some(b' ' | b'\t' | b'\r' | b'\n')) {
            cursor += 1;
        }
        if bytes[cursor..].starts_with(b"/Page") {
            let after = cursor + b"/Page".len();
            if !matches!(bytes.get(after), Some(b's' | b'S')) {
                count += 1;
            }
        }
        index += found + needle.len();
    }
    count
}

/// `/MediaBox [ llx lly urx ury ]` rectangles, in document order. Only as
/// many as the document has pages are kept; a document that declares no box
/// leaves the list empty and the caller falls back to US Letter.
fn media_boxes(bytes: &[u8], pages: usize) -> Vec<PageBox> {
    let mut out = Vec::new();
    if pages == 0 {
        return out;
    }
    let needle = b"/MediaBox";
    let mut index = 0;
    while let Some(found) = find(&bytes[index..], needle) {
        let mut cursor = index + found + needle.len();
        while matches!(bytes.get(cursor), Some(b' ' | b'\t' | b'\r' | b'\n')) {
            cursor += 1;
        }
        if bytes.get(cursor) != Some(&b'[') {
            index += found + needle.len();
            continue;
        }
        cursor += 1;
        let window = &bytes[cursor..bytes.len().min(cursor + 128)];
        let Some(end) = window.iter().position(|byte| *byte == b']') else {
            break;
        };
        let numbers: Vec<f64> = bytes[cursor..cursor + end]
            .split(|byte| matches!(byte, b' ' | b'\t' | b'\r' | b'\n' | b','))
            .filter(|part| !part.is_empty())
            .filter_map(|part| std::str::from_utf8(part).ok()?.parse().ok())
            .collect();
        if numbers.len() == 4 {
            let width = (numbers[2] - numbers[0]).abs();
            let height = (numbers[3] - numbers[1]).abs();
            if width > 0.0 && height > 0.0 {
                out.push(PageBox {
                    width_pt: width,
                    height_pt: height,
                });
            }
        }
        if out.len() >= pages {
            break;
        }
        index = cursor + end;
    }
    out
}

fn find(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    if needle.is_empty() || haystack.len() < needle.len() {
        return None;
    }
    haystack
        .windows(needle.len())
        .position(|window| window == needle)
}

/// Zoom bounds and step, in percent of the page's natural size.
pub const ZOOM_MIN: u32 = 50;
pub const ZOOM_MAX: u32 = 400;
pub const ZOOM_STEP: u32 = 25;
pub const ZOOM_DEFAULT: u32 = 100;

/// Which page is on screen and at what zoom.
///
/// The view owns no pixels: the host asks it for the page and the render
/// size, then rasterizes. Every transition that leaves the document comes
/// back as a refusal the panel shows next to the control.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PdfView {
    page: usize,
    /// `0` when the page count is unknown.
    pages: usize,
    zoom: u32,
}

impl PdfView {
    pub fn new(pages: usize) -> PdfView {
        PdfView {
            page: 1,
            pages,
            zoom: ZOOM_DEFAULT,
        }
    }

    pub fn page(&self) -> usize {
        self.page
    }

    /// Page count, or `0` when unknown.
    pub fn pages(&self) -> usize {
        self.pages
    }

    pub fn zoom(&self) -> u32 {
        self.zoom
    }

    /// Adopt the count the renderer reported. An unknown count becomes
    /// known; a known count is never lowered, because the bytes may simply
    /// not mention the pages the renderer found.
    pub fn set_pages(&mut self, pages: usize) {
        if pages > self.pages {
            self.pages = pages;
        }
    }

    /// 「下一页」. Refuses on the last page rather than wrapping.
    pub fn next(&mut self) -> Result<usize, String> {
        if self.pages > 0 && self.page >= self.pages {
            return Err(format!("已经是最后一页（共 {} 页）", self.pages));
        }
        self.page += 1;
        Ok(self.page)
    }

    /// 「上一页」. Refuses on the first page rather than wrapping.
    pub fn prev(&mut self) -> Result<usize, String> {
        if self.page <= 1 {
            return Err("已经是第一页".to_string());
        }
        self.page -= 1;
        Ok(self.page)
    }

    /// 「页码跳转」. Needs a known page count: a number outside the document
    /// is refused, never clamped to the nearest page.
    pub fn goto(&mut self, page: usize) -> Result<usize, String> {
        if self.pages == 0 {
            return Err("无法解析页数，页码跳转不可用".to_string());
        }
        if page == 0 || page > self.pages {
            return Err(format!("页码超出范围：1–{}", self.pages));
        }
        self.page = page;
        Ok(self.page)
    }

    pub fn zoom_in(&mut self) -> Result<u32, String> {
        if self.zoom + ZOOM_STEP > ZOOM_MAX {
            return Err(format!("缩放已达上限 {ZOOM_MAX}%"));
        }
        self.zoom += ZOOM_STEP;
        Ok(self.zoom)
    }

    pub fn zoom_out(&mut self) -> Result<u32, String> {
        if self.zoom < ZOOM_MIN + ZOOM_STEP {
            return Err(format!("缩放已达下限 {ZOOM_MIN}%"));
        }
        self.zoom -= ZOOM_STEP;
        Ok(self.zoom)
    }

    pub fn zoom_reset(&mut self) -> u32 {
        self.zoom = ZOOM_DEFAULT;
        self.zoom
    }

    /// The pixel size the current page renders at. Refuses a page that would
    /// exceed [`PdfLimits::max_page_pixels`] instead of rendering a bitmap
    /// the panel cannot hold.
    pub fn render_size(&self, page_box: PageBox, limits: &PdfLimits) -> Result<(u32, u32), String> {
        let scale = (self.zoom as f64 / 100.0) * (96.0 / 72.0);
        let width = (page_box.width_pt * scale).round().max(1.0);
        let height = (page_box.height_pt * scale).round().max(1.0);
        let pixels = width * height;
        if pixels > limits.max_page_pixels as f64 {
            return Err(format!(
                "该缩放下页面为 {}×{} 像素，超过 {} 像素的渲染上限",
                width as u64,
                height as u64,
                limits.max_page_pixels
            ));
        }
        Ok((width as u32, height as u32))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn limits() -> PdfLimits {
        PdfLimits::default()
    }

    /// A minimal, uncompressed PDF with `pages` page dictionaries.
    fn document(pages: usize) -> Vec<u8> {
        let mut out = b"%PDF-1.7\n".to_vec();
        for index in 0..pages {
            out.extend_from_slice(
                format!(
                    "{} 0 obj\n<< /Type /Page /MediaBox [0 0 612 792] /Parent 1 0 R >>\nendobj\n",
                    index + 2
                )
                .as_bytes(),
            );
        }
        out.extend_from_slice(b"1 0 obj\n<< /Type /Pages /Count 1 >>\nendobj\n%%EOF\n");
        out
    }

    #[test]
    fn the_header_must_open_the_bytes() {
        assert!(has_pdf_magic(b"%PDF-1.7\n..."));
        assert!(
            !has_pdf_magic(b"junk\n%PDF-1.4\n"),
            "a header somewhere inside the file is not a header"
        );
        assert!(!has_pdf_magic(b"not a pdf at all"));
        assert!(!has_pdf_magic(&[]));
    }

    #[test]
    fn routing_needs_both_the_extension_and_the_header() {
        let pdf = b"%PDF-1.7\n".to_vec();
        assert!(routes_to_pdf(std::path::Path::new("a/b.pdf"), &pdf));
        assert!(routes_to_pdf(std::path::Path::new("a/b.PDF"), &pdf));
        assert!(
            !routes_to_pdf(std::path::Path::new("notes.txt"), &pdf),
            "an extension is not a document"
        );
        assert!(
            !routes_to_pdf(
                std::path::Path::new("notes.txt"),
                b"see %PDF-1.4 for details"
            ),
            "text that mentions the header stays text"
        );
        assert!(!routes_to_pdf(std::path::Path::new("a.pdf"), b"plain text"));
    }

    #[test]
    fn a_document_that_does_not_open_with_the_header_is_invalid() {
        let parsed = PdfDocument::parse(b"junk\n%PDF-1.4\n", false, &limits());
        assert!(matches!(parsed.status(), PdfStatus::Invalid(reason) if reason.contains("PDF")));
    }

    #[test]
    fn page_objects_are_counted_and_the_tree_node_is_not() {
        let bytes = document(3);
        let parsed = PdfDocument::parse(&bytes, false, &limits());
        assert_eq!(parsed.status(), &PdfStatus::Ready);
        assert_eq!(parsed.pages(), 3);
        assert_eq!(parsed.page_box(1), PageBox { width_pt: 612.0, height_pt: 792.0 });
    }

    #[test]
    fn a_document_without_page_objects_reports_an_unknown_count() {
        // A compressed-object-stream document shows no page dictionary: the
        // count is unknown, never guessed.
        let bytes = b"%PDF-1.7\n1 0 obj\n<< /Type /Pages /Count 12 >>\nendobj\n".to_vec();
        let parsed = PdfDocument::parse(&bytes, false, &limits());
        assert_eq!(parsed.status(), &PdfStatus::Ready);
        assert_eq!(parsed.pages(), 0);
        assert_eq!(parsed.page_box(1), PageBox::LETTER);
    }

    #[test]
    fn a_truncated_snapshot_is_reported_not_rendered() {
        let parsed = PdfDocument::parse(&document(2), true, &limits());
        assert_eq!(parsed.status(), &PdfStatus::Truncated);
        assert_eq!(parsed.pages(), 0);
    }

    #[test]
    fn an_oversized_document_is_refused_with_a_reason() {
        let mut small = PdfLimits::default();
        small.max_bytes = 16;
        let parsed = PdfDocument::parse(&document(1), false, &small);
        assert!(matches!(parsed.status(), PdfStatus::OverLimit(reason) if reason.contains("MiB") || reason.contains("上限")));
    }

    #[test]
    fn too_many_pages_is_refused_with_a_reason() {
        let mut small = PdfLimits::default();
        small.max_pages = 2;
        let parsed = PdfDocument::parse(&document(3), false, &small);
        assert!(matches!(parsed.status(), PdfStatus::OverLimit(reason) if reason.contains("页数")));
    }

    #[test]
    fn turning_pages_stops_at_both_ends() {
        let mut view = PdfView::new(2);
        assert_eq!(view.next(), Ok(2));
        assert_eq!(
            view.next(),
            Err("已经是最后一页（共 2 页）".to_string())
        );
        assert_eq!(view.prev(), Ok(1));
        assert_eq!(view.prev(), Err("已经是第一页".to_string()));
    }

    #[test]
    fn jumping_refuses_a_page_the_document_does_not_have() {
        let mut view = PdfView::new(3);
        assert_eq!(view.goto(3), Ok(3));
        assert_eq!(view.goto(4), Err("页码超出范围：1–3".to_string()));
        assert_eq!(view.goto(0), Err("页码超出范围：1–3".to_string()));
        // The refusal never moved the page.
        assert_eq!(view.page(), 3);
    }

    #[test]
    fn jumping_needs_a_known_page_count() {
        let mut view = PdfView::new(0);
        assert_eq!(view.goto(2), Err("无法解析页数，页码跳转不可用".to_string()));
        // Turning still works: the renderer refuses a page that is not there.
        assert_eq!(view.next(), Ok(2));
        // A renderer that reports the real count enables jumping.
        view.set_pages(4);
        assert_eq!(view.goto(4), Ok(4));
    }

    #[test]
    fn zoom_is_bounded_at_both_ends() {
        let mut view = PdfView::new(1);
        assert_eq!(view.zoom(), ZOOM_DEFAULT);
        for _ in 0..20 {
            let _ = view.zoom_in();
        }
        assert_eq!(view.zoom(), ZOOM_MAX);
        assert_eq!(view.zoom_in(), Err(format!("缩放已达上限 {ZOOM_MAX}%")));
        for _ in 0..20 {
            let _ = view.zoom_out();
        }
        assert_eq!(view.zoom(), ZOOM_MIN);
        assert_eq!(view.zoom_out(), Err(format!("缩放已达下限 {ZOOM_MIN}%")));
        assert_eq!(view.zoom_reset(), ZOOM_DEFAULT);
    }

    #[test]
    fn a_render_past_the_pixel_cap_is_refused() {
        let mut view = PdfView::new(1);
        let mut small = PdfLimits::default();
        small.max_page_pixels = 1_000;
        assert!(view.render_size(PageBox::LETTER, &small).is_err());
        small.max_page_pixels = 16_000_000;
        let (width, height) = view.render_size(PageBox::LETTER, &small).expect("render size");
        assert_eq!((width, height), (816, 1056));
        // Zooming in grows the render until the cap refuses it.
        for _ in 0..12 {
            let _ = view.zoom_in();
        }
        assert_eq!(view.zoom(), ZOOM_MAX);
        small.max_page_pixels = 2_000_000;
        assert!(view.render_size(PageBox::LETTER, &small).is_err());
    }
}
