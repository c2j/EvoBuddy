//! Artifact V2 host side: structured CSV/JSON previews in the panel.
//!
//! Everything here paints what [`eb_api::structured`] parsed out of the
//! snapshot's own bytes — the panel never re-reads the disk for a preview.
//! Large input is painted in windows with an explicit 「显示更多」, and every
//! status (truncated, over-limit, unparsable) keeps its words on screen.

use std::rc::Rc;

use gtk::prelude::*;

use crate::widgets::*;
use eb_api::structured::{
    CsvTable, Folds, HeaderMode, JsonTree, Limits, StructuredKind, StructuredStatus,
};

/// Rows painted before the page asks for more — on-demand rendering.
const PAGE: usize = 200;

/// The view state a structured preview keeps across rebuilds, keyed by path
/// by the caller (like the markdown 成品/源码 mode).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StructuredView {
    /// `true` while the user asked for 原文 instead of the structured view.
    pub raw: bool,
    pub query: String,
    /// How many rows are painted.
    pub shown: usize,
    pub header: HeaderMode,
    pub folds: Folds,
}

impl Default for StructuredView {
    fn default() -> Self {
        StructuredView {
            raw: false,
            query: String::new(),
            shown: PAGE,
            header: HeaderMode::Auto,
            folds: Folds::default(),
        }
    }
}

/// The structured preview for `text`, or a status note when the bytes cannot
/// be structured. `on_change` rebuilds with the new view state.
pub fn build(
    kind: StructuredKind,
    source: &str,
    truncated: bool,
    state: &StructuredView,
    on_change: Rc<dyn Fn(StructuredView)>,
) -> gtk::Widget {
    let column = vbox(0);
    class(&column, "eb-structured");

    let (status, body) = match kind {
        StructuredKind::Csv => {
            let mut table = CsvTable::parse(source, truncated, &Limits::default());
            table.set_header_mode(state.header);
            let status = table.status();
            let body = csv_body(&table, state, on_change.clone());
            (status, body)
        }
        StructuredKind::Json => {
            let tree = JsonTree::parse(source, truncated, &Limits::default());
            let status = tree.status().clone();
            let body = json_body(&tree, state, on_change.clone());
            (status, body)
        }
    };

    let bar = hbox(8);
    class(&bar, "eb-detail-toolbar");

    if kind == StructuredKind::Csv {
        let mode = flat_button("eb-files-md");
        let label = match state.header {
            HeaderMode::Auto => "表头：自动",
            HeaderMode::FirstRow => "表头：首行",
            HeaderMode::None => "表头：无",
        };
        mode.set_tooltip_text(Some("How the first row is treated"));
        mode.add(&text(label, "eb-files-md-label"));
        {
            let on_change = on_change.clone();
            let state = state.clone();
            mode.connect_clicked(move |_| {
                let mut next = state.clone();
                next.header = match state.header {
                    HeaderMode::Auto => HeaderMode::FirstRow,
                    HeaderMode::FirstRow => HeaderMode::None,
                    HeaderMode::None => HeaderMode::Auto,
                };
                on_change(next);
            });
        }
        bar.pack_start(&mode, false, false, 0);

        let search = gtk::SearchEntry::new();
        search.set_placeholder_text(Some("搜索"));
        search.set_text(&state.query);
        search.set_width_chars(12);
        {
            let on_change = on_change.clone();
            let state = state.clone();
            search.connect_search_changed(move |entry| {
                let mut next = state.clone();
                next.query = entry.text().to_string();
                next.shown = PAGE;
                on_change(next);
            });
        }
        bar.pack_start(&search, false, false, 0);
    }

    let status_label = text(&status.detail(), "eb-files-status");
    status_label.set_ellipsize(gtk::pango::EllipsizeMode::End);
    status_label.set_hexpand(true);
    bar.pack_start(&status_label, true, true, 0);

    column.pack_start(&bar, false, false, 0);
    column.pack_start(&body, true, true, 0);
    column.upcast()
}

fn status_note(status: &StructuredStatus) -> gtk::Widget {
    let note = text(&status.detail(), "eb-files-note");
    note.set_line_wrap(true);
    note.set_margin_start(12);
    note.set_margin_top(8);
    note.set_margin_bottom(8);
    note.upcast()
}

fn csv_body(
    table: &CsvTable,
    state: &StructuredView,
    on_change: Rc<dyn Fn(StructuredView)>,
) -> gtk::Widget {
    if table.columns() == 0 {
        return status_note(&table.status());
    }
    let rows = table.body_rows();
    let indices: Vec<usize> = if state.query.trim().is_empty() {
        (0..rows.len()).collect()
    } else {
        table.search(&state.query)
    };

    let grid = gtk::Grid::new();
    grid.set_column_spacing(12);
    grid.set_row_spacing(2);
    grid.set_margin_start(12);
    grid.set_margin_top(8);
    grid.set_margin_bottom(8);

    let header: Vec<String> = match table.header() {
        Some(header) => header.to_vec(),
        None => (1..=table.columns()).map(|n| n.to_string()).collect(),
    };
    for (column, value) in header.iter().enumerate() {
        let label = text(value, "eb-structured-head");
        label.set_xalign(0.0);
        grid.attach(&label, column as i32 + 1, 0, 1, 1);
    }

    let painted = indices.len().min(state.shown);
    for (line, index) in indices.iter().take(painted).enumerate() {
        let row = rows[*index];
        let hits = if state.query.trim().is_empty() {
            Vec::new()
        } else {
            table.matching_columns(*index, &state.query)
        };
        let number = text(&(index + 1).to_string(), "eb-structured-index");
        number.set_xalign(1.0);
        grid.attach(&number, 0, line as i32 + 1, 1, 1);
        for (column, value) in row.iter().enumerate() {
            let label = text(value, "eb-structured-cell");
            if hits.contains(&column) {
                class(&label, "eb-structured-hit");
            }
            label.set_xalign(0.0);
            label.set_selectable(true);
            grid.attach(&label, column as i32 + 1, line as i32 + 1, 1, 1);
        }
    }

    let column_box = vbox(0);
    column_box.pack_start(&grid, false, false, 0);
    if indices.is_empty() {
        column_box.pack_start(
            &text("没有匹配的行。", "eb-files-note"),
            false,
            false,
            0,
        );
    }
    if indices.len() > painted {
        let more = flat_button("eb-files-md");
        more.add(&text(
            &format!("显示更多（已显示 {painted} / {} 行）", indices.len()),
            "eb-files-md-label",
        ));
        {
            let on_change = on_change.clone();
            let state = state.clone();
            more.connect_clicked(move |_| {
                let mut next = state.clone();
                next.shown = next.shown.saturating_add(PAGE);
                on_change(next);
            });
        }
        column_box.pack_start(&more, false, false, 0);
    }
    let summary = text(
        &format!(
            "{} 行 × {} 列 · 参差行 {} · 截断单元格 {}",
            table.row_count(),
            table.columns(),
            table.ragged_rows(),
            table.cut_cells()
        ),
        "eb-files-status",
    );
    summary.set_margin_start(12);
    summary.set_margin_bottom(8);
    column_box.pack_start(&summary, false, false, 0);

    let scroll = gtk::ScrolledWindow::new(gtk::Adjustment::NONE, gtk::Adjustment::NONE);
    scroll.set_policy(gtk::PolicyType::Automatic, gtk::PolicyType::Automatic);
    scroll.set_propagate_natural_width(false);
    scroll.set_min_content_width(120);
    scroll.add(&column_box);
    scroll.upcast()
}

fn json_body(
    tree: &JsonTree,
    state: &StructuredView,
    on_change: Rc<dyn Fn(StructuredView)>,
) -> gtk::Widget {
    let rows = tree.rows(&state.folds);
    if rows.is_empty() {
        return status_note(tree.status());
    }

    let column = vbox(0);
    let folds_bar = hbox(8);
    folds_bar.set_margin_start(12);
    folds_bar.set_margin_top(8);
    let collapse_all = flat_button("eb-files-md");
    collapse_all.add(&text("全部折叠", "eb-files-md-label"));
    {
        let on_change = on_change.clone();
        let state = state.clone();
        let containers: Vec<String> = tree
            .nodes()
            .iter()
            .filter(|node| !node.children.is_empty())
            .map(|node| node.path.clone())
            .collect();
        collapse_all.connect_clicked(move |_| {
            let mut next = state.clone();
            let mut folds = Folds::default();
            folds.collapse_all(containers.clone());
            next.folds = folds;
            on_change(next);
        });
    }
    folds_bar.pack_start(&collapse_all, false, false, 0);
    let expand_all = flat_button("eb-files-md");
    expand_all.add(&text("全部展开", "eb-files-md-label"));
    {
        let on_change = on_change.clone();
        let state = state.clone();
        expand_all.connect_clicked(move |_| {
            let mut next = state.clone();
            next.folds.expand_all();
            on_change(next);
        });
    }
    folds_bar.pack_start(&expand_all, false, false, 0);
    column.pack_start(&folds_bar, false, false, 0);

    let painted = rows.len().min(state.shown);
    for row in rows.iter().take(painted) {
        let button = flat_button("eb-structured-row");
        let line = hbox(8);
        line.set_margin_start((row.depth as i32) * 16);
        let fold = if row.collapsible {
            if row.collapsed {
                "▸"
            } else {
                "▾"
            }
        } else {
            "·"
        };
        line.pack_start(&glyph(fold), false, false, 0);
        let label = text(&row.label, "eb-structured-key");
        line.pack_start(&label, false, false, 0);
        let value = text(&row.value, "eb-structured-cell");
        value.set_selectable(true);
        line.pack_start(&value, true, true, 0);
        let kind = text(row.kind.label(), "eb-structured-kind");
        line.pack_end(&kind, false, false, 0);
        button.add(&line);
        if row.collapsible {
            let on_change = on_change.clone();
            let state = state.clone();
            let path = row.path.clone();
            button.connect_clicked(move |_| {
                let mut next = state.clone();
                next.folds.toggle(&path);
                on_change(next);
            });
        } else {
            button.set_sensitive(false);
        }
        column.pack_start(&button, false, false, 0);
    }

    if rows.len() > painted {
        let more = flat_button("eb-files-md");
        more.add(&text(
            &format!("显示更多（已显示 {painted} / {} 行）", rows.len()),
            "eb-files-md-label",
        ));
        {
            let on_change = on_change.clone();
            let state = state.clone();
            more.connect_clicked(move |_| {
                let mut next = state.clone();
                next.shown = next.shown.saturating_add(PAGE);
                on_change(next);
            });
        }
        column.pack_start(&more, false, false, 0);
    }

    let scroll = gtk::ScrolledWindow::new(gtk::Adjustment::NONE, gtk::Adjustment::NONE);
    scroll.set_policy(gtk::PolicyType::Automatic, gtk::PolicyType::Automatic);
    scroll.set_propagate_natural_width(false);
    scroll.set_min_content_width(120);
    scroll.add(&column);
    scroll.upcast()
}
