//! Artifact V3 host side: the delivery page.
//!
//! Three things happen here, and nothing else: a file is marked as a final
//! artifact, a verifiable complete version is bound to that mark, and the
//! marked set is exported to a directory the user picks. Every control shows
//! the reason the model gave when it refuses, so 「未绑定版本」 never appears
//! without why.
//!
//! The page holds no state of its own. The shell feeds it rows and the last
//! export report; a click calls back into the model, which re-verifies at
//! action time and comes back through the next refresh.

use std::path::PathBuf;
use std::rc::Rc;

use gtk::prelude::*;

use crate::widgets::*;
use eb_api::delivery::{DeliveryRow, ExportReport, ItemOutcome};
use eb_api::files::{Access, ObjectState};

/// What the delivery page needs from the shell. Every callback is an explicit
/// user action; the model re-verifies at action time.
#[derive(Clone)]
pub struct DeliveryWiring {
    /// Mark or unmark one file as a final artifact; `Err` is the reason.
    pub mark: Rc<dyn Fn(PathBuf, bool) -> Result<(), String>>,
    /// Bind the verifiable complete version currently on disk.
    pub bind: Rc<dyn Fn(PathBuf) -> Result<(), String>>,
    /// Re-confirm the bound version against a fresh complete read.
    pub reconfirm: Rc<dyn Fn(PathBuf) -> Result<(), String>>,
    /// Drop the bound version, keeping the mark.
    pub clear: Rc<dyn Fn(PathBuf)>,
    /// Export the marked set into `destination`. The shell stores the report
    /// and refreshes; `Err` is a reason to show on the button.
    pub export: Rc<dyn Fn(PathBuf) -> Result<(), String>>,
}

fn access_label(access: Access) -> &'static str {
    match access {
        Access::Workspace => "工作区内",
        Access::Granted => "已授权",
        Access::External => "未授权",
    }
}

fn state_label(state: ObjectState) -> &'static str {
    match state {
        ObjectState::Present => "存在",
        ObjectState::Missing => "已丢失",
        ObjectState::Replaced => "已被替换",
    }
}

fn bound_label(row: &DeliveryRow) -> String {
    match &row.bound {
        Some(bound) => format!(
            "已绑定完整版本 v{:016x}（{} 字节）",
            bound.version, bound.size
        ),
        None => "未绑定版本".to_string(),
    }
}

fn action_button(
    label: &str,
    tooltip: &str,
    enabled: bool,
    disabled_reason: &str,
    action: Rc<dyn Fn() -> Result<(), String>>,
) -> gtk::Button {
    let button = flat_button("eb-files-md");
    button.add(&text(label, "eb-files-md-label"));
    button.set_sensitive(enabled);
    button.set_tooltip_text(Some(if enabled { tooltip } else { disabled_reason }));
    button.connect_clicked(move |button| {
        if let Err(reason) = action() {
            flash(button, "!", &reason);
        }
    });
    button
}

fn row_widget(row: &DeliveryRow, wiring: &DeliveryWiring) -> gtk::Widget {
    let block = vbox(4);
    class(&block, "eb-review-file");
    block.set_margin_start(12);
    block.set_margin_end(12);
    block.set_margin_top(8);
    block.set_margin_bottom(8);

    let head = hbox(8);
    let name = ellipsized(&row.label, "eb-detail-file");
    name.set_hexpand(true);
    head.pack_start(&name, true, true, 0);
    head.pack_start(
        &text(
            &format!("{} · {}", access_label(row.access), state_label(row.state)),
            "eb-file-badges",
        ),
        false,
        false,
        0,
    );
    head.pack_start(
        &text(
            if row.final_artifact {
                "最终产物"
            } else {
                "中间文件"
            },
            "eb-file-badges",
        ),
        false,
        false,
        0,
    );
    block.pack_start(&head, false, false, 0);

    let status = text(&bound_label(row), "eb-files-status");
    status.set_line_wrap(true);
    block.pack_start(&status, false, false, 0);

    if let Some(reason) = &row.blocked {
        let note = text(reason, "eb-review-reason");
        note.set_line_wrap(true);
        block.pack_start(&note, false, false, 0);
    }

    let actions = hbox(8);
    let path = row.path.clone();

    let mark = action_button(
        if row.final_artifact {
            "取消标记"
        } else {
            "标记为最终产物"
        },
        "只有被标记的文件会进入导出",
        true,
        "",
        {
            let callback = wiring.mark.clone();
            let path = path.clone();
            let next = !row.final_artifact;
            Rc::new(move || callback(path.clone(), next))
        },
    );
    actions.pack_start(&mark, false, false, 0);

    let marked_reason = "先标记为最终产物";
    let bind = action_button(
        "绑定版本",
        "把当前完整的文件版本绑定到这个标记上",
        row.final_artifact,
        marked_reason,
        {
            let callback = wiring.bind.clone();
            let path = path.clone();
            Rc::new(move || callback(path.clone()))
        },
    );
    actions.pack_start(&bind, false, false, 0);

    let reconfirm = action_button(
        "重新确认",
        "重新完整读取并确认它仍是已绑定的版本",
        row.final_artifact,
        marked_reason,
        {
            let callback = wiring.reconfirm.clone();
            let path = path.clone();
            Rc::new(move || callback(path.clone()))
        },
    );
    actions.pack_start(&reconfirm, false, false, 0);

    let clear = action_button(
        "清除绑定",
        "保留标记，但不再绑定任何版本",
        row.bound.is_some(),
        "没有可清除的绑定",
        {
            let callback = wiring.clear.clone();
            let path = path.clone();
            Rc::new(move || {
                callback(path.clone());
                Ok(())
            })
        },
    );
    actions.pack_start(&clear, false, false, 0);

    block.pack_start(&actions, false, false, 0);
    block.upcast()
}

/// One line per exported item: what happened, and to what.
fn report_widget(report: &ExportReport) -> gtk::Widget {
    let block = vbox(4);
    class(&block, "eb-review-event");
    block.set_margin_start(12);
    block.set_margin_end(12);
    block.set_margin_top(10);
    block.set_margin_bottom(10);

    let title = text(
        &format!("导出到 {}", report.destination.display()),
        "eb-review-title",
    );
    title.set_line_wrap(true);
    block.pack_start(&title, false, false, 0);

    let summary = text(&report.summary(), "eb-files-status");
    summary.set_line_wrap(true);
    block.pack_start(&summary, false, false, 0);

    for item in &report.items {
        let line = match &item.outcome {
            ItemOutcome::Published { bytes } => format!(
                "✓ {} → {}（{} 字节）",
                item.label,
                item.target
                    .as_ref()
                    .map(|target| target.display().to_string())
                    .unwrap_or_else(|| "（无目标）".to_string()),
                bytes
            ),
            ItemOutcome::Conflict { reason } => format!("⚠ {}：{reason}", item.label),
            ItemOutcome::Failed { kind, reason } => {
                format!("✗ {}：{}（{reason}）", item.label, kind.label())
            }
        };
        let label = text(&line, "eb-files-note");
        label.set_line_wrap(true);
        block.pack_start(&label, false, false, 0);
    }
    block.upcast()
}

/// Ask for a destination directory, then hand it to the shell. The dialog
/// only chooses a path; every check that matters happens in the export.
fn choose_and_export(button: &gtk::Button, wiring: &DeliveryWiring) {
    let Some(window) = button
        .ancestor(gtk::Window::static_type())
        .and_then(|widget| widget.downcast::<gtk::Window>().ok())
    else {
        return;
    };
    let dialog = gtk::FileChooserDialog::new(
        Some("选择导出目录"),
        Some(&window),
        gtk::FileChooserAction::SelectFolder,
    );
    dialog.add_button("取消", gtk::ResponseType::Cancel);
    dialog.add_button("导出", gtk::ResponseType::Accept);
    dialog.set_modal(true);
    let export = wiring.export.clone();
    dialog.connect_response(move |dialog, response| {
        if response == gtk::ResponseType::Accept {
            if let Some(destination) = dialog.filename() {
                if let Err(reason) = export(destination) {
                    eprintln!("[delivery] export refused: {reason}");
                }
            }
        }
        dialog.close();
    });
    dialog.show_all();
}

/// The whole delivery page: the marked set, the bound versions, and the last
/// export's per-item account.
pub fn build(
    rows: &[DeliveryRow],
    report: Option<&ExportReport>,
    wiring: &DeliveryWiring,
) -> gtk::Widget {
    let column = vbox(0);
    class(&column, "eb-review");

    let marked = rows.iter().filter(|row| row.final_artifact).count();
    let bar = hbox(8);
    class(&bar, "eb-detail-toolbar");
    bar.set_margin_start(12);
    bar.set_margin_end(12);
    let summary = text(
        &format!(
            "共 {} 个文件 · 已标记 {} 个最终产物 · {} 个中间文件不会导出",
            rows.len(),
            marked,
            rows.len() - marked
        ),
        "eb-files-status",
    );
    summary.set_line_wrap(true);
    summary.set_hexpand(true);
    bar.pack_start(&summary, true, true, 0);

    let export = flat_button("eb-files-md");
    export.add(&text("批量另存…", "eb-files-md-label"));
    export.set_sensitive(marked > 0);
    export.set_tooltip_text(Some(if marked > 0 {
        "把已标记的最终产物导出到一个目录；同名文件不会被覆盖"
    } else {
        "先标记至少一个最终产物"
    }));
    {
        let wiring = wiring.clone();
        export.connect_clicked(move |button| choose_and_export(button, &wiring));
    }
    bar.pack_end(&export, false, false, 0);
    column.pack_start(&bar, false, false, 0);

    if let Some(report) = report {
        column.pack_start(&report_widget(report), false, false, 0);
    }

    if rows.is_empty() {
        let note = text("这个任务还没有可交付的文件。", "eb-files-note");
        note.set_line_wrap(true);
        note.set_margin_start(12);
        note.set_margin_top(12);
        note.set_margin_bottom(12);
        column.pack_start(&note, false, false, 0);
    }

    for row in rows {
        column.pack_start(&row_widget(row, wiring), false, false, 0);
    }

    let scroll = gtk::ScrolledWindow::new(gtk::Adjustment::NONE, gtk::Adjustment::NONE);
    scroll.set_policy(gtk::PolicyType::Automatic, gtk::PolicyType::Automatic);
    scroll.set_propagate_natural_width(false);
    scroll.set_min_content_width(120);
    scroll.add(&column);
    scroll.upcast()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn row(final_artifact: bool, bound: Option<(u64, u64)>) -> DeliveryRow {
        DeliveryRow {
            path: PathBuf::from("/ws/report.md"),
            label: "report.md".into(),
            access: Access::Workspace,
            state: ObjectState::Present,
            final_artifact,
            bound: bound.map(|(version, size)| eb_api::delivery::BoundVersion { version, size }),
            blocked: None,
        }
    }

    #[test]
    fn a_bound_row_says_which_version_and_how_big_it_was() {
        let label = bound_label(&row(true, Some((0xabc, 12))));
        assert!(label.contains("v0000000000000abc"), "{label}");
        assert!(label.contains("12 字节"), "{label}");
    }

    #[test]
    fn an_unbound_row_says_so_plainly() {
        assert_eq!(bound_label(&row(true, None)), "未绑定版本");
    }

    #[test]
    fn access_and_state_have_words_for_every_variant() {
        for access in [Access::Workspace, Access::Granted, Access::External] {
            assert!(!access_label(access).is_empty());
        }
        for state in [
            ObjectState::Present,
            ObjectState::Missing,
            ObjectState::Replaced,
        ] {
            assert!(!state_label(state).is_empty());
        }
    }
}
