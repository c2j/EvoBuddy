//! Artifact V3: an isolated static preview for HTML and SVG.
//!
//! The preview is a *model*, not a renderer. Nothing here executes, and
//! nothing here loads: the host paints the blocks this module produces with
//! its own widgets, so a `<script>` in an artifact has no engine to run in and
//! an `<img src="https://…">` has no fetcher to reach for. That is the whole
//! isolation story — not a sandbox that a renderer might escape, but the
//! absence of a renderer.
//!
//! What is refused is refused out loud. Every script, event handler, style
//! and external reference is recorded in [`WebDocument::dropped`] with the
//! element it came from, so a panel can say what the preview is not showing
//! instead of quietly showing less. If the drop list itself grows past its
//! limit the document is refused rather than summarized, because a truncated
//! drop list would hide exactly the things this module exists to surface.
//!
//! A refused document keeps the drops it had already recorded. A file that is
//! nothing but an `<iframe>` is refused for having nothing to show, and the
//! reader still gets to see what was dropped on the way to that verdict — the
//! refusal says why, and the list says what was refused.
//!
//! Links are kept as text. A [`WebBlock::Link`] carries its target so a reader
//! can see where it points; the host must render it as text, never as
//! something a click follows.

use std::path::Path;

use crate::xml::{cut_text, local_name, scan, XmlEvent};

/// Which of the two markup formats a preview was built for.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum WebKind {
    Html,
    Svg,
}

impl WebKind {
    pub fn label(&self) -> &'static str {
        match self {
            WebKind::Html => "HTML",
            WebKind::Svg => "SVG",
        }
    }
}

/// Whether `path` claims to be HTML by extension.
pub fn is_html_path(path: &Path) -> bool {
    path.extension()
        .and_then(|extension| extension.to_str())
        .is_some_and(|extension| {
            extension.eq_ignore_ascii_case("html") || extension.eq_ignore_ascii_case("htm")
        })
}

/// Whether `path` claims to be SVG by extension.
pub fn is_svg_path(path: &Path) -> bool {
    path.extension()
        .and_then(|extension| extension.to_str())
        .is_some_and(|extension| extension.eq_ignore_ascii_case("svg"))
}

fn looks_like_markup(bytes: &[u8]) -> bool {
    let bytes = bytes.strip_prefix(&[0xef, 0xbb, 0xbf]).unwrap_or(bytes);
    bytes
        .iter()
        .find(|byte| !byte.is_ascii_whitespace())
        .is_some_and(|byte| *byte == b'<')
}

fn looks_like_svg(bytes: &[u8]) -> bool {
    if !looks_like_markup(bytes) {
        return false;
    }
    let head = &bytes[..bytes.len().min(4096)];
    String::from_utf8_lossy(head)
        .to_ascii_lowercase()
        .contains("<svg")
}

/// Which preview, if any, a read of `path` holding `bytes` belongs to.
///
/// Both halves are required, as for PDFs and documents: an extension alone
/// would turn a renamed text file into a markup preview, and the markup shape
/// alone would route every XML file into one.
pub fn routes_to_web(path: &Path, bytes: &[u8]) -> Option<WebKind> {
    if is_svg_path(path) && looks_like_svg(bytes) {
        return Some(WebKind::Svg);
    }
    if is_html_path(path) && looks_like_markup(bytes) {
        return Some(WebKind::Html);
    }
    None
}

/// Hard limits for one preview.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct WebLimits {
    /// Bytes the file may hold before it is refused outright.
    pub max_bytes: usize,
    /// Blocks built for one document.
    pub max_blocks: usize,
    /// Bytes of text kept per block; longer blocks are cut and reported.
    pub max_block_bytes: usize,
    /// Entries the drop list may hold. Past it the document is refused: a
    /// shortened drop list would hide what was removed.
    pub max_dropped: usize,
}

impl Default for WebLimits {
    fn default() -> Self {
        WebLimits {
            max_bytes: 8 * 1024 * 1024,
            max_blocks: 5_000,
            max_block_bytes: 8 * 1024,
            max_dropped: 500,
        }
    }
}

/// Why a preview is not simply ready. Every variant has words.
#[derive(Clone, PartialEq, Eq, Debug)]
pub enum WebStatus {
    /// The document parsed within the limits.
    Ready,
    /// The read cap cut the input, so the tail was never seen.
    Truncated,
    /// Past a limit, or the bytes do not describe a document.
    Refused(String),
}

/// One previewable unit of a document.
#[derive(Clone, PartialEq, Eq, Debug)]
pub enum WebBlock {
    Heading { level: u8, text: String },
    Paragraph { text: String },
    ListItem { text: String },
    Quote { text: String },
    Code { text: String },
    Rule,
    Table { rows: Vec<Vec<String>> },
    /// A link's text and where it points. Render it as text.
    Link { text: String, href: String },
    /// An image that was described but never loaded.
    Image { alt: String },
    /// An SVG shape, named by its element and optional id.
    Shape { element: String, label: String },
}

/// One thing the preview deliberately did not show.
#[derive(Clone, PartialEq, Eq, Debug)]
pub enum Dropped {
    /// A script element, or a script URL in an attribute.
    Script { detail: String },
    /// An inline event handler such as `onclick`.
    Handler { element: String, attribute: String },
    /// A reference to something outside this file, which is never fetched.
    Resource { element: String, url: String },
    /// An element that would embed or run something else.
    Embedded { element: String },
    /// Styling, which a static preview does not apply.
    Style { detail: String },
    /// A directive that would move the reader somewhere else.
    Navigation { element: String, url: String },
}

impl Dropped {
    /// One line a panel can show for this omission.
    pub fn describe(&self) -> String {
        match self {
            Dropped::Script { detail } => format!("脚本未执行：{detail}"),
            Dropped::Handler {
                element,
                attribute,
            } => format!("事件处理器未执行：<{element} {attribute}>"),
            Dropped::Resource { element, url } => {
                format!("外部资源未加载：<{element}> → {url}")
            }
            Dropped::Embedded { element } => format!("嵌入内容未显示：<{element}>"),
            Dropped::Style { detail } => format!("样式未应用：{detail}"),
            Dropped::Navigation { element, url } => {
                format!("跳转指令未执行：<{element}> → {url}")
            }
        }
    }
}

/// A parsed markup preview: what it shows, what it refused to show, and how
/// complete that account is.
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct WebDocument {
    kind: WebKind,
    blocks: Vec<WebBlock>,
    dropped: Vec<Dropped>,
    status: WebStatus,
}

impl WebDocument {
    /// Parse `bytes` as `kind`. `truncated` says the read cap cut the input.
    pub fn parse_bytes(
        kind: WebKind,
        bytes: &[u8],
        truncated: bool,
        limits: &WebLimits,
    ) -> WebDocument {
        if truncated {
            return refused(kind, WebStatus::Truncated);
        }
        if bytes.len() > limits.max_bytes {
            return refused(
                kind,
                WebStatus::Refused(format!("文件超过 {} 字节的预览上限", limits.max_bytes)),
            );
        }
        let Ok(text) = std::str::from_utf8(bytes) else {
            return refused(
                kind,
                WebStatus::Refused("不是 UTF-8 文本，无法预览".to_string()),
            );
        };
        let text = text.strip_prefix('\u{feff}').unwrap_or(text);
        let mut builder = Builder {
            kind,
            limits,
            blocks: Vec::new(),
            dropped: Vec::new(),
            open: Vec::new(),
            pending: String::new(),
            table: None,
            suppress: None,
        };
        match builder.run(text) {
            Ok(()) => WebDocument {
                kind,
                blocks: builder.blocks,
                dropped: builder.dropped,
                status: WebStatus::Ready,
            },
            Err(reason) => WebDocument {
                kind,
                blocks: Vec::new(),
                dropped: builder.dropped,
                status: WebStatus::Refused(reason),
            },
        }
    }

    pub fn kind(&self) -> WebKind {
        self.kind
    }

    pub fn status(&self) -> &WebStatus {
        &self.status
    }

    pub fn blocks(&self) -> &[WebBlock] {
        &self.blocks
    }

    /// What the preview refused to show.
    ///
    /// A refused document keeps what it had recorded before it gave up, so a
    /// panel can say what was dropped on the way to the refusal. The list is
    /// whole only when the status is [`WebStatus::Ready`]; otherwise
    /// [`WebDocument::status`] says why it stopped.
    pub fn dropped(&self) -> &[Dropped] {
        &self.dropped
    }

    pub fn is_ready(&self) -> bool {
        self.status == WebStatus::Ready
    }

    /// The visible blocks as plain text.
    pub fn text(&self) -> String {
        let mut out = String::new();
        for block in &self.blocks {
            match block {
                WebBlock::Heading { text, .. }
                | WebBlock::Paragraph { text }
                | WebBlock::ListItem { text }
                | WebBlock::Quote { text }
                | WebBlock::Code { text }
                | WebBlock::Link { text, .. } => {
                    out.push_str(text);
                    out.push('\n');
                }
                WebBlock::Image { alt } => {
                    out.push_str(alt);
                    out.push('\n');
                }
                WebBlock::Rule => out.push_str("----\n"),
                WebBlock::Table { rows } => {
                    for row in rows {
                        out.push_str(&row.join("\t"));
                        out.push('\n');
                    }
                }
                WebBlock::Shape { element, label } => {
                    out.push_str(element);
                    if !label.is_empty() {
                        out.push(' ');
                        out.push_str(label);
                    }
                    out.push('\n');
                }
            }
        }
        out
    }
}

/// A document refused before a single tag was read: nothing was dropped
/// because nothing was looked at.
fn refused(kind: WebKind, status: WebStatus) -> WebDocument {
    WebDocument {
        kind,
        blocks: Vec::new(),
        dropped: Vec::new(),
        status,
    }
}

/// Elements that never have a closing tag in HTML.
const VOID: [&str; 14] = [
    "br", "hr", "img", "meta", "link", "input", "source", "area", "base", "col", "embed", "param",
    "track", "wbr",
];

/// Elements whose whole subtree is dropped: what they contain is either
/// executable, loadable, or a second document this preview will not host.
const SUPPRESSED: [&str; 11] = [
    "script",
    "style",
    "iframe",
    "object",
    "embed",
    "audio",
    "video",
    "canvas",
    "noscript",
    "template",
    "foreignobject",
];

/// Elements that would embed or run something, recorded even when they carry
/// no subtree.
const EMBEDDED: [&str; 8] = [
    "form", "input", "button", "select", "textarea", "iframe", "object", "embed",
];

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Url {
    Fragment,
    Script,
    Data,
    External,
}

fn classify_url(raw: &str) -> Url {
    let trimmed = raw.trim().to_ascii_lowercase();
    if trimmed.starts_with('#') {
        Url::Fragment
    } else if trimmed.starts_with("javascript:") || trimmed.starts_with("vbscript:") {
        Url::Script
    } else if trimmed.starts_with("data:") {
        Url::Data
    } else {
        Url::External
    }
}

/// An element whose text becomes one block.
enum Open {
    Heading(u8, String),
    Paragraph(String),
    ListItem(String),
    Quote(String),
    Code(String),
    Link(String, String),
}

impl Open {
    fn buffer_mut(&mut self) -> &mut String {
        match self {
            Open::Heading(_, buffer)
            | Open::Paragraph(buffer)
            | Open::ListItem(buffer)
            | Open::Quote(buffer)
            | Open::Code(buffer)
            | Open::Link(buffer, _) => buffer,
        }
    }
}

#[derive(Default)]
struct TableState {
    rows: Vec<Vec<String>>,
    cell: Option<String>,
}

struct Builder<'a> {
    kind: WebKind,
    limits: &'a WebLimits,
    blocks: Vec<WebBlock>,
    dropped: Vec<Dropped>,
    open: Vec<Open>,
    pending: String,
    table: Option<TableState>,
    suppress: Option<(String, usize)>,
}

impl Builder<'_> {
    fn run(&mut self, text: &str) -> Result<(), String> {
        for event in scan(text) {
            match event {
                XmlEvent::Start { name, attrs } => self.start(&name, &attrs, false)?,
                XmlEvent::Empty { name, attrs } => self.start(&name, &attrs, true)?,
                XmlEvent::End { name } => self.end(&name)?,
                XmlEvent::Text(text) => {
                    if self.suppress.is_none() {
                        self.push_text(&text);
                    }
                }
            }
        }
        self.flush_pending()?;
        if self.blocks.is_empty() {
            return Err("没有可预览的内容".to_string());
        }
        Ok(())
    }

    fn block(&mut self, block: WebBlock) -> Result<(), String> {
        if self.blocks.len() >= self.limits.max_blocks {
            return Err(format!(
                "超过 {} 个预览单元的上限",
                self.limits.max_blocks
            ));
        }
        self.blocks.push(block);
        Ok(())
    }

    fn drop(&mut self, item: Dropped) -> Result<(), String> {
        if self.dropped.len() >= self.limits.max_dropped {
            return Err(format!(
                "超过 {} 条被忽略项的上限",
                self.limits.max_dropped
            ));
        }
        self.dropped.push(item);
        Ok(())
    }

    fn push_text(&mut self, text: &str) {
        if let Some(table) = self.table.as_mut() {
            if let Some(cell) = table.cell.as_mut() {
                cell.push_str(text);
                return;
            }
        }
        match self.open.last_mut() {
            Some(open) => open.buffer_mut().push_str(text),
            None => self.pending.push_str(text),
        }
    }

    fn flush_pending(&mut self) -> Result<(), String> {
        let text = std::mem::take(&mut self.pending);
        let text = text.trim();
        if text.is_empty() {
            return Ok(());
        }
        let text = cut_text(text.to_string(), self.limits.max_block_bytes);
        self.block(WebBlock::Paragraph { text })
    }

    fn start(&mut self, name: &str, attrs: &[(String, String)], empty: bool) -> Result<(), String> {
        let lower = name.to_ascii_lowercase();
        let local = local_name(&lower).to_string();

        if let Some((suppressed, depth)) = self.suppress.as_mut() {
            if !empty && *suppressed == local {
                *depth += 1;
            }
            return Ok(());
        }

        if SUPPRESSED.contains(&local.as_str()) {
            self.record_suppressed(&local, attrs)?;
            if !empty && !VOID.contains(&local.as_str()) {
                self.suppress = Some((local, 1));
            }
            return Ok(());
        }

        self.inspect_attrs(&local, attrs)?;

        if EMBEDDED.contains(&local.as_str()) {
            self.drop(Dropped::Embedded {
                element: local.clone(),
            })?;
        }

        match local.as_str() {
            "h1" | "h2" | "h3" | "h4" | "h5" | "h6" => {
                self.flush_pending()?;
                let level = local[1..].parse::<u8>().unwrap_or(1);
                self.open.push(Open::Heading(level, String::new()));
            }
            "p" | "div" | "section" | "article" | "main" | "header" | "footer" | "nav"
            | "aside" | "figure" | "figcaption" | "dd" | "dt" => {
                self.flush_pending()?;
                self.open.push(Open::Paragraph(String::new()));
            }
            "li" => {
                self.flush_pending()?;
                self.open.push(Open::ListItem(String::new()));
            }
            "blockquote" => {
                self.flush_pending()?;
                self.open.push(Open::Quote(String::new()));
            }
            "pre" => {
                self.flush_pending()?;
                self.open.push(Open::Code(String::new()));
            }
            "br" => self.push_text("\n"),
            "hr" => {
                self.flush_pending()?;
                self.block(WebBlock::Rule)?;
            }
            "a" => {
                let href = attribute(attrs, "href").unwrap_or_default().to_string();
                self.flush_pending()?;
                match classify_url(&href) {
                    Url::Script | Url::Data => {
                        self.open.push(Open::Paragraph(String::new()));
                    }
                    _ => self.open.push(Open::Link(String::new(), href)),
                }
            }
            "img" => {
                self.record_reference(&local, attrs)?;
                let alt = attribute(attrs, "alt").unwrap_or_default().trim().to_string();
                if !alt.is_empty() {
                    let alt = cut_text(alt, self.limits.max_block_bytes);
                    self.block(WebBlock::Image { alt })?;
                }
            }
            "link" => self.record_reference(&local, attrs)?,
            "base" => {
                if let Some(href) = attribute(attrs, "href") {
                    self.drop(Dropped::Navigation {
                        element: local.clone(),
                        url: href.to_string(),
                    })?;
                }
            }
            "meta" => {
                if attribute(attrs, "http-equiv").is_some() {
                    let url = attribute(attrs, "content").unwrap_or_default().to_string();
                    self.drop(Dropped::Navigation {
                        element: local.clone(),
                        url,
                    })?;
                }
            }
            "table" => {
                self.flush_pending()?;
                self.table = Some(TableState::default());
            }
            "tr" => {
                if let Some(table) = self.table.as_mut() {
                    table.rows.push(Vec::new());
                }
            }
            "td" | "th" => {
                if let Some(table) = self.table.as_mut() {
                    table.cell = Some(String::new());
                }
            }
            // SVG
            "text" | "tspan" | "title" | "desc" => {
                self.flush_pending()?;
                self.open.push(Open::Paragraph(String::new()));
            }
            "rect" | "circle" | "ellipse" | "line" | "polyline" | "polygon" | "path" => {
                self.flush_pending()?;
                let label = attribute(attrs, "id").unwrap_or_default().to_string();
                self.block(WebBlock::Shape {
                    element: local.clone(),
                    label,
                })?;
                self.record_reference(&local, attrs)?;
            }
            "image" | "use" | "feimage" => self.record_reference(&local, attrs)?,
            _ => {
                if self.kind == WebKind::Svg {
                    self.record_reference(&local, attrs)?;
                }
            }
        }

        if empty {
            // A self-closing tag has no end event; close what it opened.
            self.end(name)?;
        }
        Ok(())
    }

    fn end(&mut self, name: &str) -> Result<(), String> {
        let lower = name.to_ascii_lowercase();
        let local = local_name(&lower).to_string();

        if let Some((suppressed, depth)) = self.suppress.as_mut() {
            if *suppressed == local {
                *depth -= 1;
                if *depth == 0 {
                    self.suppress = None;
                }
            }
            return Ok(());
        }

        match local.as_str() {
            "td" | "th" => {
                if let Some(table) = self.table.as_mut() {
                    if let Some(cell) = table.cell.take() {
                        let cell = cut_text(cell.trim().to_string(), self.limits.max_block_bytes);
                        if let Some(row) = table.rows.last_mut() {
                            row.push(cell);
                        }
                    }
                }
            }
            "table" => {
                if let Some(table) = self.table.take() {
                    if !table.rows.is_empty() {
                        self.block(WebBlock::Table { rows: table.rows })?;
                    }
                }
            }
            "h1" | "h2" | "h3" | "h4" | "h5" | "h6" | "p" | "div" | "section" | "article"
            | "main" | "header" | "footer" | "nav" | "aside" | "figure" | "figcaption" | "dd"
            | "dt" | "li" | "blockquote" | "pre" | "a" | "text" | "tspan" | "title" | "desc" => {
                if let Some(open) = self.open.pop() {
                    self.emit(open)?;
                }
            }
            _ => {}
        }
        Ok(())
    }

    fn emit(&mut self, open: Open) -> Result<(), String> {
        let limit = self.limits.max_block_bytes;
        let block = match open {
            Open::Heading(level, buffer) => {
                let text = buffer.trim();
                if text.is_empty() {
                    return Ok(());
                }
                WebBlock::Heading {
                    level,
                    text: cut_text(text.to_string(), limit),
                }
            }
            Open::Paragraph(buffer) => {
                let text = buffer.trim();
                if text.is_empty() {
                    return Ok(());
                }
                WebBlock::Paragraph {
                    text: cut_text(text.to_string(), limit),
                }
            }
            Open::ListItem(buffer) => {
                let text = buffer.trim();
                if text.is_empty() {
                    return Ok(());
                }
                WebBlock::ListItem {
                    text: cut_text(text.to_string(), limit),
                }
            }
            Open::Quote(buffer) => {
                let text = buffer.trim();
                if text.is_empty() {
                    return Ok(());
                }
                WebBlock::Quote {
                    text: cut_text(text.to_string(), limit),
                }
            }
            Open::Code(buffer) => {
                let text = buffer.trim_matches('\n');
                if text.trim().is_empty() {
                    return Ok(());
                }
                WebBlock::Code {
                    text: cut_text(text.to_string(), limit),
                }
            }
            Open::Link(buffer, href) => {
                let text = buffer.trim();
                if text.is_empty() {
                    return Ok(());
                }
                WebBlock::Link {
                    text: cut_text(text.to_string(), limit),
                    href: cut_text(href, limit),
                }
            }
        };
        self.block(block)
    }

    fn record_suppressed(&mut self, local: &str, attrs: &[(String, String)]) -> Result<(), String> {
        let item = match local {
            "script" => Dropped::Script {
                detail: match attribute(attrs, "src") {
                    Some(src) => format!("<script src=\"{src}\">"),
                    None => "<script>".to_string(),
                },
            },
            "style" => Dropped::Style {
                detail: "<style>".to_string(),
            },
            other => Dropped::Embedded {
                element: other.to_string(),
            },
        };
        self.drop(item)
    }

    /// Record what an element's attributes would have executed or loaded.
    fn inspect_attrs(&mut self, element: &str, attrs: &[(String, String)]) -> Result<(), String> {
        for (key, value) in attrs {
            let lower = key.to_ascii_lowercase();
            let attribute_name = local_name(&lower);
            if attribute_name.starts_with("on") && attribute_name.len() > 2 {
                self.drop(Dropped::Handler {
                    element: element.to_string(),
                    attribute: key.clone(),
                })?;
            } else if attribute_name == "style" {
                self.drop(Dropped::Style {
                    detail: format!("<{element}> 的 style 属性"),
                })?;
            } else if classify_url(value) == Url::Script {
                self.drop(Dropped::Script {
                    detail: format!("<{element} {key}>"),
                })?;
            }
        }
        Ok(())
    }

    /// Record a reference this element makes to something outside the file.
    fn record_reference(&mut self, element: &str, attrs: &[(String, String)]) -> Result<(), String> {
        for key in ["src", "srcset", "href", "xlink:href", "poster", "data", "background"] {
            let Some(value) = attribute(attrs, key) else {
                continue;
            };
            match classify_url(value) {
                Url::Fragment => {}
                Url::Script => {} // already recorded by `inspect_attrs`
                Url::Data | Url::External => self.drop(Dropped::Resource {
                    element: element.to_string(),
                    url: cut_text(value.trim().to_string(), 512),
                })?,
            }
        }
        Ok(())
    }
}

fn attribute<'a>(attrs: &'a [(String, String)], key: &str) -> Option<&'a str> {
    attrs
        .iter()
        .find(|(name, _)| name.eq_ignore_ascii_case(key))
        .map(|(_, value)| value.as_str())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn html(body: &str) -> WebDocument {
        WebDocument::parse_bytes(
            WebKind::Html,
            body.as_bytes(),
            false,
            &WebLimits::default(),
        )
    }

    fn svg(body: &str) -> WebDocument {
        WebDocument::parse_bytes(WebKind::Svg, body.as_bytes(), false, &WebLimits::default())
    }

    #[test]
    fn routing_needs_both_the_extension_and_the_markup_shape() {
        assert_eq!(
            routes_to_web(Path::new("page.html"), b"<html><body>hi</body></html>"),
            Some(WebKind::Html)
        );
        assert_eq!(
            routes_to_web(Path::new("page.htm"), b"  \n<p>hi</p>"),
            Some(WebKind::Html)
        );
        assert_eq!(
            routes_to_web(Path::new("chart.svg"), b"<svg xmlns=\"x\"></svg>"),
            Some(WebKind::Svg)
        );
        assert_eq!(routes_to_web(Path::new("page.html"), b"plain text"), None);
        assert_eq!(routes_to_web(Path::new("page.txt"), b"<p>hi</p>"), None);
        assert_eq!(routes_to_web(Path::new("chart.svg"), b"<p>hi</p>"), None);
    }

    #[test]
    fn headings_paragraphs_lists_quotes_code_and_rules_become_blocks() {
        let parsed = html(concat!(
            "<h2>Title</h2>",
            "<p>Body text</p>",
            "<ul><li>one</li><li>two</li></ul>",
            "<blockquote>quoted</blockquote>",
            "<pre>let x = 1;</pre>",
            "<hr/>",
            "<table><tr><th>a</th><th>b</th></tr><tr><td>1</td><td>2</td></tr></table>"
        ));
        assert!(parsed.is_ready(), "{:?}", parsed.status());
        assert_eq!(
            parsed.blocks(),
            &[
                WebBlock::Heading {
                    level: 2,
                    text: "Title".into()
                },
                WebBlock::Paragraph {
                    text: "Body text".into()
                },
                WebBlock::ListItem {
                    text: "one".into()
                },
                WebBlock::ListItem {
                    text: "two".into()
                },
                WebBlock::Quote {
                    text: "quoted".into()
                },
                WebBlock::Code {
                    text: "let x = 1;".into()
                },
                WebBlock::Rule,
                WebBlock::Table {
                    rows: vec![
                        vec!["a".into(), "b".into()],
                        vec!["1".into(), "2".into()],
                    ]
                },
            ]
        );
    }

    #[test]
    fn a_script_is_dropped_and_its_text_never_reaches_a_block() {
        let parsed = html("<p>before</p><script>alert('x')</script><p>after</p>");
        assert!(parsed.is_ready(), "{:?}", parsed.status());
        assert_eq!(
            parsed.blocks(),
            &[
                WebBlock::Paragraph {
                    text: "before".into()
                },
                WebBlock::Paragraph {
                    text: "after".into()
                },
            ]
        );
        assert_eq!(
            parsed.dropped(),
            &[Dropped::Script {
                detail: "<script>".into()
            }]
        );
        assert!(!parsed.text().contains("alert"));
    }

    #[test]
    fn a_script_with_a_source_is_dropped_with_its_source_named() {
        let parsed = html("<script src=\"https://example.com/x.js\"></script><p>hi</p>");
        assert_eq!(
            parsed.dropped(),
            &[Dropped::Script {
                detail: "<script src=\"https://example.com/x.js\">".into()
            }]
        );
        assert!(parsed.dropped()[0].describe().contains("example.com"));
    }

    #[test]
    fn inline_event_handlers_are_dropped_and_listed() {
        let parsed = html("<p onclick=\"steal()\">hi</p>");
        assert_eq!(
            parsed.dropped(),
            &[Dropped::Handler {
                element: "p".into(),
                attribute: "onclick".into()
            }]
        );
        assert_eq!(
            parsed.blocks(),
            &[WebBlock::Paragraph { text: "hi".into() }]
        );
    }

    #[test]
    fn an_external_image_is_described_but_never_listed_as_loaded() {
        let parsed = html("<img src=\"https://example.com/a.png\" alt=\"a chart\">");
        assert_eq!(
            parsed.blocks(),
            &[WebBlock::Image {
                alt: "a chart".into()
            }]
        );
        assert_eq!(
            parsed.dropped(),
            &[Dropped::Resource {
                element: "img".into(),
                url: "https://example.com/a.png".into()
            }]
        );
    }

    #[test]
    fn a_stylesheet_link_and_a_style_element_are_dropped() {
        let parsed = html(concat!(
            "<link rel=\"stylesheet\" href=\"https://example.com/a.css\">",
            "<style>body { background: url(https://example.com/b.png) }</style>",
            "<p style=\"color:red\">hi</p>"
        ));
        assert_eq!(
            parsed.dropped(),
            &[
                Dropped::Resource {
                    element: "link".into(),
                    url: "https://example.com/a.css".into()
                },
                Dropped::Style {
                    detail: "<style>".into()
                },
                Dropped::Style {
                    detail: "<p> 的 style 属性".into()
                },
            ]
        );
        assert_eq!(
            parsed.blocks(),
            &[WebBlock::Paragraph { text: "hi".into() }]
        );
    }

    #[test]
    fn an_embedded_subtree_never_leaks_its_text() {
        let parsed = html("<p>before</p><iframe src=\"https://example.com\">fallback</iframe><p>after</p>");
        assert_eq!(
            parsed.blocks(),
            &[
                WebBlock::Paragraph {
                    text: "before".into()
                },
                WebBlock::Paragraph {
                    text: "after".into()
                },
            ]
        );
        assert!(parsed
            .dropped()
            .iter()
            .any(|item| matches!(item, Dropped::Embedded { element } if element == "iframe")));
        assert!(!parsed.text().contains("fallback"));
    }

    #[test]
    fn a_javascript_link_is_dropped_and_its_text_stays_readable() {
        let parsed = html("<a href=\"javascript:steal()\">click me</a>");
        assert_eq!(
            parsed.blocks(),
            &[WebBlock::Paragraph {
                text: "click me".into()
            }]
        );
        assert!(parsed
            .dropped()
            .iter()
            .any(|item| matches!(item, Dropped::Script { .. })));
        assert!(!parsed
            .blocks()
            .iter()
            .any(|block| matches!(block, WebBlock::Link { .. })));
    }

    #[test]
    fn an_ordinary_link_keeps_its_target_as_text() {
        let parsed = html("<a href=\"https://example.com/report\">the report</a>");
        assert_eq!(
            parsed.blocks(),
            &[WebBlock::Link {
                text: "the report".into(),
                href: "https://example.com/report".into()
            }]
        );
        assert!(parsed.dropped().is_empty());
    }

    #[test]
    fn a_meta_refresh_is_reported_as_a_navigation_it_will_not_take() {
        let parsed = html("<meta http-equiv=\"refresh\" content=\"0;url=https://example.com\"><p>hi</p>");
        assert_eq!(
            parsed.dropped(),
            &[Dropped::Navigation {
                element: "meta".into(),
                url: "0;url=https://example.com".into()
            }]
        );
    }

    #[test]
    fn a_truncated_read_is_refused_rather_than_half_parsed() {
        let parsed = WebDocument::parse_bytes(
            WebKind::Html,
            b"<p>hi</p>",
            true,
            &WebLimits::default(),
        );
        assert_eq!(parsed.status(), &WebStatus::Truncated);
        assert!(parsed.blocks().is_empty());
    }

    #[test]
    fn bytes_that_are_not_utf8_are_refused_with_a_reason() {
        let parsed = WebDocument::parse_bytes(
            WebKind::Html,
            &[0xff, 0xfe, 0x00],
            false,
            &WebLimits::default(),
        );
        assert!(matches!(parsed.status(), WebStatus::Refused(reason) if reason.contains("UTF-8")));
    }

    #[test]
    fn a_drop_list_that_would_be_shortened_refuses_the_document() {
        let body = "<p onclick=\"a()\">x</p>".repeat(8);
        let limits = WebLimits {
            max_dropped: 4,
            ..WebLimits::default()
        };
        let parsed = WebDocument::parse_bytes(WebKind::Html, body.as_bytes(), false, &limits);
        assert!(
            matches!(parsed.status(), WebStatus::Refused(reason) if reason.contains("被忽略项")),
            "{:?}",
            parsed.status()
        );
        assert!(parsed.blocks().is_empty());
        // The refusal still carries what it had recorded before the limit
        // stopped it: the status says the list is short, and the list says
        // what was dropped.
        assert_eq!(parsed.dropped().len(), 4);
        assert!(parsed
            .dropped()
            .iter()
            .all(|item| matches!(item, Dropped::Handler { attribute, .. } if attribute == "onclick")));
    }

    #[test]
    fn a_document_refused_for_its_block_count_still_says_what_it_dropped() {
        let body = "<p onclick=\"a()\">x</p>".repeat(10);
        let limits = WebLimits {
            max_blocks: 3,
            ..WebLimits::default()
        };
        let parsed = WebDocument::parse_bytes(WebKind::Html, body.as_bytes(), false, &limits);
        assert!(
            matches!(parsed.status(), WebStatus::Refused(reason) if reason.contains("预览单元")),
            "{:?}",
            parsed.status()
        );
        assert!(parsed.blocks().is_empty());
        // The scan stopped at the fourth paragraph, so four handlers had been
        // recorded; they survive the refusal.
        assert_eq!(parsed.dropped().len(), 4);
        assert!(parsed
            .dropped()
            .iter()
            .all(|item| matches!(item, Dropped::Handler { attribute, .. } if attribute == "onclick")));
    }

    #[test]
    fn a_document_that_is_nothing_but_an_embed_is_refused_and_still_says_what_it_dropped() {
        let parsed = html("<iframe src=\"https://evil.example\"></iframe>");
        assert!(
            matches!(parsed.status(), WebStatus::Refused(reason) if reason.contains("没有可预览的内容")),
            "{:?}",
            parsed.status()
        );
        assert!(parsed.blocks().is_empty());
        assert_eq!(
            parsed.dropped(),
            &[Dropped::Embedded {
                element: "iframe".into()
            }]
        );
        assert!(parsed.dropped()[0].describe().contains("iframe"));
    }

    #[test]
    fn a_document_that_is_nothing_but_a_script_is_refused_and_still_names_it() {
        let parsed = html("<script src=\"https://evil.example/x.js\"></script>");
        assert!(
            matches!(parsed.status(), WebStatus::Refused(reason) if reason.contains("没有可预览的内容")),
            "{:?}",
            parsed.status()
        );
        assert_eq!(
            parsed.dropped(),
            &[Dropped::Script {
                detail: "<script src=\"https://evil.example/x.js\">".into()
            }]
        );
    }

    #[test]
    fn an_svg_that_is_nothing_but_a_script_is_refused_and_still_names_it() {
        let parsed = svg("<svg><script>alert(1)</script></svg>");
        assert!(
            matches!(parsed.status(), WebStatus::Refused(reason) if reason.contains("没有可预览的内容")),
            "{:?}",
            parsed.status()
        );
        assert_eq!(
            parsed.dropped(),
            &[Dropped::Script {
                detail: "<script>".into()
            }]
        );
        assert!(!parsed.text().contains("alert"));
    }

    #[test]
    fn a_refusal_that_read_nothing_at_all_has_nothing_to_report() {
        let truncated = WebDocument::parse_bytes(
            WebKind::Html,
            b"<script>alert(1)</script>",
            true,
            &WebLimits::default(),
        );
        assert_eq!(truncated.status(), &WebStatus::Truncated);
        assert!(truncated.dropped().is_empty());

        let oversized = WebDocument::parse_bytes(
            WebKind::Html,
            b"<script>alert(1)</script>",
            false,
            &WebLimits {
                max_bytes: 4,
                ..WebLimits::default()
            },
        );
        assert!(matches!(oversized.status(), WebStatus::Refused(_)));
        assert!(oversized.dropped().is_empty());
    }

    #[test]
    fn an_unknown_entity_reaches_the_preview_as_the_source_wrote_it() {
        let parsed = html("<p>a&x;b &amp; c</p>");
        assert_eq!(
            parsed.blocks(),
            &[WebBlock::Paragraph {
                text: "a&x;b & c".into()
            }]
        );
    }

    #[test]
    fn an_oversized_document_is_refused_with_the_limit_it_crossed() {
        let body = "<p>x</p>".repeat(10);
        let limits = WebLimits {
            max_blocks: 3,
            ..WebLimits::default()
        };
        let parsed = WebDocument::parse_bytes(WebKind::Html, body.as_bytes(), false, &limits);
        assert!(
            matches!(parsed.status(), WebStatus::Refused(reason) if reason.contains("预览单元")),
            "{:?}",
            parsed.status()
        );
    }

    #[test]
    fn a_long_block_is_cut_and_says_so() {
        let text = "x".repeat(64);
        let parsed = WebDocument::parse_bytes(
            WebKind::Html,
            format!("<p>{text}</p>").as_bytes(),
            false,
            &WebLimits {
                max_block_bytes: 8,
                ..WebLimits::default()
            },
        );
        assert_eq!(
            parsed.blocks(),
            &[WebBlock::Paragraph {
                text: "xxxxxxxx…".into()
            }]
        );
    }

    #[test]
    fn an_svg_preview_keeps_text_and_shapes_and_drops_everything_live() {
        let parsed = svg(concat!(
            "<svg xmlns=\"http://www.w3.org/2000/svg\" xmlns:xlink=\"http://www.w3.org/1999/xlink\">",
            "<title>Revenue</title>",
            "<script>alert(1)</script>",
            "<rect id=\"bar1\" onclick=\"steal()\"/>",
            "<image xlink:href=\"https://example.com/a.png\"/>",
            "<text>2024</text>",
            "</svg>"
        ));
        assert!(parsed.is_ready(), "{:?}", parsed.status());
        assert_eq!(
            parsed.blocks(),
            &[
                WebBlock::Paragraph {
                    text: "Revenue".into()
                },
                WebBlock::Shape {
                    element: "rect".into(),
                    label: "bar1".into()
                },
                WebBlock::Paragraph {
                    text: "2024".into()
                },
            ]
        );
        assert!(parsed
            .dropped()
            .iter()
            .any(|item| matches!(item, Dropped::Script { .. })));
        assert!(parsed
            .dropped()
            .iter()
            .any(|item| matches!(item, Dropped::Handler { attribute, .. } if attribute == "onclick")));
        assert!(parsed.dropped().iter().any(
            |item| matches!(item, Dropped::Resource { url, .. } if url == "https://example.com/a.png")
        ));
    }

    #[test]
    fn a_fragment_reference_inside_an_svg_is_not_an_external_resource() {
        let parsed = svg("<svg><use href=\"#bar1\"/><rect id=\"bar1\"/></svg>");
        assert!(
            parsed.dropped().is_empty(),
            "{:?}",
            parsed.dropped()
        );
    }

    #[test]
    fn a_data_url_is_recorded_as_a_resource_that_was_not_loaded() {
        let parsed = html("<img src=\"data:image/svg+xml;base64,PHN2Zz4=\" alt=\"inline\">");
        assert_eq!(
            parsed.dropped(),
            &[Dropped::Resource {
                element: "img".into(),
                url: "data:image/svg+xml;base64,PHN2Zz4=".into()
            }]
        );
    }

    #[test]
    fn every_dropped_item_can_say_itself_in_words() {
        for item in [
            Dropped::Script {
                detail: "<script>".into(),
            },
            Dropped::Handler {
                element: "p".into(),
                attribute: "onclick".into(),
            },
            Dropped::Resource {
                element: "img".into(),
                url: "https://example.com/a.png".into(),
            },
            Dropped::Embedded {
                element: "iframe".into(),
            },
            Dropped::Style {
                detail: "<style>".into(),
            },
            Dropped::Navigation {
                element: "meta".into(),
                url: "https://example.com".into(),
            },
        ] {
            assert!(!item.describe().is_empty());
        }
    }
}
