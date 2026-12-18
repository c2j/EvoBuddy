//! Artifact V3: a read-only preview for one OOXML format — DOCX.
//!
//! Why DOCX and not XLSX or PPTX: all three are ZIP containers holding XML
//! parts, so none of them can be read without a ZIP reader and an inflate
//! implementation, and this crate deliberately carries no new dependency
//! (adding one would move `SBOM.json`/`THIRD_PARTY_NOTICES.md`, which the
//! compliance gate regenerates from the whole workspace). With the container
//! cost identical for all three, the choice falls to the format that needs
//! the fewest parts to show something faithful: a DOCX body is one part
//! (`word/document.xml`), while a workbook needs the workbook, its
//! relationships, the shared-string table and every sheet, and a deck needs
//! one part per slide plus its notes. DOCX therefore gets the first
//! read-only preview; the container reader here is format-agnostic, so the
//! other two can be added without touching it.
//!
//! Everything is pure byte inspection: no renderer, no IO, no dependency. The
//! host paints the blocks; this module decides what a document contains,
//! which limits it exceeds, and why a preview is refused.
//!
//! Two rules shape it:
//!
//! - **A document the bytes cannot describe is not invented.** A cut read, an
//!   encrypted container, a missing body part or a CRC mismatch all come back
//!   as a status with words — never a partially invented document.
//! - **A container is untrusted input.** Inflate stops at a hard output cap,
//!   so a small archive cannot expand without bound, and every extracted
//!   entry is checked against its CRC.

use std::path::Path;

/// Local file header signature.
const LOCAL_SIG: u32 = 0x0403_4b50;
/// Central directory entry signature.
const CENTRAL_SIG: u32 = 0x0201_4b50;
/// End of central directory signature.
const EOCD_SIG: u32 = 0x0605_4b50;

/// The part a DOCX body lives in.
const DOCUMENT_PART: &str = "word/document.xml";

/// Whether `path` claims to be a DOCX by extension.
pub fn is_docx_path(path: &Path) -> bool {
    path.extension()
        .and_then(|extension| extension.to_str())
        .is_some_and(|extension| extension.eq_ignore_ascii_case("docx"))
}

/// Whether a read of `path` holding `bytes` is previewed as a DOCX document.
///
/// Both halves are required, as for PDFs: an extension alone would turn a
/// renamed text file into a document preview, and the container magic alone
/// would route every ZIP archive into it.
pub fn routes_to_docx(path: &Path, bytes: &[u8]) -> bool {
    is_docx_path(path) && bytes.len() >= 4 && bytes[..4] == [b'P', b'K', 0x03, 0x04]
}

/// Hard limits for one preview. They bound the work a single document can
/// cost; anything past a limit is refused with a reason.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct DocxLimits {
    /// Bytes the container may hold before it is refused outright.
    pub max_bytes: usize,
    /// Bytes one inflated part may expand to — the archive-bomb guard.
    pub max_inflated: usize,
    /// Blocks (paragraphs, list items, table rows) built for one document.
    pub max_blocks: usize,
    /// Bytes of text kept per block; longer blocks are cut and reported.
    pub max_block_bytes: usize,
}

impl Default for DocxLimits {
    fn default() -> Self {
        DocxLimits {
            max_bytes: 32 * 1024 * 1024,
            max_inflated: 64 * 1024 * 1024,
            max_blocks: 5_000,
            max_block_bytes: 8 * 1024,
        }
    }
}

/// Why a preview is not simply ready. Every variant has words.
#[derive(Clone, PartialEq, Eq, Debug)]
pub enum DocxStatus {
    /// The document parsed within the limits.
    Ready,
    /// The snapshot was cut by the read cap: the tail was never read, so the
    /// container cannot be trusted.
    Truncated,
    /// Past a limit, or the bytes do not describe a document; the reason
    /// says which.
    Refused(String),
}

/// One previewable unit of a document.
#[derive(Clone, PartialEq, Eq, Debug)]
pub enum DocxBlock {
    /// A heading; `level` is 1-based.
    Heading { level: u8, text: String },
    Paragraph { text: String },
    ListItem { text: String },
    /// One table: rows of cell text, in document order.
    Table { rows: Vec<Vec<String>> },
}

/// A parsed DOCX preview: the blocks plus the status that says how complete
/// they are.
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct DocxDocument {
    blocks: Vec<DocxBlock>,
    status: DocxStatus,
}

impl DocxDocument {
    /// Parse `bytes` as a DOCX container. `truncated` says the read cap cut
    /// the input — a cut container is refused rather than half-parsed.
    pub fn parse(bytes: &[u8], truncated: bool, limits: &DocxLimits) -> DocxDocument {
        if truncated {
            return refused(DocxStatus::Truncated);
        }
        if bytes.len() > limits.max_bytes {
            return refused(DocxStatus::Refused(format!(
                "文档超过 {} 字节的预览上限",
                limits.max_bytes
            )));
        }
        let mut archive = match ZipArchive::open(bytes) {
            Ok(archive) => archive,
            Err(reason) => return refused(DocxStatus::Refused(reason)),
        };
        let body = match archive.read(DOCUMENT_PART, limits.max_inflated) {
            Ok(body) => body,
            Err(reason) => return refused(DocxStatus::Refused(reason)),
        };
        let text = match String::from_utf8(body) {
            Ok(text) => text,
            Err(_) => {
                return refused(DocxStatus::Refused(
                    "word/document.xml 不是 UTF-8 文本".to_string(),
                ))
            }
        };
        match parse_body(&text, limits) {
            Ok(blocks) => DocxDocument {
                blocks,
                status: DocxStatus::Ready,
            },
            Err(reason) => refused(DocxStatus::Refused(reason)),
        }
    }

    pub fn status(&self) -> &DocxStatus {
        &self.status
    }

    pub fn blocks(&self) -> &[DocxBlock] {
        &self.blocks
    }

    /// Whether the document parsed into something to show.
    pub fn is_ready(&self) -> bool {
        self.status == DocxStatus::Ready
    }

    /// The whole document as plain text — what a panel shows when it has no
    /// block view, and what a test compares against.
    pub fn text(&self) -> String {
        let mut out = String::new();
        for block in &self.blocks {
            match block {
                DocxBlock::Heading { text, .. } => {
                    out.push_str(text);
                    out.push('\n');
                }
                DocxBlock::Paragraph { text } | DocxBlock::ListItem { text } => {
                    out.push_str(text);
                    out.push('\n');
                }
                DocxBlock::Table { rows } => {
                    for row in rows {
                        out.push_str(&row.join("\t"));
                        out.push('\n');
                    }
                }
            }
        }
        out
    }
}

fn refused(status: DocxStatus) -> DocxDocument {
    DocxDocument {
        blocks: Vec::new(),
        status,
    }
}

// ---- ZIP container --------------------------------------------------------

/// One entry of a ZIP central directory.
struct ZipEntry {
    name: String,
    method: u16,
    flags: u16,
    compressed: u64,
    uncompressed: u64,
    crc: u32,
    local_offset: u64,
}

/// A read-only view of a ZIP archive held in memory.
struct ZipArchive<'a> {
    bytes: &'a [u8],
    entries: Vec<ZipEntry>,
}

fn u16_at(bytes: &[u8], offset: usize) -> Option<u16> {
    let slice = bytes.get(offset..offset.checked_add(2)?)?;
    Some(u16::from_le_bytes([slice[0], slice[1]]))
}

fn u32_at(bytes: &[u8], offset: usize) -> Option<u32> {
    let slice = bytes.get(offset..offset.checked_add(4)?)?;
    Some(u32::from_le_bytes([slice[0], slice[1], slice[2], slice[3]]))
}

impl<'a> ZipArchive<'a> {
    fn open(bytes: &'a [u8]) -> Result<Self, String> {
        // The end-of-central-directory record sits at the tail, after a
        // comment of at most 64 KiB.
        let min = 22;
        if bytes.len() < min {
            return Err("不是有效的 ZIP 容器（文件过短）".to_string());
        }
        let mut eocd = None;
        let lowest = bytes.len().saturating_sub(min + 0xffff);
        let mut offset = bytes.len() - min;
        loop {
            if u32_at(bytes, offset) == Some(EOCD_SIG) {
                eocd = Some(offset);
                break;
            }
            if offset == lowest {
                break;
            }
            offset -= 1;
        }
        let eocd = eocd.ok_or_else(|| "不是有效的 ZIP 容器（缺少中央目录）".to_string())?;
        let entries = u16_at(bytes, eocd + 10).ok_or("ZIP 中央目录损坏")? as usize;
        let directory = u32_at(bytes, eocd + 16).ok_or("ZIP 中央目录损坏")? as usize;
        if directory == 0xffff_ffff {
            return Err("暂不支持 ZIP64 容器".to_string());
        }
        let mut cursor = directory;
        let mut parsed = Vec::with_capacity(entries);
        for _ in 0..entries {
            if u32_at(bytes, cursor) != Some(CENTRAL_SIG) {
                return Err("ZIP 中央目录损坏".to_string());
            }
            let flags = u16_at(bytes, cursor + 8).ok_or("ZIP 中央目录损坏")?;
            let method = u16_at(bytes, cursor + 10).ok_or("ZIP 中央目录损坏")?;
            let crc = u32_at(bytes, cursor + 16).ok_or("ZIP 中央目录损坏")?;
            let compressed = u32_at(bytes, cursor + 20).ok_or("ZIP 中央目录损坏")? as u64;
            let uncompressed = u32_at(bytes, cursor + 24).ok_or("ZIP 中央目录损坏")? as u64;
            let name_len = u16_at(bytes, cursor + 28).ok_or("ZIP 中央目录损坏")? as usize;
            let extra_len = u16_at(bytes, cursor + 30).ok_or("ZIP 中央目录损坏")? as usize;
            let comment_len = u16_at(bytes, cursor + 32).ok_or("ZIP 中央目录损坏")? as usize;
            let local_offset = u32_at(bytes, cursor + 42).ok_or("ZIP 中央目录损坏")? as u64;
            if compressed == 0xffff_ffff
                || uncompressed == 0xffff_ffff
                || local_offset == 0xffff_ffff
            {
                return Err("暂不支持 ZIP64 容器".to_string());
            }
            let name_start = cursor + 46;
            let name_bytes = bytes
                .get(name_start..name_start + name_len)
                .ok_or("ZIP 中央目录损坏")?;
            let name = String::from_utf8_lossy(name_bytes).into_owned();
            parsed.push(ZipEntry {
                name,
                method,
                flags,
                compressed,
                uncompressed,
                crc,
                local_offset,
            });
            cursor = name_start + name_len + extra_len + comment_len;
        }
        Ok(ZipArchive {
            bytes,
            entries: parsed,
        })
    }

    /// Read one entry, verifying its CRC. `max_out` bounds the inflated size.
    fn read(&mut self, name: &str, max_out: usize) -> Result<Vec<u8>, String> {
        let entry = self
            .entries
            .iter()
            .find(|entry| entry.name == name)
            .ok_or_else(|| format!("容器中缺少 {name}"))?;
        if entry.flags & 1 == 1 {
            return Err("文档已加密，无法预览".to_string());
        }
        if entry.uncompressed as usize > max_out {
            return Err(format!(
                "{name} 解压后超过 {} 字节的预览上限",
                max_out
            ));
        }
        let local = entry.local_offset as usize;
        if u32_at(self.bytes, local) != Some(LOCAL_SIG) {
            return Err("ZIP 本地文件头损坏".to_string());
        }
        let name_len = u16_at(self.bytes, local + 26).ok_or("ZIP 本地文件头损坏")? as usize;
        let extra_len = u16_at(self.bytes, local + 28).ok_or("ZIP 本地文件头损坏")? as usize;
        let data_start = local + 30 + name_len + extra_len;
        let data_end = data_start
            .checked_add(entry.compressed as usize)
            .ok_or("ZIP 条目长度非法")?;
        let data = self
            .bytes
            .get(data_start..data_end)
            .ok_or("ZIP 条目数据不完整")?;
        let out = match entry.method {
            0 => data.to_vec(),
            8 => inflate(data, max_out)?,
            other => return Err(format!("不支持的压缩方式 {other}，无法预览")),
        };
        if out.len() as u64 != entry.uncompressed {
            return Err(format!("{name} 解压长度与目录记录不一致"));
        }
        if crc32(&out) != entry.crc {
            return Err(format!("{name} 校验失败，文档可能已损坏"));
        }
        Ok(out)
    }
}

/// CRC-32 (IEEE) of `bytes`.
fn crc32(bytes: &[u8]) -> u32 {
    let mut crc = 0xffff_ffffu32;
    for &byte in bytes {
        crc ^= u32::from(byte);
        for _ in 0..8 {
            let mask = (crc & 1).wrapping_neg();
            crc = (crc >> 1) ^ (0xedb8_8320 & mask);
        }
    }
    !crc
}

// ---- inflate (RFC 1951) ---------------------------------------------------

struct BitReader<'a> {
    data: &'a [u8],
    index: usize,
    acc: u64,
    count: u32,
}

impl<'a> BitReader<'a> {
    fn new(data: &'a [u8]) -> Self {
        BitReader {
            data,
            index: 0,
            acc: 0,
            count: 0,
        }
    }

    fn fill(&mut self) {
        while self.count <= 56 && self.index < self.data.len() {
            self.acc |= u64::from(self.data[self.index]) << self.count;
            self.index += 1;
            self.count += 8;
        }
    }

    fn bits(&mut self, want: u32) -> Result<u32, String> {
        if want == 0 {
            return Ok(0);
        }
        if self.count < want {
            self.fill();
            if self.count < want {
                return Err("压缩数据不完整".to_string());
            }
        }
        let value = (self.acc & ((1u64 << want) - 1)) as u32;
        self.acc >>= want;
        self.count -= want;
        Ok(value)
    }

    fn align(&mut self) {
        let drop = self.count % 8;
        self.acc >>= drop;
        self.count -= drop;
    }

    fn byte(&mut self) -> Result<u8, String> {
        Ok(self.bits(8)? as u8)
    }
}

/// A canonical Huffman decoding table.
struct Huffman {
    counts: [u16; 16],
    symbols: Vec<u16>,
}

impl Huffman {
    fn build(lengths: &[u8]) -> Result<Self, String> {
        let mut counts = [0u16; 16];
        for &length in lengths {
            if length > 15 {
                return Err("Huffman 码长非法".to_string());
            }
            counts[length as usize] += 1;
        }
        // An all-zero table is a legal encoding of "this block never uses
        // these codes"; decoding from it then fails rather than the build.
        let mut left = 1i32;
        for length in 1..16 {
            left <<= 1;
            left -= i32::from(counts[length]);
            if left < 0 {
                return Err("Huffman 表过载".to_string());
            }
        }
        let mut offsets = [0u16; 16];
        for length in 1..15 {
            offsets[length + 1] = offsets[length] + counts[length];
        }
        let mut symbols = vec![0u16; lengths.len()];
        for (symbol, &length) in lengths.iter().enumerate() {
            if length != 0 {
                symbols[offsets[length as usize] as usize] = symbol as u16;
                offsets[length as usize] += 1;
            }
        }
        Ok(Huffman { counts, symbols })
    }

    fn decode(&self, bits: &mut BitReader<'_>) -> Result<u16, String> {
        let mut code = 0i32;
        let mut first = 0i32;
        let mut index = 0i32;
        for length in 1..16 {
            code |= bits.bits(1)? as i32;
            let count = i32::from(self.counts[length]);
            if code - first < count {
                let at = (index + (code - first)) as usize;
                return self
                    .symbols
                    .get(at)
                    .copied()
                    .ok_or_else(|| "Huffman 编码非法".to_string());
            }
            index += count;
            first = (first + count) << 1;
            code <<= 1;
        }
        Err("Huffman 编码非法".to_string())
    }
}

const LENGTH_BASE: [u16; 29] = [
    3, 4, 5, 6, 7, 8, 9, 10, 11, 13, 15, 17, 19, 23, 27, 31, 35, 43, 51, 59, 67, 83, 99, 115, 131,
    163, 195, 227, 258,
];
const LENGTH_EXTRA: [u8; 29] = [
    0, 0, 0, 0, 0, 0, 0, 0, 1, 1, 1, 1, 2, 2, 2, 2, 3, 3, 3, 3, 4, 4, 4, 4, 5, 5, 5, 5, 0,
];
const DISTANCE_BASE: [u16; 30] = [
    1, 2, 3, 4, 5, 7, 9, 13, 17, 25, 33, 49, 65, 97, 129, 193, 257, 385, 513, 769, 1025, 1537,
    2049, 3073, 4097, 6145, 8193, 12289, 16385, 24577,
];
const DISTANCE_EXTRA: [u8; 30] = [
    0, 0, 0, 0, 1, 1, 2, 2, 3, 3, 4, 4, 5, 5, 6, 6, 7, 7, 8, 8, 9, 9, 10, 10, 11, 11, 12, 12, 13,
    13,
];
const CODE_LENGTH_ORDER: [usize; 19] = [
    16, 17, 18, 0, 8, 7, 9, 6, 10, 5, 11, 4, 12, 3, 13, 2, 14, 1, 15,
];

/// Inflate a raw DEFLATE stream, refusing to produce more than `max_out`
/// bytes — a small archive must not expand without bound.
fn inflate(data: &[u8], max_out: usize) -> Result<Vec<u8>, String> {
    let mut bits = BitReader::new(data);
    let mut out: Vec<u8> = Vec::new();
    loop {
        let last = bits.bits(1)? == 1;
        match bits.bits(2)? {
            0 => {
                bits.align();
                let len = u16::from_le_bytes([bits.byte()?, bits.byte()?]);
                let nlen = u16::from_le_bytes([bits.byte()?, bits.byte()?]);
                if len != !nlen {
                    return Err("存储块长度校验失败".to_string());
                }
                for _ in 0..len {
                    out.push(bits.byte()?);
                }
            }
            1 => {
                let mut lengths = [0u8; 288];
                for (symbol, length) in lengths.iter_mut().enumerate() {
                    *length = match symbol {
                        0..=143 => 8,
                        144..=255 => 9,
                        256..=279 => 7,
                        _ => 8,
                    };
                }
                let literals = Huffman::build(&lengths)?;
                let distances = Huffman::build(&[5u8; 30])?;
                inflate_block(&mut bits, &literals, &distances, &mut out, max_out)?;
            }
            2 => {
                let hlit = bits.bits(5)? as usize + 257;
                let hdist = bits.bits(5)? as usize + 1;
                let hclen = bits.bits(4)? as usize + 4;
                let mut code_lengths = [0u8; 19];
                for &position in CODE_LENGTH_ORDER.iter().take(hclen) {
                    code_lengths[position] = bits.bits(3)? as u8;
                }
                let code_table = Huffman::build(&code_lengths)?;
                let mut lengths = vec![0u8; hlit + hdist];
                let mut index = 0;
                while index < lengths.len() {
                    let symbol = code_table.decode(&mut bits)?;
                    match symbol {
                        0..=15 => {
                            lengths[index] = symbol as u8;
                            index += 1;
                        }
                        16 => {
                            if index == 0 {
                                return Err("Huffman 长度重复码非法".to_string());
                            }
                            let previous = lengths[index - 1];
                            let repeat = 3 + bits.bits(2)? as usize;
                            for _ in 0..repeat {
                                if index >= lengths.len() {
                                    return Err("Huffman 长度表越界".to_string());
                                }
                                lengths[index] = previous;
                                index += 1;
                            }
                        }
                        17 => {
                            let repeat = 3 + bits.bits(3)? as usize;
                            index = (index + repeat).min(lengths.len());
                        }
                        18 => {
                            let repeat = 11 + bits.bits(7)? as usize;
                            index = (index + repeat).min(lengths.len());
                        }
                        _ => return Err("Huffman 长度码非法".to_string()),
                    }
                }
                let literals = Huffman::build(&lengths[..hlit])?;
                let distances = Huffman::build(&lengths[hlit..])?;
                inflate_block(&mut bits, &literals, &distances, &mut out, max_out)?;
            }
            _ => return Err("未知的 DEFLATE 块类型".to_string()),
        }
        if out.len() > max_out {
            return Err(format!("解压后超过 {max_out} 字节的预览上限"));
        }
        if last {
            break;
        }
    }
    Ok(out)
}

fn inflate_block(
    bits: &mut BitReader<'_>,
    literals: &Huffman,
    distances: &Huffman,
    out: &mut Vec<u8>,
    max_out: usize,
) -> Result<(), String> {
    loop {
        let symbol = literals.decode(bits)?;
        match symbol {
            0..=255 => out.push(symbol as u8),
            256 => return Ok(()),
            257..=285 => {
                let index = symbol as usize - 257;
                let length = LENGTH_BASE[index] as usize
                    + bits.bits(u32::from(LENGTH_EXTRA[index]))? as usize;
                let distance_symbol = distances.decode(bits)? as usize;
                if distance_symbol >= DISTANCE_BASE.len() {
                    return Err("距离码非法".to_string());
                }
                let distance = DISTANCE_BASE[distance_symbol] as usize
                    + bits.bits(u32::from(DISTANCE_EXTRA[distance_symbol]))? as usize;
                if distance > out.len() {
                    return Err("回溯距离越界".to_string());
                }
                let start = out.len() - distance;
                for offset in 0..length {
                    let byte = out[start + offset];
                    out.push(byte);
                }
            }
            _ => return Err("字面量码非法".to_string()),
        }
        if out.len() > max_out {
            return Err(format!("解压后超过 {max_out} 字节的预览上限"));
        }
    }
}

// ---- document body --------------------------------------------------------

use crate::xml::{attr, cut_text, local_name, scan as scan_xml, XmlEvent};


/// Heading level a paragraph style names, if it names one.
fn heading_level(style: &str) -> Option<u8> {
    let lowered = style.to_ascii_lowercase();
    for prefix in ["heading", "标题"] {
        if let Some(rest) = lowered.strip_prefix(prefix) {
            let digits: String = rest.chars().filter(char::is_ascii_digit).collect();
            if let Ok(level) = digits.parse::<u8>() {
                if (1..=6).contains(&level) {
                    return Some(level);
                }
            }
        }
    }
    None
}

/// Build the preview blocks from a DOCX body part.
fn parse_body(xml: &str, limits: &DocxLimits) -> Result<Vec<DocxBlock>, String> {
    let mut blocks: Vec<DocxBlock> = Vec::new();
    let mut paragraph: Option<ParagraphState> = None;
    let mut table: Option<TableState> = None;
    let mut in_text_run = false;

    for event in scan_xml(xml) {
        match event {
            XmlEvent::Start { name, attrs } => match local_name(&name) {
                "p" => paragraph = Some(ParagraphState::default()),
                "tbl" => table = Some(TableState::default()),
                "tr" => {
                    if let Some(table) = table.as_mut() {
                        table.rows.push(Vec::new());
                    }
                }
                "tc" => {
                    if let Some(table) = table.as_mut() {
                        table.cell = Some(String::new());
                    }
                }
                "pStyle" => {
                    if let Some(paragraph) = paragraph.as_mut() {
                        if let Some(style) = attr(&attrs, "w:val").or_else(|| attr(&attrs, "val")) {
                            paragraph.style = Some(style.to_string());
                        }
                    }
                }
                "numPr" => {
                    if let Some(paragraph) = paragraph.as_mut() {
                        paragraph.list_item = true;
                    }
                }
                "t" => in_text_run = true,
                _ => {}
            },
            XmlEvent::Empty { name, attrs } => match local_name(&name) {
                "tab" => push_text(&mut paragraph, &mut table, "\t"),
                "br" => push_text(&mut paragraph, &mut table, "\n"),
                "pStyle" => {
                    if let Some(paragraph) = paragraph.as_mut() {
                        if let Some(style) = attr(&attrs, "w:val").or_else(|| attr(&attrs, "val")) {
                            paragraph.style = Some(style.to_string());
                        }
                    }
                }
                "numPr" => {
                    if let Some(paragraph) = paragraph.as_mut() {
                        paragraph.list_item = true;
                    }
                }
                _ => {}
            },
            XmlEvent::Text(text) => {
                if in_text_run {
                    push_text(&mut paragraph, &mut table, &text);
                }
            }
            XmlEvent::End { name } => match local_name(&name) {
                "t" => in_text_run = false,
                "p" => {
                    if let Some(state) = paragraph.take() {
                        let text = state.text.trim_end().to_string();
                        if let Some(table) = table.as_mut() {
                            // A paragraph inside a cell belongs to the cell.
                            if let Some(cell) = table.cell.as_mut() {
                                if !cell.is_empty() && !text.is_empty() {
                                    cell.push(' ');
                                }
                                cell.push_str(&text);
                            }
                            continue;
                        }
                        if text.is_empty() {
                            continue;
                        }
                        if blocks.len() >= limits.max_blocks {
                            return Err(format!(
                                "文档超过 {} 个预览单元的上限",
                                limits.max_blocks
                            ));
                        }
                        let text = cut_text(text, limits.max_block_bytes);
                        blocks.push(match (state.style.as_deref().and_then(heading_level), state.list_item) {
                            (Some(level), _) => DocxBlock::Heading { level, text },
                            (None, true) => DocxBlock::ListItem { text },
                            (None, false) => DocxBlock::Paragraph { text },
                        });
                    }
                }
                "tc" => {
                    if let Some(table) = table.as_mut() {
                        if let Some(cell) = table.cell.take() {
                            if let Some(row) = table.rows.last_mut() {
                                row.push(cut_text(cell, limits.max_block_bytes));
                            }
                        }
                    }
                }
                "tbl" => {
                    if let Some(state) = table.take() {
                        if !state.rows.is_empty() {
                            if blocks.len() >= limits.max_blocks {
                                return Err(format!(
                                    "文档超过 {} 个预览单元的上限",
                                    limits.max_blocks
                                ));
                            }
                            blocks.push(DocxBlock::Table { rows: state.rows });
                        }
                    }
                }
                _ => {}
            },
        }
    }
    if blocks.is_empty() {
        return Err("文档正文没有可预览的内容".to_string());
    }
    Ok(blocks)
}

#[derive(Default)]
struct ParagraphState {
    text: String,
    style: Option<String>,
    list_item: bool,
}

#[derive(Default)]
struct TableState {
    rows: Vec<Vec<String>>,
    cell: Option<String>,
}

fn push_text(paragraph: &mut Option<ParagraphState>, table: &mut Option<TableState>, text: &str) {
    if let Some(paragraph) = paragraph.as_mut() {
        paragraph.text.push_str(text);
    } else if let Some(table) = table.as_mut() {
        if let Some(cell) = table.cell.as_mut() {
            cell.push_str(text);
        }
    }
}


/// Archive fixtures, shared by this module's tests and the reading tests
/// that route a container read into a document preview.
#[cfg(test)]
pub(crate) mod fixture {
    use super::{crc32, CENTRAL_SIG, DOCUMENT_PART, EOCD_SIG, LOCAL_SIG};

    /// One archive member, already in its on-disk form.
    pub(crate) struct Member<'a> {
        pub(crate) name: &'a str,
        pub(crate) method: u16,
        pub(crate) data: &'a [u8],
        pub(crate) uncompressed: u32,
        pub(crate) crc: u32,
    }

    pub(crate) fn stored<'a>(name: &'a str, data: &'a [u8]) -> Member<'a> {
        Member {
            name,
            method: 0,
            data,
            uncompressed: data.len() as u32,
            crc: crc32(data),
        }
    }

    pub(crate) fn deflated<'a>(name: &'a str, data: &'a [u8], compressed: &'a [u8]) -> Member<'a> {
        Member {
            name,
            method: 8,
            data: compressed,
            uncompressed: data.len() as u32,
            crc: crc32(data),
        }
    }

    /// Assemble a ZIP archive around already-encoded members.
    pub(crate) fn zip(members: &[Member<'_>]) -> Vec<u8> {
        let mut out = Vec::new();
        let mut directory = Vec::new();
        for member in members {
            let offset = out.len() as u32;
            out.extend_from_slice(&LOCAL_SIG.to_le_bytes());
            out.extend_from_slice(&20u16.to_le_bytes());
            out.extend_from_slice(&0u16.to_le_bytes());
            out.extend_from_slice(&member.method.to_le_bytes());
            out.extend_from_slice(&0u16.to_le_bytes());
            out.extend_from_slice(&0u16.to_le_bytes());
            out.extend_from_slice(&member.crc.to_le_bytes());
            out.extend_from_slice(&(member.data.len() as u32).to_le_bytes());
            out.extend_from_slice(&member.uncompressed.to_le_bytes());
            out.extend_from_slice(&(member.name.len() as u16).to_le_bytes());
            out.extend_from_slice(&0u16.to_le_bytes());
            out.extend_from_slice(member.name.as_bytes());
            out.extend_from_slice(member.data);

            directory.extend_from_slice(&CENTRAL_SIG.to_le_bytes());
            directory.extend_from_slice(&20u16.to_le_bytes());
            directory.extend_from_slice(&20u16.to_le_bytes());
            directory.extend_from_slice(&0u16.to_le_bytes());
            directory.extend_from_slice(&member.method.to_le_bytes());
            directory.extend_from_slice(&0u16.to_le_bytes());
            directory.extend_from_slice(&0u16.to_le_bytes());
            directory.extend_from_slice(&member.crc.to_le_bytes());
            directory.extend_from_slice(&(member.data.len() as u32).to_le_bytes());
            directory.extend_from_slice(&member.uncompressed.to_le_bytes());
            directory.extend_from_slice(&(member.name.len() as u16).to_le_bytes());
            directory.extend_from_slice(&0u16.to_le_bytes());
            directory.extend_from_slice(&0u16.to_le_bytes());
            directory.extend_from_slice(&0u16.to_le_bytes());
            directory.extend_from_slice(&0u16.to_le_bytes());
            directory.extend_from_slice(&0u32.to_le_bytes());
            directory.extend_from_slice(&offset.to_le_bytes());
            directory.extend_from_slice(member.name.as_bytes());
        }
        let directory_offset = out.len() as u32;
        let directory_len = directory.len() as u32;
        out.extend_from_slice(&directory);
        out.extend_from_slice(&EOCD_SIG.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&(members.len() as u16).to_le_bytes());
        out.extend_from_slice(&(members.len() as u16).to_le_bytes());
        out.extend_from_slice(&directory_len.to_le_bytes());
        out.extend_from_slice(&directory_offset.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out
    }

    pub(crate) fn body_xml(body: &str) -> Vec<u8> {
        format!("<?xml version=\"1.0\"?><w:document xmlns:w=\"x\"><w:body>{body}</w:body></w:document>")
            .into_bytes()
    }

    pub(crate) fn document(body: &str) -> Vec<u8> {
        let xml = body_xml(body);
        zip(&[stored(DOCUMENT_PART, &xml)])
    }

}

#[cfg(test)]
mod tests {
    use super::*;
    use super::fixture::*;
    /// `zlib` level 9, raw DEFLATE, fixed Huffman block.
    const FIXED_HELLO: &[u8] = &[
        0xcb, 0x48, 0xcd, 0xc9, 0xc9, 0x57, 0xc8, 0x40, 0x90, 0x5c, 0x00,
    ];
    const HELLO: &str = "hello hello hello\n";

    /// `zlib` level 9, raw DEFLATE, dynamic Huffman block — the shape a real
    /// document body arrives in.
    const DYNAMIC_TEXT: &str = "tffpbutbrnqyzkvuzayfdpvyjvazhodbapovwlwfwgyjlnbbosbkjuzcocuyspbcgcdyjxtuxsjmkabonzqvmpvaalhlbecpaarlaymyqokczlhdpzkusnqtybdgbhlfmaxscftdtaqrouyzbmdtfebagfnvsiguhqzpmbgybbphpgfgssastmcazcabxztyvbjqrtsd";
    const DYNAMIC_STREAM: &[u8] = &[
        0x05, 0xc1, 0x89, 0x81, 0xc4, 0x20, 0x08, 0x00, 0xc0, 0x5a, 0x01, 0x17, 0x3d, 0x5f, 0x0c,
        0x68, 0x02, 0xd5, 0xdf, 0x8c, 0x31, 0x0b, 0x1e, 0xc3, 0x67, 0x6e, 0x8f, 0x76, 0x4f, 0x80,
        0x73, 0x92, 0xeb, 0xf5, 0x42, 0x94, 0x95, 0x10, 0x64, 0xdd, 0xb7, 0xbf, 0xfc, 0x66, 0xaf,
        0x7d, 0x22, 0x2e, 0xc5, 0x56, 0x4f, 0xd0, 0xa2, 0xe3, 0x2a, 0x48, 0x99, 0x92, 0xd7, 0xcf,
        0xce, 0xa7, 0x75, 0x34, 0xc0, 0x35, 0x63, 0xdf, 0x21, 0x17, 0xa0, 0x97, 0x8e, 0x3f, 0x12,
        0x80, 0xa7, 0x83, 0x0f, 0xdf, 0xab, 0x51, 0xf4, 0x92, 0x24, 0xda, 0xd1, 0xb9, 0xcd, 0x31,
        0x65, 0x2c, 0x9d, 0x07, 0x7c, 0x4a, 0x6c, 0xc9, 0x60, 0x3f, 0xeb, 0x78, 0xe0, 0x48, 0xc6,
        0x3f, 0x84, 0xcc, 0xf3, 0xea, 0x5f, 0x3e, 0x65, 0x87, 0x0c, 0xcc, 0x8e, 0x28, 0x45, 0x32,
        0x67, 0x55, 0x50, 0x1b, 0x04, 0x41, 0x80, 0x5f, 0x98, 0x5f, 0xac, 0xfb, 0x31, 0x4d, 0xff,
    ];

    #[test]
    fn routing_needs_both_the_extension_and_the_container_magic() {
        let archive = document("<w:p><w:r><w:t>hi</w:t></w:r></w:p>");
        assert!(routes_to_docx(Path::new("report.docx"), &archive));
        assert!(!routes_to_docx(Path::new("report.txt"), &archive));
        assert!(!routes_to_docx(Path::new("report.docx"), b"plain text"));
    }

    #[test]
    fn paragraphs_headings_lists_and_tables_become_blocks() {
        let body = concat!(
            "<w:p><w:pPr><w:pStyle w:val=\"Heading1\"/></w:pPr>",
            "<w:r><w:t>Report</w:t></w:r></w:p>",
            "<w:p><w:r><w:t>Body &amp; text</w:t></w:r></w:p>",
            "<w:p><w:pPr><w:numPr/></w:pPr><w:r><w:t>First item</w:t></w:r></w:p>",
            "<w:tbl><w:tr><w:tc><w:p><w:r><w:t>a</w:t></w:r></w:p></w:tc>",
            "<w:tc><w:p><w:r><w:t>b</w:t></w:r></w:p></w:tc></w:tr></w:tbl>"
        );
        let parsed = DocxDocument::parse(&document(body), false, &DocxLimits::default());
        assert!(parsed.is_ready(), "{:?}", parsed.status());
        assert_eq!(
            parsed.blocks(),
            &[
                DocxBlock::Heading {
                    level: 1,
                    text: "Report".into()
                },
                DocxBlock::Paragraph {
                    text: "Body & text".into()
                },
                DocxBlock::ListItem {
                    text: "First item".into()
                },
                DocxBlock::Table {
                    rows: vec![vec!["a".into(), "b".into()]]
                },
            ]
        );
        assert_eq!(parsed.text(), "Report\nBody & text\nFirst item\na\tb\n");
    }

    #[test]
    fn a_truncated_container_is_refused_rather_than_half_parsed() {
        let parsed = DocxDocument::parse(
            &document("<w:p><w:r><w:t>hi</w:t></w:r></w:p>"),
            true,
            &DocxLimits::default(),
        );
        assert_eq!(parsed.status(), &DocxStatus::Truncated);
        assert!(parsed.blocks().is_empty());
    }

    #[test]
    fn a_container_without_the_body_part_is_refused_with_a_reason() {
        let archive = zip(&[stored("word/styles.xml", b"<x/>")]);
        let parsed = DocxDocument::parse(&archive, false, &DocxLimits::default());
        assert!(
            matches!(parsed.status(), DocxStatus::Refused(reason) if reason.contains("word/document.xml")),
            "{:?}",
            parsed.status()
        );
    }

    #[test]
    fn a_corrupt_entry_fails_its_crc_instead_of_previewing() {
        let mut archive = document("<w:p><w:r><w:t>hi</w:t></w:r></w:p>");
        let position = archive
            .windows(4)
            .position(|window| window == b"<w:p")
            .expect("the body is in the archive");
        archive[position + 1] = b'x';
        let parsed = DocxDocument::parse(&archive, false, &DocxLimits::default());
        assert!(
            matches!(parsed.status(), DocxStatus::Refused(reason) if reason.contains("校验失败")),
            "{:?}",
            parsed.status()
        );
    }

    #[test]
    fn an_encrypted_entry_is_refused_without_being_inflated() {
        let xml = body_xml("<w:p><w:r><w:t>hi</w:t></w:r></w:p>");
        let mut archive = zip(&[stored(DOCUMENT_PART, &xml)]);
        // Set the encryption bit in the central directory entry's flags.
        let central = archive
            .windows(4)
            .position(|window| window == CENTRAL_SIG.to_le_bytes())
            .expect("a central directory entry");
        archive[central + 8] |= 1;
        let parsed = DocxDocument::parse(&archive, false, &DocxLimits::default());
        assert!(
            matches!(parsed.status(), DocxStatus::Refused(reason) if reason.contains("加密")),
            "{:?}",
            parsed.status()
        );
    }

    #[test]
    fn an_oversized_document_is_refused_with_the_limit_it_crossed() {
        let body = "<w:p><w:r><w:t>hi</w:t></w:r></w:p>".repeat(4);
        let limits = DocxLimits {
            max_blocks: 2,
            ..DocxLimits::default()
        };
        let parsed = DocxDocument::parse(&document(&body), false, &limits);
        assert!(
            matches!(parsed.status(), DocxStatus::Refused(reason) if reason.contains("预览单元")),
            "{:?}",
            parsed.status()
        );
    }

    #[test]
    fn a_long_block_is_cut_and_says_so() {
        let text = "x".repeat(64);
        let body = format!("<w:p><w:r><w:t>{text}</w:t></w:r></w:p>");
        let limits = DocxLimits {
            max_block_bytes: 8,
            ..DocxLimits::default()
        };
        let parsed = DocxDocument::parse(&document(&body), false, &limits);
        assert_eq!(
            parsed.blocks(),
            &[DocxBlock::Paragraph {
                text: "xxxxxxxx…".into()
            }]
        );
    }

    #[test]
    fn a_fixed_huffman_stream_inflates() {
        let out = inflate(FIXED_HELLO, 1024).expect("a fixed block decodes");
        assert_eq!(String::from_utf8(out).unwrap(), HELLO);
    }

    #[test]
    fn a_dynamic_huffman_stream_inflates() {
        let out = inflate(DYNAMIC_STREAM, 4096).expect("a dynamic block decodes");
        assert_eq!(String::from_utf8(out).unwrap(), DYNAMIC_TEXT);
    }

    #[test]
    fn a_stored_deflate_block_round_trips() {
        // BFINAL=1, BTYPE=00, LEN=5, NLEN=~5, then the bytes.
        let stream = [0x01, 0x05, 0x00, 0xfa, 0xff, b'h', b'e', b'l', b'l', b'o'];
        assert_eq!(inflate(&stream, 64).unwrap(), b"hello");
    }

    #[test]
    fn inflate_refuses_to_expand_past_its_output_cap() {
        assert!(
            inflate(DYNAMIC_STREAM, 16).is_err(),
            "an archive bomb must not expand past the cap"
        );
    }

    #[test]
    fn a_deflated_body_part_is_inflated_and_parsed() {
        // `zlib` level 9 over DEFLATED_BODY, a fixed-Huffman block.
        const DEFLATED_BODY: &str = "<?xml version=\"1.0\"?><w:document xmlns:w=\"x\"><w:body><w:p><w:pPr><w:pStyle w:val=\"Heading1\"/></w:pPr><w:r><w:t>Report</w:t></w:r></w:p><w:p><w:r><w:t>Body &amp; text</w:t></w:r></w:p></w:body></w:document>";
        const DEFLATED_STREAM: &[u8] = &[
            0xb3, 0xb1, 0xaf, 0xc8, 0xcd, 0x51, 0x28, 0x4b, 0x2d, 0x2a, 0xce, 0xcc, 0xcf, 0xb3,
            0x55, 0x32, 0xd4, 0x33, 0x50, 0xb2, 0xb7, 0xb3, 0x29, 0xb7, 0x4a, 0xc9, 0x4f, 0x2e,
            0xcd, 0x4d, 0xcd, 0x2b, 0x51, 0x00, 0x4a, 0xe7, 0x15, 0x5b, 0x95, 0xdb, 0x2a, 0x55,
            0x28, 0x81, 0xc4, 0x93, 0xf2, 0x53, 0x2a, 0x41, 0x74, 0x01, 0x98, 0x08, 0x28, 0x02,
            0x53, 0xc1, 0x25, 0x95, 0x39, 0xa9, 0x0a, 0xe5, 0x56, 0x65, 0x89, 0x39, 0xb6, 0x4a,
            0x1e, 0xa9, 0x89, 0x29, 0x99, 0x79, 0xe9, 0x86, 0x4a, 0xfa, 0x76, 0x36, 0xfa, 0x70,
            0x35, 0x60, 0xa2, 0xc4, 0x2e, 0x28, 0xb5, 0x20, 0xbf, 0xa8, 0x04, 0x24, 0x5e, 0x02,
            0x96, 0x2d, 0x82, 0xa8, 0x81, 0x9b, 0x08, 0x55, 0xe6, 0x04, 0xb4, 0x45, 0x41, 0x2d,
            0x31, 0xb7, 0xc0, 0x5a, 0xa1, 0x24, 0xb5, 0x02, 0x9b, 0x7a, 0x7d, 0x98, 0x53, 0xf4,
            0x11, 0x6e, 0xb5, 0x03, 0x00,
        ];
        let member = deflated(DOCUMENT_PART, DEFLATED_BODY.as_bytes(), DEFLATED_STREAM);
        let parsed = DocxDocument::parse(&zip(&[member]), false, &DocxLimits::default());
        assert!(parsed.is_ready(), "{:?}", parsed.status());
        assert_eq!(
            parsed.blocks(),
            &[
                DocxBlock::Heading {
                    level: 1,
                    text: "Report".into()
                },
                DocxBlock::Paragraph {
                    text: "Body & text".into()
                },
            ]
        );
    }

    #[test]
    fn an_entry_whose_length_disagrees_with_the_directory_is_refused() {
        let xml = body_xml("<w:p><w:r><w:t>hi</w:t></w:r></w:p>");
        let mut member = stored(DOCUMENT_PART, &xml);
        member.uncompressed += 1;
        let parsed = DocxDocument::parse(&zip(&[member]), false, &DocxLimits::default());
        assert!(
            matches!(parsed.status(), DocxStatus::Refused(reason) if reason.contains("不一致")),
            "{:?}",
            parsed.status()
        );
    }

    #[test]
    fn crc32_matches_the_known_check_value() {
        assert_eq!(crc32(b"123456789"), 0xcbf4_3926);
    }

    #[test]
    fn an_entity_encoded_body_decodes_to_the_text_a_reader_sees() {
        let body = "<w:p><w:r><w:t>a &lt; b &#65;</w:t></w:r></w:p>";
        let parsed = DocxDocument::parse(&document(body), false, &DocxLimits::default());
        assert_eq!(
            parsed.blocks(),
            &[DocxBlock::Paragraph {
                text: "a < b A".into()
            }]
        );
    }

    #[test]
    fn preserved_spacing_inside_a_text_run_survives() {
        let body = concat!(
            "<w:p><w:r><w:t xml:space=\"preserve\">a </w:t></w:r>",
            "<w:r><w:t>b</w:t></w:r></w:p>"
        );
        let parsed = DocxDocument::parse(&document(body), false, &DocxLimits::default());
        assert_eq!(
            parsed.blocks(),
            &[DocxBlock::Paragraph {
                text: "a b".into()
            }]
        );
    }

    #[test]
    fn tabs_and_breaks_inside_a_run_become_whitespace() {
        let body = "<w:p><w:r><w:t>a</w:t><w:tab/><w:t>b</w:t><w:br/><w:t>c</w:t></w:r></w:p>";
        let parsed = DocxDocument::parse(&document(body), false, &DocxLimits::default());
        assert_eq!(
            parsed.blocks(),
            &[DocxBlock::Paragraph {
                text: "a\tb\nc".into()
            }]
        );
    }

    #[test]
    fn a_body_with_nothing_to_show_is_refused_with_a_reason() {
        let parsed = DocxDocument::parse(&document(""), false, &DocxLimits::default());
        assert!(
            matches!(parsed.status(), DocxStatus::Refused(reason) if reason.contains("没有可预览")),
            "{:?}",
            parsed.status()
        );
    }
}
