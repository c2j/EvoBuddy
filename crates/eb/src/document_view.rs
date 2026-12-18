//! Artifact V3 host side: painting the document and markup previews.
//!
//! Both previews are models the host paints with its own widgets — no
//! renderer, no engine, nothing that could execute or fetch. A block becomes
//! a label; a table becomes a grid; what a preview refused to show becomes a
//! visible list, so the panel never quietly shows less than the file holds.

use gtk::prelude::*;

use crate::widgets::*;
use eb_api::office::{DocxBlock, DocxDocument, DocxStatus};
use eb_api::web::{WebBlock, WebDocument, WebStatus};

fn wrapped(value: &str, class_name: &str) -> gtk::Label {
    let label = text(value, class_name);
    label.set_line_wrap(true);
    label.set_selectable(true);
    label.set_xalign(0.0);
    label
}

fn grid(rows: &[Vec<String>]) -> gtk::Widget {
    let grid = gtk::Grid::new();
    grid.set_row_spacing(4);
    grid.set_column_spacing(12);
    for (row_index, row) in rows.iter().enumerate() {
        for (column_index, cell) in row.iter().enumerate() {
            let label = wrapped(cell, "eb-files-note");
            grid.attach(
                &label,
                column_index as i32,
                row_index as i32,
                1,
                1,
            );
        }
    }
    grid.upcast()
}

fn status_note(status: &str) -> gtk::Widget {
    let note = wrapped(status, "eb-review-reason");
    note.set_margin_start(12);
    note.set_margin_end(12);
    note.set_margin_top(12);
    note.set_margin_bottom(12);
    note.upcast()
}

fn scrolled(column: &gtk::Box) -> gtk::Widget {
    let scroll = gtk::ScrolledWindow::new(gtk::Adjustment::NONE, gtk::Adjustment::NONE);
    scroll.set_policy(gtk::PolicyType::Automatic, gtk::PolicyType::Automatic);
    scroll.set_propagate_natural_width(false);
    scroll.set_min_content_width(120);
    scroll.add(column);
    scroll.upcast()
}

/// The DOCX read-only preview: headings, paragraphs, list items and tables.
pub fn docx(document: &DocxDocument) -> gtk::Widget {
    let column = vbox(8);
    class(&column, "eb-review");
    column.set_margin_start(12);
    column.set_margin_end(12);
    column.set_margin_top(12);
    column.set_margin_bottom(12);

    match document.status() {
        DocxStatus::Ready => {}
        DocxStatus::Truncated => {
            column.pack_start(
                &status_note("文档超过读取上限，只读到前一部分，无法预览"),
                false,
                false,
                0,
            );
            return scrolled(&column);
        }
        DocxStatus::Refused(reason) => {
            column.pack_start(&status_note(reason), false, false, 0);
            return scrolled(&column);
        }
    }

    for block in document.blocks() {
        let widget: gtk::Widget = match block {
            DocxBlock::Heading { level, text } => {
                wrapped(&format!("{} {text}", "#".repeat(*level as usize)), "eb-review-title")
                    .upcast()
            }
            DocxBlock::Paragraph { text } => wrapped(text, "eb-files-note").upcast(),
            DocxBlock::ListItem { text } => wrapped(&format!("• {text}"), "eb-files-note").upcast(),
            DocxBlock::Table { rows } => grid(rows),
        };
        column.pack_start(&widget, false, false, 0);
    }
    scrolled(&column)
}

/// The HTML/SVG static preview: the blocks, then everything the preview
/// deliberately did not run or load.
pub fn web(preview: &WebDocument) -> gtk::Widget {
    let column = vbox(8);
    class(&column, "eb-review");
    column.set_margin_start(12);
    column.set_margin_end(12);
    column.set_margin_top(12);
    column.set_margin_bottom(12);

    match preview.status() {
        WebStatus::Ready => {}
        WebStatus::Truncated => {
            column.pack_start(
                &status_note("文件超过读取上限，只读到前一部分，无法预览"),
                false,
                false,
                0,
            );
            return scrolled(&column);
        }
        WebStatus::Refused(reason) => {
            column.pack_start(&status_note(reason), false, false, 0);
            return scrolled(&column);
        }
    }

    for block in preview.blocks() {
        let widget: gtk::Widget = match block {
            WebBlock::Heading { level, text } => {
                wrapped(&format!("{} {text}", "#".repeat(*level as usize)), "eb-review-title")
                    .upcast()
            }
            WebBlock::Paragraph { text } | WebBlock::Quote { text } => {
                wrapped(text, "eb-files-note").upcast()
            }
            WebBlock::ListItem { text } => wrapped(&format!("• {text}"), "eb-files-note").upcast(),
            WebBlock::Code { text } => wrapped(text, "eb-code").upcast(),
            WebBlock::Rule => gtk::Separator::new(gtk::Orientation::Horizontal).upcast(),
            WebBlock::Table { rows } => grid(rows),
            // A link is shown as text and never followed; the target is
            // printed so a reader can see where it points.
            WebBlock::Link { text, href } => {
                wrapped(&format!("{text} （{href}）"), "eb-files-note").upcast()
            }
            WebBlock::Image { alt } => {
                wrapped(&format!("［图片未加载］{alt}"), "eb-files-note").upcast()
            }
            WebBlock::Shape { element, label } => {
                let suffix = if label.is_empty() {
                    String::new()
                } else {
                    format!(" #{label}")
                };
                wrapped(&format!("［图形］{element}{suffix}"), "eb-files-note").upcast()
            }
        };
        column.pack_start(&widget, false, false, 0);
    }

    if !preview.dropped().is_empty() {
        let head = wrapped(
            &format!("未显示的内容（{} 项）", preview.dropped().len()),
            "eb-review-title",
        );
        column.pack_start(&head, false, false, 0);
        for item in preview.dropped() {
            let note = wrapped(&item.describe(), "eb-review-reason");
            column.pack_start(&note, false, false, 0);
        }
    }

    scrolled(&column)
}
