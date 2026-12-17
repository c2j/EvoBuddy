//! Artifact V2: structured previews for CSV and JSON.
//!
//! Both previews are built from the bytes a [`crate::reading::Snapshot`]
//! already holds — never from a second read of the disk — so a structured
//! view can only ever show what the reading actually read. Everything here is
//! pure: no GTK, no IO, no decoder.
//!
//! Two rules shape the module:
//!
//! - **Large input is rendered on demand.** Parsing stops at a hard limit and
//!   says so; the caller asks for a window of rows (or a fold state) instead of
//!   receiving a fully materialised view. An over-limit input keeps what was
//!   parsed and carries the reason — never a blank.
//! - **Truncated input is never presented as complete.** A snapshot cut by
//!   the read cap parses into a partial table/tree whose status says the tail
//!   was never read; a JSON document that no longer parses because the tail is
//!   missing reports exactly that.

use std::collections::BTreeSet;
use std::path::Path;

/// Which structured preview a path earns. Extension-driven on purpose: a
/// `.csv` that is not CSV-shaped still lands here and fails with a reason
/// instead of silently falling back to plain text.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum StructuredKind {
    Csv,
    Json,
}

/// The structured kind a path earns, or `None` for plain text/code.
pub fn kind_for_path(path: &Path) -> Option<StructuredKind> {
    let extension = path.extension()?.to_str()?.to_ascii_lowercase();
    match extension.as_str() {
        "csv" | "tsv" => Some(StructuredKind::Csv),
        "json" => Some(StructuredKind::Json),
        _ => None,
    }
}

/// Hard parse limits. They bound the work a single preview can cost; an
/// input past a limit keeps what was parsed plus an explicit reason.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Limits {
    /// Body rows parsed for a CSV table.
    pub max_rows: usize,
    /// Columns kept per row; wider rows are cut and reported.
    pub max_columns: usize,
    /// Bytes kept per cell; longer cells are cut and reported.
    pub max_cell_bytes: usize,
    /// Nodes built for a JSON tree.
    pub max_nodes: usize,
    /// Depth descended into; deeper nodes are not built.
    pub max_depth: usize,
    /// Bytes of a scalar kept for its preview line.
    pub max_preview_bytes: usize,
}

impl Default for Limits {
    fn default() -> Self {
        Limits {
            max_rows: 20_000,
            max_columns: 256,
            max_cell_bytes: 8 * 1024,
            max_nodes: 20_000,
            max_depth: 64,
            max_preview_bytes: 512,
        }
    }
}

/// Why a structured preview is not simply "ready". Every variant has words —
/// the panel never shows a blank for a file it cannot structure.
#[derive(Clone, PartialEq, Eq, Debug)]
pub enum StructuredStatus {
    /// Everything the snapshot holds was parsed within the limits.
    Ready,
    /// The snapshot itself was cut by the read cap: the tail was never read,
    /// so the structure below it is unknown.
    Truncated,
    /// A parse limit stopped the work; the reason says which.
    OverLimit(String),
    /// The bytes are not the format they claim; the reason says why.
    Invalid(String),
}

impl StructuredStatus {
    pub fn label(&self) -> &'static str {
        match self {
            StructuredStatus::Ready => "Ready",
            StructuredStatus::Truncated => "预览已截断",
            StructuredStatus::OverLimit(_) => "超出结构化上限",
            StructuredStatus::Invalid(_) => "无法解析",
        }
    }

    /// The full one-line state: label plus reason when there is one.
    pub fn detail(&self) -> String {
        match self {
            StructuredStatus::Ready => "Ready".to_string(),
            StructuredStatus::Truncated => {
                "预览已截断：只解析了已读取的部分，文件尾部未读取".to_string()
            }
            StructuredStatus::OverLimit(reason) => format!("超出结构化上限：{reason}"),
            StructuredStatus::Invalid(reason) => format!("无法解析：{reason}"),
        }
    }
}

/// How the first row is treated.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum HeaderMode {
    /// Detect: see [`CsvTable::header_detected`].
    Auto,
    /// The user said the first row is a header.
    FirstRow,
    /// The user said it is data.
    None,
}

/// Whether a cell reads as a number — the shape signal header detection uses.
fn looks_numeric(cell: &str) -> bool {
    let trimmed = cell.trim();
    if trimmed.is_empty() {
        return false;
    }
    let body = trimmed
        .strip_prefix(['-', '+'])
        .unwrap_or(trimmed)
        .replace('_', "");
    let body = body.strip_suffix('%').unwrap_or(&body);
    body.parse::<f64>().is_ok()
}

/// One parsed CSV table.
///
/// `first_row` is kept apart from `body` so switching [`HeaderMode`] never
/// re-parses: the first row is either a header or the first body row.
#[derive(Clone, Debug)]
pub struct CsvTable {
    first_row: Vec<String>,
    body: Vec<Vec<String>>,
    columns: usize,
    header_mode: HeaderMode,
    detected_header: bool,
    truncated_input: bool,
    over_limit: Option<String>,
    /// Rows whose width differed from the table's; padded to `columns`.
    ragged_rows: usize,
    /// Cells cut at `max_cell_bytes`.
    cut_cells: usize,
}

impl CsvTable {
    /// Parse `text`, which is the snapshot's bytes as UTF-8. `truncated`
    /// says the snapshot was cut by the read cap.
    pub fn parse(text: &str, truncated: bool, limits: &Limits) -> CsvTable {
        let mut rows: Vec<Vec<String>> = Vec::new();
        let mut over_limit: Option<String> = None;
        let mut cut_cells = 0usize;
        let mut columns = 0usize;

        let mut parser = CsvParser::new(text, limits.max_cell_bytes);
        while let Some(row) = parser.next_row() {
            if rows.len() >= limits.max_rows {
                over_limit = Some(format!(
                    "只解析了前 {} 行，其余行未渲染",
                    limits.max_rows
                ));
                break;
            }
            let mut kept = row;
            if kept.len() > limits.max_columns {
                kept.truncate(limits.max_columns);
                over_limit.get_or_insert_with(|| {
                    format!("列数超过 {}，多余的列未渲染", limits.max_columns)
                });
            }
            cut_cells += parser.cut_cells_in_last_row;
            columns = columns.max(kept.len());
            rows.push(kept);
        }
        if parser.hit_cell_limit && over_limit.is_none() {
            over_limit = Some(format!(
                "单元格超过 {} 字节的部分已截断",
                limits.max_cell_bytes
            ));
        }

        let ragged_rows = rows.iter().filter(|row| row.len() != columns).count();
        let mut first_row = rows.first().cloned().unwrap_or_default();
        let mut body: Vec<Vec<String>> = rows.into_iter().skip(1).collect();
        // Ragged rows are padded, never dropped: a short row still shows its
        // cells, the missing ones simply read as empty.
        for row in std::iter::once(&mut first_row).chain(body.iter_mut()) {
            if row.len() < columns {
                row.resize(columns, String::new());
            }
        }

        let mut table = CsvTable {
            first_row,
            body,
            columns,
            header_mode: HeaderMode::Auto,
            detected_header: false,
            truncated_input: truncated,
            over_limit,
            ragged_rows,
            cut_cells,
        };
        table.detected_header = table.detect_header();
        table
    }

    /// Header detection, deliberately conservative: the first row is a header
    /// only when every cell is non-empty, unique, and none of them reads as a
    /// number. Anything else is data until the user says otherwise
    /// ([`Self::set_header_mode`]).
    fn detect_header(&self) -> bool {
        if self.body.is_empty() || self.first_row.is_empty() {
            return false;
        }
        if self.first_row.iter().any(|cell| cell.trim().is_empty()) {
            return false;
        }
        let mut seen: BTreeSet<String> = BTreeSet::new();
        for cell in &self.first_row {
            if !seen.insert(cell.trim().to_ascii_lowercase()) {
                return false;
            }
        }
        !self.first_row.iter().any(|cell| looks_numeric(cell))
    }

    /// Override detection. `Auto` restores the detected answer.
    pub fn set_header_mode(&mut self, mode: HeaderMode) {
        self.header_mode = mode;
    }

    pub fn header_mode(&self) -> HeaderMode {
        self.header_mode
    }

    /// Whether detection alone would call the first row a header.
    pub fn header_detected(&self) -> bool {
        self.detected_header
    }

    /// The header row, when the current mode treats the first row as one.
    pub fn header(&self) -> Option<&[String]> {
        let as_header = match self.header_mode {
            HeaderMode::Auto => self.detected_header,
            HeaderMode::FirstRow => true,
            HeaderMode::None => false,
        };
        as_header.then_some(self.first_row.as_slice())
    }

    /// Every parsed row in file order, header included.
    pub fn all_rows(&self) -> Vec<&[String]> {
        std::iter::once(self.first_row.as_slice())
            .chain(self.body.iter().map(|row| row.as_slice()))
            .collect()
    }

    /// Rows as the table shows them: the header (when it is one) is not part
    /// of the body, and a data first row is.
    pub fn body_rows(&self) -> Vec<&[String]> {
        if self.header().is_some() {
            self.body.iter().map(|row| row.as_slice()).collect()
        } else {
            self.all_rows()
        }
    }

    /// A window of body rows — on-demand rendering. Out-of-range offsets
    /// yield an empty window instead of panicking.
    pub fn window(&self, offset: usize, len: usize) -> Vec<&[String]> {
        self.body_rows()
            .into_iter()
            .skip(offset)
            .take(len)
            .collect()
    }

    /// Body row count as displayed.
    pub fn row_count(&self) -> usize {
        self.body_rows().len()
    }

    pub fn columns(&self) -> usize {
        self.columns
    }

    /// Rows whose width differed from the table's (padded, not dropped).
    pub fn ragged_rows(&self) -> usize {
        self.ragged_rows
    }

    /// Cells cut at the cell byte limit.
    pub fn cut_cells(&self) -> usize {
        self.cut_cells
    }

    /// Case-insensitive substring search over body rows. Returns the body row
    /// indices that match, in display order; an empty query matches nothing.
    pub fn search(&self, query: &str) -> Vec<usize> {
        let needle = query.trim().to_ascii_lowercase();
        if needle.is_empty() {
            return Vec::new();
        }
        self.body_rows()
            .iter()
            .enumerate()
            .filter(|(_, row)| {
                row.iter()
                    .any(|cell| cell.to_ascii_lowercase().contains(&needle))
            })
            .map(|(index, _)| index)
            .collect()
    }

    /// Columns of one body row that match `query`.
    pub fn matching_columns(&self, row: usize, query: &str) -> Vec<usize> {
        let needle = query.trim().to_ascii_lowercase();
        if needle.is_empty() {
            return Vec::new();
        }
        self.body_rows()
            .get(row)
            .map(|row| {
                row.iter()
                    .enumerate()
                    .filter(|(_, cell)| cell.to_ascii_lowercase().contains(&needle))
                    .map(|(column, _)| column)
                    .collect()
            })
            .unwrap_or_default()
    }

    pub fn status(&self) -> StructuredStatus {
        if let Some(reason) = &self.over_limit {
            return StructuredStatus::OverLimit(reason.clone());
        }
        if self.truncated_input {
            return StructuredStatus::Truncated;
        }
        StructuredStatus::Ready
    }
}

/// Minimal RFC 4180 reader: quoted fields, `""` escapes, CRLF/LF/CR row
/// endings, and a hard cell byte cap that reports rather than truncating
/// silently.
struct CsvParser<'a> {
    chars: std::str::Chars<'a>,
    peeked: Option<char>,
    cell_limit: usize,
    hit_cell_limit: bool,
    cut_cells_in_last_row: usize,
}

impl<'a> CsvParser<'a> {
    fn new(text: &'a str, cell_limit: usize) -> Self {
        CsvParser {
            chars: text.chars(),
            peeked: None,
            cell_limit,
            hit_cell_limit: false,
            cut_cells_in_last_row: 0,
        }
    }

    fn next_char(&mut self) -> Option<char> {
        if let Some(ch) = self.peeked.take() {
            return Some(ch);
        }
        self.chars.next()
    }

    fn peek(&mut self) -> Option<char> {
        if self.peeked.is_none() {
            self.peeked = self.chars.next();
        }
        self.peeked
    }

    /// One row, or `None` at end of input. A trailing newline does not
    /// produce an empty final row.
    fn next_row(&mut self) -> Option<Vec<String>> {
        self.cut_cells_in_last_row = 0;
        if self.peek().is_none() {
            return None;
        }
        let mut row = Vec::new();
        loop {
            let mut cell = String::new();
            let mut cut = false;
            if self.peek() == Some('"') {
                self.next_char();
                loop {
                    match self.next_char() {
                        Some('"') => {
                            if self.peek() == Some('"') {
                                self.next_char();
                                cell.push('"');
                            } else {
                                break;
                            }
                        }
                        Some(ch) => {
                            if cell.len() + ch.len_utf8() > self.cell_limit {
                                cut = true;
                                self.hit_cell_limit = true;
                            } else {
                                cell.push(ch);
                            }
                        }
                        None => break,
                    }
                }
                // Anything between the closing quote and the separator is not
                // part of the field; it is consumed so a stray character does
                // not split the row.
                while let Some(ch) = self.peek() {
                    if ch == ',' || ch == '\n' || ch == '\r' {
                        break;
                    }
                    self.next_char();
                }
            } else {
                while let Some(ch) = self.peek() {
                    if ch == ',' || ch == '\n' || ch == '\r' {
                        break;
                    }
                    self.next_char();
                    if cell.len() + ch.len_utf8() > self.cell_limit {
                        cut = true;
                        self.hit_cell_limit = true;
                    } else {
                        cell.push(ch);
                    }
                }
            }
            if cut {
                self.cut_cells_in_last_row += 1;
            }
            row.push(cell);
            match self.next_char() {
                Some(',') => continue,
                Some('\r') => {
                    if self.peek() == Some('\n') {
                        self.next_char();
                    }
                    return Some(row);
                }
                Some('\n') => return Some(row),
                Some(_) => continue,
                None => return Some(row),
            }
        }
    }
}

/// What a JSON node is.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum JsonKind {
    Object,
    Array,
    String,
    Number,
    Bool,
    Null,
}

impl JsonKind {
    pub fn label(self) -> &'static str {
        match self {
            JsonKind::Object => "object",
            JsonKind::Array => "array",
            JsonKind::String => "string",
            JsonKind::Number => "number",
            JsonKind::Bool => "bool",
            JsonKind::Null => "null",
        }
    }
}

/// One node of a [`JsonTree`].
#[derive(Clone, Debug)]
pub struct JsonNode {
    /// Stable path, e.g. `$.users[0].name` — the fold key.
    pub path: String,
    /// Object key or array index label.
    pub key: Option<String>,
    pub depth: usize,
    pub kind: JsonKind,
    /// Scalar value, or a container summary (`{ 3 keys }`).
    pub preview: String,
    pub parent: Option<usize>,
    pub children: Vec<usize>,
}

/// A row the panel paints for a JSON tree.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct JsonRow {
    pub path: String,
    pub depth: usize,
    pub label: String,
    pub value: String,
    pub kind: JsonKind,
    pub collapsible: bool,
    pub collapsed: bool,
}

/// Which containers are folded. Paths are [`JsonNode::path`] values.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Folds {
    collapsed: BTreeSet<String>,
}

impl Folds {
    pub fn toggle(&mut self, path: &str) {
        if !self.collapsed.remove(path) {
            self.collapsed.insert(path.to_string());
        }
    }

    pub fn is_collapsed(&self, path: &str) -> bool {
        self.collapsed.contains(path)
    }

    pub fn collapse_all(&mut self, paths: impl IntoIterator<Item = String>) {
        self.collapsed.extend(paths);
    }

    pub fn expand_all(&mut self) {
        self.collapsed.clear();
    }

    pub fn len(&self) -> usize {
        self.collapsed.len()
    }

    pub fn is_empty(&self) -> bool {
        self.collapsed.is_empty()
    }
}

/// A parsed JSON document as a foldable tree. The original text is kept so
/// the panel can switch between the tree and 原文 without a second read.
#[derive(Clone, Debug)]
pub struct JsonTree {
    nodes: Vec<JsonNode>,
    raw: String,
    status: StructuredStatus,
}

impl JsonTree {
    pub fn parse(text: &str, truncated: bool, limits: &Limits) -> JsonTree {
        let mut tree = JsonTree {
            nodes: Vec::new(),
            raw: text.to_string(),
            status: StructuredStatus::Ready,
        };
        let value: serde_json::Value = match serde_json::from_str(text) {
            Ok(value) => value,
            Err(error) => {
                tree.status = if truncated {
                    StructuredStatus::Truncated
                } else {
                    StructuredStatus::Invalid(format!("不是合法的 JSON（{error}）"))
                };
                return tree;
            }
        };
        let mut over_limit: Option<String> = None;
        tree.build_node(&value, "$".to_string(), None, 0, limits, &mut over_limit);
        tree.status = match over_limit {
            Some(reason) => StructuredStatus::OverLimit(reason),
            None if truncated => StructuredStatus::Truncated,
            None => StructuredStatus::Ready,
        };
        tree
    }

    fn build_node(
        &mut self,
        value: &serde_json::Value,
        path: String,
        key: Option<String>,
        depth: usize,
        limits: &Limits,
        over_limit: &mut Option<String>,
    ) -> Option<usize> {
        if depth > limits.max_depth {
            *over_limit = Some(format!("层级超过 {}，更深的节点未展开", limits.max_depth));
            return None;
        }
        if self.nodes.len() >= limits.max_nodes {
            *over_limit = Some(format!("节点超过 {}，其余节点未展开", limits.max_nodes));
            return None;
        }
        let (kind, preview) = match value {
            serde_json::Value::Object(map) => (
                JsonKind::Object,
                format!("{{ {} keys }}", map.len()),
            ),
            serde_json::Value::Array(items) => {
                (JsonKind::Array, format!("[ {} items ]", items.len()))
            }
            serde_json::Value::String(text) => (JsonKind::String, preview_of(text, limits)),
            serde_json::Value::Number(number) => (JsonKind::Number, number.to_string()),
            serde_json::Value::Bool(flag) => (JsonKind::Bool, flag.to_string()),
            serde_json::Value::Null => (JsonKind::Null, "null".to_string()),
        };
        let index = self.nodes.len();
        self.nodes.push(JsonNode {
            path: path.clone(),
            key,
            depth,
            kind,
            preview,
            parent: None,
            children: Vec::new(),
        });
        let children: Vec<(String, &serde_json::Value)> = match value {
            serde_json::Value::Object(map) => map
                .iter()
                .map(|(key, value)| (format!(".{key}"), value))
                .collect(),
            serde_json::Value::Array(items) => items
                .iter()
                .enumerate()
                .map(|(position, value)| (format!("[{position}]"), value))
                .collect(),
            _ => Vec::new(),
        };
        for (suffix, child) in children {
            let child_path = format!("{path}{suffix}");
            let child_key = suffix
                .strip_prefix('.')
                .map(|key| key.to_string())
                .or_else(|| {
                    suffix
                        .strip_prefix('[')
                        .and_then(|rest| rest.strip_suffix(']'))
                        .map(|index| index.to_string())
                });
            if let Some(child_index) =
                self.build_node(child, child_path, child_key, depth + 1, limits, over_limit)
            {
                self.nodes[child_index].parent = Some(index);
                self.nodes[index].children.push(child_index);
            }
        }
        Some(index)
    }

    /// The nodes, in document order.
    pub fn nodes(&self) -> &[JsonNode] {
        &self.nodes
    }

    /// Rows visible under `folds`, in document order.
    pub fn rows(&self, folds: &Folds) -> Vec<JsonRow> {
        let mut rows = Vec::new();
        if self.nodes.is_empty() {
            return rows;
        }
        self.push_row(0, folds, &mut rows);
        rows
    }

    fn push_row(&self, index: usize, folds: &Folds, rows: &mut Vec<JsonRow>) {
        let node = &self.nodes[index];
        let collapsed = folds.is_collapsed(&node.path);
        rows.push(JsonRow {
            path: node.path.clone(),
            depth: node.depth,
            label: node.key.clone().unwrap_or_else(|| "$".to_string()),
            value: node.preview.clone(),
            kind: node.kind,
            collapsible: !node.children.is_empty(),
            collapsed,
        });
        if collapsed {
            return;
        }
        for child in &node.children {
            self.push_row(*child, folds, rows);
        }
    }

    /// The original snapshot text, for the 原文 toggle.
    pub fn raw(&self) -> &str {
        &self.raw
    }

    pub fn status(&self) -> &StructuredStatus {
        &self.status
    }

    pub fn node_count(&self) -> usize {
        self.nodes.len()
    }
}

fn preview_of(text: &str, limits: &Limits) -> String {
    let mut out = String::new();
    for ch in text.chars() {
        if out.len() + ch.len_utf8() > limits.max_preview_bytes {
            out.push('…');
            return out;
        }
        out.push(ch);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn csv(text: &str) -> CsvTable {
        CsvTable::parse(text, false, &Limits::default())
    }

    #[test]
    fn header_is_detected_and_can_be_overridden() {
        let table = csv("name,age\nada,36\ngrace,45\n");
        assert!(table.header_detected());
        assert_eq!(
            table.header().map(|row| row.to_vec()),
            Some(vec!["name".to_string(), "age".to_string()])
        );
        assert_eq!(table.row_count(), 2);

        // The user's override wins over detection, and never re-parses.
        let mut overridden = table.clone();
        overridden.set_header_mode(HeaderMode::None);
        assert!(overridden.header().is_none());
        assert_eq!(overridden.row_count(), 3, "the first row becomes data");

        let mut forced = table.clone();
        forced.set_header_mode(HeaderMode::FirstRow);
        assert!(forced.header().is_some());
    }

    #[test]
    fn a_numeric_first_row_is_data_not_a_header() {
        let table = csv("1,2\n3,4\n");
        assert!(!table.header_detected());
        assert!(table.header().is_none());
        assert_eq!(table.row_count(), 2);
    }

    #[test]
    fn quoted_fields_keep_commas_newlines_and_escaped_quotes() {
        let table = csv("a,b\n\"x, y\",\"line1\nline2\"\n\"say \"\"hi\"\"\",z\n");
        let rows = table.body_rows();
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0][0], "x, y");
        assert_eq!(rows[0][1], "line1\nline2");
        assert_eq!(rows[1][0], "say \"hi\"");
    }

    #[test]
    fn ragged_rows_are_padded_not_dropped() {
        let table = csv("a,b,c\n1,2\n");
        assert_eq!(table.columns(), 3);
        assert_eq!(table.ragged_rows(), 1);
        let rows = table.body_rows();
        assert_eq!(rows[0].len(), 3);
        assert_eq!(rows[0][2], "");
    }

    #[test]
    fn crlf_and_a_trailing_newline_do_not_add_a_row() {
        let table = csv("a,b\r\n1,2\r\n");
        assert_eq!(table.all_rows().len(), 2);
        assert_eq!(table.row_count(), 1);
    }

    #[test]
    fn search_is_case_insensitive_and_reports_rows_and_columns() {
        let table = csv("name,city\nAda,London\nGrace,New York\n");
        assert_eq!(table.search("ADA"), vec![0]);
        assert_eq!(table.search("new"), vec![1]);
        assert_eq!(table.search(""), Vec::<usize>::new());
        assert_eq!(table.matching_columns(1, "new"), vec![1]);
        assert_eq!(table.matching_columns(0, "zzz"), Vec::<usize>::new());
    }

    #[test]
    fn windows_render_on_demand_and_never_panic_out_of_range() {
        let table = csv("n\n1\n2\n3\n4\n");
        assert_eq!(table.window(0, 2).len(), 2);
        assert_eq!(table.window(3, 10).len(), 1);
        assert!(table.window(99, 10).is_empty());
    }

    #[test]
    fn a_truncated_snapshot_is_never_reported_ready() {
        let table = CsvTable::parse("a,b\n1,2\n", true, &Limits::default());
        assert_eq!(table.status(), StructuredStatus::Truncated);
        assert!(table.status().detail().contains("截断"));
    }

    #[test]
    fn row_and_column_limits_report_instead_of_going_blank() {
        let limits = Limits {
            max_rows: 2,
            max_columns: 1,
            max_cell_bytes: 4,
            ..Limits::default()
        };
        let table = CsvTable::parse("a,b\nlongvalue,2\n3,4\n5,6\n", false, &limits);
        assert!(matches!(table.status(), StructuredStatus::OverLimit(_)));
        assert_eq!(table.columns(), 1, "extra columns are cut, not dropped");
        // The row cap counts parsed rows, header included: two rows parsed,
        // one of them the header.
        assert_eq!(table.row_count(), 1, "extra rows are cut, not dropped");
        assert!(table.cut_cells() > 0);
        assert!(table.status().detail().contains("上限"));
    }

    #[test]
    fn json_builds_a_foldable_tree_and_keeps_the_raw_text() {
        let text = r#"{"users":[{"name":"ada"},{"name":"grace"}],"n":2}"#;
        let tree = JsonTree::parse(text, false, &Limits::default());
        assert_eq!(tree.status(), &StructuredStatus::Ready);
        assert_eq!(tree.raw(), text);

        let mut folds = Folds::default();
        let rows = tree.rows(&folds);
        assert_eq!(rows[0].path, "$");
        assert_eq!(rows[0].kind, JsonKind::Object);
        assert!(rows.iter().any(|row| row.path == "$.users[0].name"));

        // Folding a container hides everything below it.
        folds.toggle("$.users");
        let folded = tree.rows(&folds);
        assert!(!folded.iter().any(|row| row.path == "$.users[0].name"));
        assert!(folded
            .iter()
            .any(|row| row.path == "$.users" && row.collapsed));

        // Toggling back restores the subtree.
        folds.toggle("$.users");
        assert_eq!(tree.rows(&folds).len(), rows.len());
    }

    #[test]
    fn json_scalars_carry_their_kind_and_preview() {
        let tree = JsonTree::parse(
            r#"{"s":"hi","n":1.5,"b":true,"z":null}"#,
            false,
            &Limits::default(),
        );
        let rows = tree.rows(&Folds::default());
        let by_path = |path: &str| {
            rows.iter()
                .find(|row| row.path == path)
                .unwrap_or_else(|| panic!("missing {path}"))
                .clone()
        };
        assert_eq!(by_path("$.s").kind, JsonKind::String);
        assert_eq!(by_path("$.s").value, "hi");
        assert_eq!(by_path("$.n").kind, JsonKind::Number);
        assert_eq!(by_path("$.b").kind, JsonKind::Bool);
        assert_eq!(by_path("$.z").kind, JsonKind::Null);
    }

    #[test]
    fn a_long_scalar_preview_is_cut_with_a_marker() {
        let limits = Limits {
            max_preview_bytes: 4,
            ..Limits::default()
        };
        let tree = JsonTree::parse(r#"{"s":"abcdefgh"}"#, false, &limits);
        let row = tree
            .rows(&Folds::default())
            .into_iter()
            .find(|row| row.path == "$.s")
            .expect("scalar row");
        assert_eq!(row.value, "abcd…");
    }

    #[test]
    fn invalid_json_reports_a_reason_and_a_truncated_one_says_so() {
        let invalid = JsonTree::parse("{not json", false, &Limits::default());
        assert!(matches!(invalid.status(), StructuredStatus::Invalid(_)));
        assert!(invalid.rows(&Folds::default()).is_empty());
        assert_eq!(invalid.raw(), "{not json");

        let truncated = JsonTree::parse(r#"{"a":1,"b":"#, true, &Limits::default());
        assert_eq!(truncated.status(), &StructuredStatus::Truncated);
        assert!(truncated.status().detail().contains("截断"));
    }

    #[test]
    fn json_depth_and_node_limits_report_instead_of_going_blank() {
        let deep = format!("{}{}", "[".repeat(10), "]".repeat(10));
        let limits = Limits {
            max_depth: 3,
            ..Limits::default()
        };
        let tree = JsonTree::parse(&deep, false, &limits);
        assert!(matches!(tree.status(), StructuredStatus::OverLimit(_)));
        assert!(tree.node_count() > 0, "what was parsed is still shown");

        let node_limits = Limits {
            max_nodes: 2,
            ..Limits::default()
        };
        let wide = JsonTree::parse(r#"{"a":1,"b":2,"c":3}"#, false, &node_limits);
        assert!(matches!(wide.status(), StructuredStatus::OverLimit(_)));
    }

    #[test]
    fn kind_is_extension_driven() {
        assert_eq!(kind_for_path(Path::new("a/b.csv")), Some(StructuredKind::Csv));
        assert_eq!(kind_for_path(Path::new("a/b.TSV")), Some(StructuredKind::Csv));
        assert_eq!(
            kind_for_path(Path::new("a/b.json")),
            Some(StructuredKind::Json)
        );
        assert_eq!(kind_for_path(Path::new("a/b.md")), None);
        assert_eq!(kind_for_path(Path::new("a/b")), None);
    }
}
