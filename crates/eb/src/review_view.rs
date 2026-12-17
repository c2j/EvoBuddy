//! Artifact V2 host side: the change-review page.
//!
//! One row per file, one card per change event. Nothing here decides anything
//! — every disabled control shows the reason the model gave, so 「无法定位」
//! and 「无法验证目标版本，不能标记为已阅」 are always accompanied by why.

use std::path::PathBuf;
use std::rc::Rc;

use gtk::prelude::*;

use crate::widgets::*;
use eb_api::reading::QuoteRange;
use eb_api::review::{
    Baseline, ChangeEvent, ChangeKind, FileReview, JumpDecision, VersionState, MARK_REFUSED,
    UNLOCATABLE,
};

/// A jump the panel is waiting to paint: the file and version it was
/// verified against, plus the line range. Carrying the identity is what
/// keeps a range that outlives its page from landing on another file.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PendingJump {
    pub path: PathBuf,
    pub version: u64,
    pub start_line: usize,
    pub end_line: usize,
}

/// What the review page needs from the shell. Every callback is an explicit
/// user action; the model re-verifies at action time.
#[derive(Clone)]
pub struct ReviewWiring {
    /// 「跳转」: re-verify the event, open the target file and select its
    /// verified line range. `Err` is the refusal reason to show.
    pub jump: Rc<dyn Fn(u64) -> Result<(), String>>,
    /// 「引用」: quote the selected diff text into the composer.
    pub quote: Rc<dyn Fn(u64, QuoteRange)>,
    /// 「标记已阅」 for one file; `Err` is the refusal reason to show.
    pub mark: Rc<dyn Fn(PathBuf) -> Result<(), String>>,
    /// The jump a reading page is about to paint, applied when that page
    /// builds its code view. Shared with the panel so a jump needs no round
    /// trip; consumed by the page it belongs to and by nothing else.
    pub pending_range: Rc<std::cell::RefCell<Option<PendingJump>>>,
}

/// Take the pending jump for the reading about to be painted.
///
/// The range is consumed whatever the page ends up painting — a status or
/// image page has no lines to select — and it is only handed back for the
/// exact path and version it was verified against, so a range can never be
/// applied to a file opened later.
pub fn take_pending(
    pending: &Rc<std::cell::RefCell<Option<PendingJump>>>,
    path: &std::path::Path,
    version: Option<u64>,
) -> Option<(usize, usize)> {
    let jump = pending.borrow_mut().take()?;
    (jump.path == path && Some(jump.version) == version)
        .then_some((jump.start_line, jump.end_line))
}

fn kind_label(kind: ChangeKind) -> &'static str {
    match kind {
        ChangeKind::Write => "写入",
        ChangeKind::Delete => "删除",
        ChangeKind::Rename => "重命名",
    }
}

fn version_label(target: &VersionState) -> String {
    match target {
        VersionState::Verified(version) => format!("目标版本 v{:016x}", version.version),
        VersionState::Unverified(reason) => format!("目标版本未验证：{}", reason.reason()),
    }
}

fn baseline_label(baseline: Baseline) -> String {
    match baseline {
        Baseline::Verified { version } => format!("基线已验证 v{version:016x}"),
        Baseline::Unknown => "基线未验证".to_string(),
    }
}

/// The diff text of one event, as the guttered view paints it. The sign
/// column keeps additions and removals apart; quoting maps the selection
/// back to diff-text lines.
fn diff_text(event: &ChangeEvent) -> String {
    event
        .lines
        .iter()
        .map(|line| match line {
            eb_api::model::DiffLine::Add(text) => format!("+{text}"),
            eb_api::model::DiffLine::Remove(text) => format!("-{text}"),
            eb_api::model::DiffLine::Context(text) => format!(" {text}"),
        })
        .collect::<Vec<_>>()
        .join("\n")
}

fn selection_range(
    buffer: &gtk::TextBuffer,
    start: &gtk::TextIter,
    end: &gtk::TextIter,
) -> Option<QuoteRange> {
    fn position(buffer: &gtk::TextBuffer, iter: &gtk::TextIter) -> Option<(usize, usize)> {
        let line = iter.line();
        if line < 0 {
            return None;
        }
        let line_start = buffer.iter_at_line(line);
        let mut line_end = line_start.clone();
        line_end.forward_to_line_end();
        let full = buffer.text(&line_start, &line_end, false)?;
        let prefix = full.find('\t').map(|index| index + 1).unwrap_or(0);
        let before = buffer.text(&line_start, iter, false)?;
        let column = before.chars().count().saturating_sub(prefix);
        Some((line as usize, column))
    }
    let (start_line, start_col) = position(buffer, start)?;
    let (end_line, end_col) = position(buffer, end)?;
    Some(QuoteRange {
        start_line,
        start_col,
        end_line,
        end_col,
    })
}

/// The guttered, read-only view the review page paints an event's diff with.
fn diff_view(source: &str) -> (gtk::ScrolledWindow, gtk::TextView) {
    let scroll = gtk::ScrolledWindow::new(gtk::Adjustment::NONE, gtk::Adjustment::NONE);
    scroll.set_policy(gtk::PolicyType::Automatic, gtk::PolicyType::Automatic);
    scroll.set_propagate_natural_width(false);
    scroll.set_min_content_width(120);
    class(&scroll, "eb-code-scroll");

    let view = gtk::TextView::new();
    view.set_editable(false);
    view.set_cursor_visible(false);
    view.set_monospace(true);
    view.set_wrap_mode(gtk::WrapMode::None);
    view.set_valign(gtk::Align::Start);
    class(&view, "eb-code");
    buffer_of(&view).set_text(source);
    scroll.add(&view);
    (scroll, view)
}

fn event_card(
    event: &ChangeEvent,
    label: &str,
    wiring: &ReviewWiring,
) -> gtk::Widget {
    let card = vbox(4);
    class(&card, "eb-review-event");
    card.set_margin_start(12);
    card.set_margin_end(12);
    card.set_margin_top(8);
    card.set_margin_bottom(8);

    let mut title = format!(
        "#{} · {} · 第 {} 轮 · +{} −{}",
        event.id,
        kind_label(event.kind),
        event.turn + 1,
        event.added,
        event.removed
    );
    if let Some(from) = &event.renamed_from {
        title.push_str(&format!(" · 自 {}", from.display()));
    }
    card.pack_start(&text(&title, "eb-review-title"), false, false, 0);

    let state = text(
        &format!(
            "{} · {}",
            baseline_label(event.baseline),
            version_label(&event.target)
        ),
        "eb-files-status",
    );
    state.set_line_wrap(true);
    card.pack_start(&state, false, false, 0);

    // The reported text is never presented as a verified complete diff: the
    // notice says so whenever the baseline could not be verified, and an
    // empty state appears only when there is genuinely no diff text.
    if let Some(notice) = event.notice() {
        let banner = text(notice, "eb-review-notice");
        banner.set_line_wrap(true);
        class(&banner, "eb-review-degraded");
        card.pack_start(&banner, false, false, 0);
    }
    let mut diff_widget = None;
    if event.has_text() {
        let (scroll, view) = diff_view(&diff_text(event));
        diff_widget = Some(view);
        card.pack_start(&scroll, true, true, 0);
    }

    let actions = hbox(8);
    let jump = flat_button("eb-files-md");
    jump.add(&text("跳转", "eb-files-md-label"));
    match &event.jump {
        JumpDecision::Locate(target) => {
            jump.set_tooltip_text(Some(&format!(
                "{label} 行 {}-{}",
                target.start_line, target.end_line
            )));
            let callback = wiring.jump.clone();
            let id = event.id;
            jump.connect_clicked(move |button| {
                if let Err(reason) = callback(id) {
                    flash(button, "!", &reason);
                }
            });
        }
        JumpDecision::Unlocatable(reason) => {
            jump.set_sensitive(false);
            jump.set_tooltip_text(Some(reason));
            let disabled = text(&format!("{UNLOCATABLE}：{reason}"), "eb-review-reason");
            disabled.set_line_wrap(true);
            actions.pack_start(&disabled, true, true, 0);
        }
    }
    actions.pack_start(&jump, false, false, 0);

    let quote = flat_button("eb-files-md");
    quote.add(&text("引用", "eb-files-md-label"));
    quote.set_sensitive(diff_widget.is_some());
    if diff_widget.is_none() {
        quote.set_tooltip_text(Some("没有可引用的变更文本"));
    }
    if let Some(view) = diff_widget {
        let callback = wiring.quote.clone();
        let id = event.id;
        quote.connect_clicked(move |button| {
            let buffer = buffer_of(&view);
            let Some((start, end)) = buffer.selection_bounds() else {
                flash(button, "!", "先选中要引用的变更文本");
                return;
            };
            match selection_range(&buffer, &start, &end) {
                Some(range) => callback(id, range),
                None => flash(button, "!", "先选中要引用的变更文本"),
            }
        });
    }
    actions.pack_end(&quote, false, false, 0);

    card.pack_start(&actions, false, false, 0);
    card.upcast()
}

/// The whole review page: one block per file, in report order.
pub fn build(reviews: &[FileReview], wiring: &ReviewWiring) -> gtk::Widget {
    let column = vbox(0);
    class(&column, "eb-review");

    if reviews.is_empty() {
        let note = text("这个任务还没有可审阅的变更。", "eb-files-note");
        note.set_line_wrap(true);
        note.set_margin_start(12);
        note.set_margin_top(12);
        note.set_margin_bottom(12);
        column.pack_start(&note, false, false, 0);
        return column.upcast();
    }

    for file in reviews {
        let block = vbox(0);
        class(&block, "eb-review-file");

        let head = hbox(8);
        head.set_margin_start(12);
        head.set_margin_end(12);
        head.set_margin_top(10);
        head.set_margin_bottom(4);
        let name = ellipsized(&file.label, "eb-detail-file");
        name.set_hexpand(true);
        head.pack_start(&name, true, true, 0);
        head.pack_start(
            &text(if file.pending { "待审" } else { "已阅" }, "eb-file-badges"),
            false,
            false,
            0,
        );

        let mark = flat_button("eb-files-md");
        mark.add(&text("标记已阅", "eb-files-md-label"));
        match (&file.mark_blocked, file.path.as_deref()) {
            (Some(reason), _) => {
                mark.set_sensitive(false);
                mark.set_tooltip_text(Some(reason));
                let note = text(reason, "eb-review-reason");
                note.set_line_wrap(true);
                note.set_margin_start(12);
                note.set_margin_end(12);
                note.set_margin_bottom(4);
                block.pack_start(&head, false, false, 0);
                block.pack_start(&note, false, false, 0);
            }
            (None, Some(path)) => {
                let callback = wiring.mark.clone();
                let path = path.to_path_buf();
                mark.connect_clicked(move |button| {
                    if let Err(reason) = callback(path.clone()) {
                        flash(button, "!", &reason);
                    }
                });
                head.pack_end(&mark, false, false, 0);
                block.pack_start(&head, false, false, 0);
            }
            (None, None) => {
                mark.set_sensitive(false);
                mark.set_tooltip_text(Some(MARK_REFUSED));
                head.pack_end(&mark, false, false, 0);
                block.pack_start(&head, false, false, 0);
            }
        }

        for event in &file.events {
            block.pack_start(&event_card(event, &file.label, wiring), false, false, 0);
        }
        column.pack_start(&block, false, false, 0);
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

    fn pending(jump: PendingJump) -> Rc<std::cell::RefCell<Option<PendingJump>>> {
        Rc::new(std::cell::RefCell::new(Some(jump)))
    }

    fn jump(path: &str, version: u64) -> PendingJump {
        PendingJump {
            path: PathBuf::from(path),
            version,
            start_line: 2,
            end_line: 4,
        }
    }

    #[test]
    fn a_range_is_handed_back_only_for_the_reading_it_was_verified_for() {
        let cell = pending(jump("/ws/a.rs", 7));
        assert_eq!(
            take_pending(&cell, std::path::Path::new("/ws/a.rs"), Some(7)),
            Some((2, 4))
        );
        assert!(cell.borrow().is_none(), "consumed exactly once");
    }

    #[test]
    fn a_range_for_another_file_or_version_is_dropped_not_applied() {
        let other_file = pending(jump("/ws/a.rs", 7));
        assert_eq!(
            take_pending(&other_file, std::path::Path::new("/ws/b.rs"), Some(7)),
            None
        );
        assert!(other_file.borrow().is_none(), "consumed even when dropped");

        let other_version = pending(jump("/ws/a.rs", 7));
        assert_eq!(
            take_pending(&other_version, std::path::Path::new("/ws/a.rs"), Some(9)),
            None
        );
        assert!(other_version.borrow().is_none());
    }

    #[test]
    fn a_page_without_a_snapshot_still_consumes_the_range() {
        // A jump whose open failed leaves a reading with no bytes: the page
        // paints a status, and the range must not survive for the next file.
        let cell = pending(jump("/ws/a.rs", 7));
        assert_eq!(take_pending(&cell, std::path::Path::new("/ws/a.rs"), None), None);
        assert!(cell.borrow().is_none());
    }
}
