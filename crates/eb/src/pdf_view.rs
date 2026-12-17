//! The PDF reading page: the rasterized page plus 翻页 / 缩放 / 页码跳转.
//!
//! Every control asks [`eb_api::pdf::PdfView`] first and paints only what the
//! model allowed: a refusal becomes the notice under the toolbar, never a
//! silent no-op, and a page is rasterized only after the model agreed to its
//! size. The widget keeps the page and zoom across its own repaints, so
//! turning a page never rebuilds the panel.

use std::cell::RefCell;
use std::rc::Rc;

use gtk::prelude::*;

use crate::widgets::*;
use eb_api::pdf::{PdfDocument, PdfLimits, PdfView};

/// Build the page for one PDF snapshot: the toolbar, the refusal notice and
/// the rendered page. `bytes` is the document itself — the same bytes the
/// snapshot hashed, so what is rendered is what was read.
pub fn build(bytes: Rc<Vec<u8>>, document: PdfDocument, limits: PdfLimits) -> gtk::Widget {
    let column = vbox(0);
    class(&column, "eb-files-reading");

    let view = Rc::new(RefCell::new(PdfView::new(document.pages())));
    // The bytes may keep their page objects in compressed object streams, in
    // which case the count is unknown and 页码跳转 refuses. The engine can
    // still tell, so adopt what it reports.
    if view.borrow().pages() == 0 {
        if let Ok(pages) = crate::pdf_render::page_count(&bytes) {
            view.borrow_mut().set_pages(pages);
        }
    }

    let bar = hbox(8);
    class(&bar, "eb-detail-toolbar");
    let page_label = text("", "eb-files-status");
    let zoom_label = text("", "eb-files-status");
    let notice = text("", "eb-files-note");
    notice.set_line_wrap(true);
    notice.set_margin_start(12);
    notice.set_margin_top(4);
    notice.set_margin_bottom(4);
    let holder = vbox(0);

    let repaint: Rc<dyn Fn()> = {
        let view = view.clone();
        let bytes = bytes.clone();
        let document = document.clone();
        let holder = holder.clone();
        let notice = notice.clone();
        let page_label = page_label.clone();
        let zoom_label = zoom_label.clone();
        Rc::new(move || {
            let state = view.borrow().clone();
            page_label.set_text(&page_text(&state));
            zoom_label.set_text(&format!("{}%", state.zoom()));
            let size = state.render_size(document.page_box(state.page()), &limits);
            let (width, height) = match size {
                Ok(size) => size,
                Err(reason) => {
                    notice.set_text(&reason);
                    return;
                }
            };
            match crate::pdf_render::render_page(&bytes, state.page(), width, height) {
                Ok(png) => match crate::images::decode_bytes(&png) {
                    Ok(decoded) => {
                        clear(&holder);
                        let image = gtk::Image::from_pixbuf(Some(&decoded.pixbuf));
                        image.set_halign(gtk::Align::Start);
                        image.set_valign(gtk::Align::Start);
                        image.set_margin_start(12);
                        image.set_margin_top(8);
                        image.set_margin_bottom(8);
                        holder.pack_start(&image, false, false, 0);
                        notice.set_text("");
                    }
                    Err(reason) => notice.set_text(&reason),
                },
                Err(reason) => notice.set_text(&reason),
            }
        })
    };

    let step: Rc<dyn Fn(&dyn Fn(&mut PdfView) -> Result<(), String>)> = {
        let view = view.clone();
        let repaint = repaint.clone();
        let notice = notice.clone();
        Rc::new(move |action: &dyn Fn(&mut PdfView) -> Result<(), String>| {
            let outcome = {
                let mut state = view.borrow_mut();
                action(&mut state)
            };
            match outcome {
                Ok(()) => repaint(),
                // A refusal leaves the page exactly where it was and says why.
                Err(reason) => notice.set_text(&reason),
            }
        })
    };

    let prev = icon_button("‹", "eb-icon-mini", "上一页");
    {
        let step = step.clone();
        prev.connect_clicked(move |_| step(&|view| view.prev().map(|_| ())));
    }
    bar.pack_start(&prev, false, false, 0);

    let next = icon_button("›", "eb-icon-mini", "下一页");
    {
        let step = step.clone();
        next.connect_clicked(move |_| step(&|view| view.next().map(|_| ())));
    }
    bar.pack_start(&next, false, false, 0);

    bar.pack_start(&page_label, false, false, 0);

    let entry = gtk::Entry::new();
    entry.set_width_chars(5);
    entry.set_placeholder_text(Some("页码"));
    entry.set_tooltip_text(Some("输入页码后回车或点「跳转」"));
    let goto: Rc<dyn Fn()> = {
        let step = step.clone();
        let entry = entry.clone();
        let notice = notice.clone();
        Rc::new(move || {
            let raw = entry.text().to_string();
            let trimmed = raw.trim();
            let Ok(page) = trimmed.parse::<usize>() else {
                notice.set_text("页码必须是正整数");
                return;
            };
            step(&|view| view.goto(page).map(|_| ()));
        })
    };
    {
        let goto = goto.clone();
        entry.connect_activate(move |_| goto());
    }
    bar.pack_start(&entry, false, false, 0);

    let jump = flat_button("eb-files-md");
    jump.set_tooltip_text(Some("跳转到该页"));
    jump.add(&text("跳转", "eb-files-md-label"));
    {
        let goto = goto.clone();
        jump.connect_clicked(move |_| goto());
    }
    bar.pack_start(&jump, false, false, 0);

    let zoom_out = icon_button("−", "eb-icon-mini", "缩小");
    {
        let step = step.clone();
        zoom_out.connect_clicked(move |_| step(&|view| view.zoom_out().map(|_| ())));
    }
    bar.pack_end(&zoom_out, false, false, 0);

    let zoom_reset = flat_button("eb-files-md");
    zoom_reset.set_tooltip_text(Some("恢复 100%"));
    zoom_reset.add(&text("重置", "eb-files-md-label"));
    {
        let step = step.clone();
        zoom_reset.connect_clicked(move |_| step(&|view| {
            view.zoom_reset();
            Ok(())
        }));
    }
    bar.pack_end(&zoom_reset, false, false, 0);

    let zoom_in = icon_button("+", "eb-icon-mini", "放大");
    {
        let step = step.clone();
        zoom_in.connect_clicked(move |_| step(&|view| view.zoom_in().map(|_| ())));
    }
    bar.pack_end(&zoom_in, false, false, 0);

    bar.pack_end(&zoom_label, false, false, 0);

    column.pack_start(&bar, false, false, 0);
    column.pack_start(&notice, false, false, 0);

    let scroll = gtk::ScrolledWindow::new(gtk::Adjustment::NONE, gtk::Adjustment::NONE);
    scroll.set_policy(gtk::PolicyType::Automatic, gtk::PolicyType::Automatic);
    scroll.add(&holder);
    column.pack_start(&scroll, true, true, 0);

    repaint();
    column.show_all();
    column.upcast()
}

fn page_text(view: &PdfView) -> String {
    if view.pages() == 0 {
        format!("第 {} 页 · 页数未知", view.page())
    } else {
        format!("第 {} / {} 页", view.page(), view.pages())
    }
}

#[cfg(all(test, target_os = "macos"))]
mod tests {
    use super::*;
    use eb_api::pdf::{PdfDocument, PdfStatus};

    fn document() -> Vec<u8> {
        let objects: [&str; 4] = [
            "1 0 obj\n<< /Type /Catalog /Pages 2 0 R >>\nendobj\n",
            "2 0 obj\n<< /Type /Pages /Kids [3 0 R] /Count 1 >>\nendobj\n",
            "3 0 obj\n<< /Type /Page /Parent 2 0 R /MediaBox [0 0 200 100] /Contents 4 0 R /Resources << >> >>\nendobj\n",
            "4 0 obj\n<< /Length 44 >>\nstream\n0 0 0 rg 20 20 100 60 re f\nendstream\nendobj\n",
        ];
        let mut out = b"%PDF-1.4\n".to_vec();
        let mut offsets = Vec::new();
        for object in objects {
            offsets.push(out.len());
            out.extend_from_slice(object.as_bytes());
        }
        let xref = out.len();
        out.extend_from_slice(format!("xref\n0 {}\n", objects.len() + 1).as_bytes());
        out.extend_from_slice(b"0000000000 65535 f \n");
        for offset in &offsets {
            out.extend_from_slice(format!("{offset:010} 00000 n \n").as_bytes());
        }
        out.extend_from_slice(
            format!(
                "trailer\n<< /Size {} /Root 1 0 R >>\nstartxref\n{xref}\n%%EOF\n",
                objects.len() + 1
            )
            .as_bytes(),
        );
        out
    }

    #[test]
    fn the_page_builds_with_a_rendered_page() {
        if crate::widgets::try_init_gtk_for_test().is_none() {
            return;
        }
        let bytes = document();
        let parsed = PdfDocument::parse(&bytes, false, &PdfLimits::default());
        assert_eq!(parsed.status(), &PdfStatus::Ready);
        let widget = build(Rc::new(bytes), parsed, PdfLimits::default());
        assert!(widget.is_visible());
    }
}
