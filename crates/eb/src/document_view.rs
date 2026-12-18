//! Artifact V3 host side: painting the document and markup previews.
//!
//! Both previews are models the host paints with its own widgets — no
//! renderer, no engine, nothing that could execute or fetch. A block becomes
//! a label; a table becomes a grid; what a preview refused to show becomes a
//! visible list, so the panel never quietly shows less than the file holds.

use gtk::prelude::*;

use crate::widgets::*;
use eb_api::office::{DocxBlock, DocxDocument, DocxStatus};
use eb_api::web::{Dropped, WebBlock, WebDocument, WebStatus};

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

/// One row of the preview panel, in the order it is shown.
#[derive(Debug)]
enum WebRow<'a> {
    /// Why the preview is not ready.
    Status(&'a str),
    Block(&'a WebBlock),
    /// How many things the preview deliberately did not show.
    DroppedHead(String),
    /// One line per omission.
    DroppedItem(String),
}

/// Every row the panel shows: the status note when the preview is not ready,
/// the blocks when it is, and the list of what it dropped. A refusal keeps its
/// drop list — a panel that showed only the reason would quietly hide exactly
/// what the preview exists to surface.
fn web_rows<'a>(
    status: &'a WebStatus,
    blocks: &'a [WebBlock],
    dropped: &[Dropped],
) -> Vec<WebRow<'a>> {
    let mut rows = Vec::new();
    match status {
        WebStatus::Ready => rows.extend(blocks.iter().map(WebRow::Block)),
        WebStatus::Truncated => {
            rows.push(WebRow::Status("文件超过读取上限，只读到前一部分，无法预览"))
        }
        WebStatus::Refused(reason) => rows.push(WebRow::Status(reason)),
    }
    if !dropped.is_empty() {
        rows.push(WebRow::DroppedHead(format!("未显示的内容（{} 项）", dropped.len())));
        rows.extend(dropped.iter().map(|item| WebRow::DroppedItem(item.describe())));
    }
    rows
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

    for row in web_rows(preview.status(), preview.blocks(), preview.dropped()) {
        let widget: gtk::Widget = match row {
            WebRow::Status(reason) => status_note(reason),
            WebRow::Block(block) => match block {
                WebBlock::Heading { level, text } => {
                    wrapped(&format!("{} {text}", "#".repeat(*level as usize)), "eb-review-title")
                        .upcast()
                }
                WebBlock::Paragraph { text } | WebBlock::Quote { text } => {
                    wrapped(text, "eb-files-note").upcast()
                }
                WebBlock::ListItem { text } => {
                    wrapped(&format!("• {text}"), "eb-files-note").upcast()
                }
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
            },
            WebRow::DroppedHead(head) => wrapped(&head, "eb-review-title").upcast(),
            WebRow::DroppedItem(item) => wrapped(&item, "eb-review-reason").upcast(),
        };
        column.pack_start(&widget, false, false, 0);
    }

    scrolled(&column)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn dropped() -> Vec<Dropped> {
        vec![
            Dropped::Script { detail: "inline".into() },
            Dropped::Handler { element: "p".into(), attribute: "onclick".into() },
        ]
    }

    #[test]
    fn a_refused_preview_still_lists_what_it_dropped() {
        let status = WebStatus::Refused("没有可预览的内容".into());
        let rows = web_rows(&status, &[], &dropped());

        assert_eq!(rows.len(), 4, "{rows:?}");
        assert!(matches!(&rows[0], WebRow::Status(reason) if *reason == "没有可预览的内容"));
        assert!(matches!(&rows[1], WebRow::DroppedHead(head) if head == "未显示的内容（2 项）"));
        assert!(matches!(&rows[2], WebRow::DroppedItem(item) if item == "脚本未执行：inline"));
        assert!(
            matches!(&rows[3], WebRow::DroppedItem(item) if item == "事件处理器未执行：<p onclick>")
        );
    }

    #[test]
    fn a_ready_preview_shows_its_blocks_before_its_drops() {
        let blocks = [WebBlock::Paragraph { text: "hi".into() }];
        let rows = web_rows(&WebStatus::Ready, &blocks, &dropped());

        assert_eq!(rows.len(), 4, "{rows:?}");
        assert!(matches!(&rows[0], WebRow::Block(WebBlock::Paragraph { text }) if text == "hi"));
        assert!(matches!(&rows[1], WebRow::DroppedHead(_)));
    }

    #[test]
    fn a_refusal_that_dropped_nothing_is_only_its_reason() {
        let status = WebStatus::Refused("超过 3 个预览单元的上限".into());
        let rows = web_rows(&status, &[], &[]);

        assert_eq!(rows.len(), 1, "{rows:?}");
        assert!(matches!(&rows[0], WebRow::Status(reason) if reason.contains("预览单元")));
    }
}
