//! Small widget helpers shared by every screen.
//!
//! Three differences between GTK widgets and CSS box model drive everything
//! here, and each helper absorbs one of them:
//!
//!   * there is no `gap`. `GtkBox::spacing` is uniform per box, while the
//!     product's gaps are uneven, so odd gaps become explicit spacers
//!     ([`spacer`]).
//!   * `min-height` and `padding` are *content-box*: writing both for a CSS
//!     "32px row with 5px vertical padding" yields 42px. Rows must be expressed
//!     as `padding: 0 12px; min-height: <row height>` instead (see
//!     `ui/gtk.css`).
//!   * `gtk::Widget` is not `IsA<Container>`, so there is no generic widget-tree
//!     walk. Builders register what a test needs to measure instead.

use std::rc::Rc;

use gtk::prelude::*;

/// Add a single CSS class.
pub fn class<W: WidgetExt>(widget: &W, name: &str) {
    widget.style_context().add_class(name);
}

/// Pin the widget's X11 window background to its styled CSS background (or
/// `fallback` when that is translucent), on realize.
///
/// GTK clears exposed X regions with this background before draws run. On
/// some vendor X stacks (UOS/Kylin) the copy-scroll and panel-toggle paths
/// expose strips that the GTK draw layer then only partially repaints, and
/// whatever a draw leaves unpainted keeps the *previous frame's* content —
/// conversation widgets showed through the artifact panel as ghost blocks.
/// An opaque window background clears those strips at the X level, before
/// any GTK painting, so nothing stale can survive there.
pub fn pin_opaque_window_background<W: WidgetExt>(widget: &W, background: gtk::gdk::RGBA) {
    widget.connect_realize(move |widget| {
        if let Some(window) = widget.window() {
            // The Rust `set_background_rgba` wrapper is gone from current
            // gdk crates (deprecated upstream), and the `background-rgba`
            // property is absent from the derived X11/Win32 window classes —
            // setting it panics. Call the C function, which every GTK 3
            // build has had since 3.4.
            use glib::translate::ToGlibPtr;
            unsafe {
                gtk::gdk::ffi::gdk_window_set_background_rgba(
                    window.to_glib_none().0,
                    background.to_glib_none().0,
                );
            }
        }
    });
}

/// A horizontal `GtkBox`.
pub fn hbox(spacing: i32) -> gtk::Box {
    gtk::Box::new(gtk::Orientation::Horizontal, spacing)
}

/// A vertical `GtkBox`.
pub fn vbox(spacing: i32) -> gtk::Box {
    gtk::Box::new(gtk::Orientation::Vertical, spacing)
}

/// A fixed-height gap — the closest equivalent to a one-off CSS `gap`.
pub fn spacer(height: i32) -> gtk::Box {
    let space = vbox(0);
    space.set_size_request(-1, height);
    space
}

/// A left-aligned label with a CSS class.
pub fn text(value: &str, class_name: &str) -> gtk::Label {
    let label = gtk::Label::new(Some(value));
    label.set_xalign(0.0);
    class(&label, class_name);
    label
}

/// A label that truncates rather than forcing its container wider. Long task
/// titles would otherwise set the sidebar's minimum width.
pub fn ellipsized(value: &str, class_name: &str) -> gtk::Label {
    let label = text(value, class_name);
    label.set_ellipsize(gtk::pango::EllipsizeMode::End);
    label
}

/// A standalone glyph used as an icon stand-in.
///
/// The product ships its own icon font and SVGs; those are its assets and are
/// not copied. Homebrew's `gtk+3` also ships only the `hicolor` theme, so
/// `GtkImage::from_icon_name` renders nothing on this machine — see ui-spec
/// §10. Text glyphs are the interim stand-in.
pub fn glyph(value: &str) -> gtk::Widget {
    crate::icons::request(value, "eb-glyph")
}

/// A flat, chrome-less button — every button in the product is one of these.
pub fn flat_button(class_name: &str) -> gtk::Button {
    let button = gtk::Button::new();
    button.set_relief(gtk::ReliefStyle::None);
    class(&button, class_name);
    button
}

/// A rotating ring marking a running task. The capture shows a spinner in the
/// sidebar row while an answer streams (gtk.css note); the arc geometry,
/// colour and cadence here are our own (ui-spec §10).
///
/// The phase comes from the wall clock, not a per-instance counter: the
/// sidebar rebuilds its rows on every refresh while a stream is live, and a
/// fresh widget must resume mid-rotation rather than restart. The 40ms ticker
/// keeps a row spinning between refreshes and stops itself once the widget is
/// gone (every sidebar rebuild drops the old rows).
pub fn spinner(size: i32) -> gtk::DrawingArea {
    use std::time::{Duration, SystemTime, UNIX_EPOCH};
    let area = gtk::DrawingArea::new();
    area.set_size_request(size, size);
    area.set_halign(gtk::Align::End);
    area.set_valign(gtk::Align::Center);
    class(&area, "eb-spinner");
    area.connect_draw(move |_, cr| {
        let millis = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|since| since.as_millis() as f64)
            .unwrap_or(0.0);
        let start = (millis % 900.0) / 900.0 * std::f64::consts::TAU;
        let center = f64::from(size) / 2.0;
        cr.set_line_width(2.0);
        cr.set_line_cap(gtk::cairo::LineCap::Round);
        cr.set_source_rgba(0.0, 0.0, 0.0, 0.5); // @eb_text_tertiary
        cr.arc(
            center,
            center,
            (center - 2.0).max(1.0),
            start,
            start + std::f64::consts::TAU * 0.75,
        );
        let _ = cr.stroke();
        gtk::glib::Propagation::Proceed
    });
    let weak = area.downgrade();
    gtk::glib::timeout_add_local(Duration::from_millis(40), move || match weak.upgrade() {
        Some(widget) => {
            widget.queue_draw();
            gtk::glib::ControlFlow::Continue
        }
        None => gtk::glib::ControlFlow::Break,
    });
    area
}

/// A round-rect icon button with a single glyph inside.
///
/// `tooltip` is the accessible name as well: with no icon theme loaded, a glyph
/// is the only thing a user can see, so the tooltip carries the meaning.
pub fn icon_button(value: &str, class_name: &str, tooltip: &str) -> gtk::Button {
    let button = flat_button(class_name);
    button.set_valign(gtk::Align::Center);
    button.set_tooltip_text(Some(tooltip));
    button.add(&glyph(value));
    button
}

/// Show a widget's contents, then keep the widget itself hidden.
///
/// `gtk_widget_show_all` *returns immediately* for a widget marked
/// `no_show_all` — it does not descend into it either — so opting a widget out of
/// `show_all` before its own contents have been shown leaves those contents
/// invisible for good. That is silent: the button keeps its size and the popover
/// keeps its chrome, it just has nothing in it. Every control that starts hidden
/// and is revealed later has to be shown first and opted out second.
pub fn hide_from_show_all<W: IsA<gtk::Widget>>(widget: &W) {
    let widget: gtk::Widget = widget.clone().upcast();
    widget.show_all();
    widget.set_no_show_all(true);
    widget.set_visible(false);
}

/// Remove every child of a container.
///
/// REFRESH rebuilds regions rather than diffing them, so this runs on each
/// update. `children()` returns an owned `Vec`, which makes removing while
/// iterating safe.
pub fn clear<C: IsA<gtk::Container>>(container: &C) {
    for child in container.children() {
        // The preview host is created once. Removing it would force the next
        // Read to embed a new one; hiding it is the shell's job.
        if child.widget_name().as_str() == "eb-preview-host" {
            continue;
        }
        container.remove(&child);
    }
}

/// `TextViewExt::buffer` is nullable in the binding but never null in practice.
pub fn buffer_of(view: &gtk::TextView) -> gtk::TextBuffer {
    view.buffer().expect("a GtkTextView always has a buffer")
}

/// A popover that names a feature and says it is not in this build.
///
/// For the controls whose product behaviour was never captured — search, share,
/// a new artifact tab, code assist. Showing a plausible-looking screen would be
/// worse than saying what is missing, and silently ignoring the click is worst
/// of all: it reads as a broken app. Invented chrome, recorded in ui-spec §10.
pub fn attach_notice(button: &gtk::Button, message: &str) -> gtk::Popover {
    let popover = gtk::Popover::new(Some(button));
    popover.set_position(gtk::PositionType::Bottom);
    class(&popover, "eb-menu");
    class(&popover, "eb-missing");

    let label = gtk::Label::new(Some(message));
    label.set_line_wrap(true);
    label.set_max_width_chars(36);
    label.set_xalign(0.0);
    class(&label, "eb-missing-label");
    popover.add(&label);

    // Show the label now — a popover is sized from the requisition of what it
    // holds, so a label that never got shown would size the popup to its own
    // empty chrome.
    hide_from_show_all(&popover);

    button.connect_clicked({
        let popover = popover.clone();
        move |_| popover.popup()
    });
    popover
}

/// Swap a button's glyph, and its tooltip, for a moment.
///
/// Copying is invisible — the clipboard has no view — so a button that only
/// copies looks like a button that does nothing. GTK has no toast, and the glyph
/// is the feedback.
pub fn flash(button: &gtk::Button, value: &str, tooltip: &str) {
    let button = button.clone();
    let Some(child) = button.child() else {
        return;
    };
    let previous_tooltip = button.tooltip_text();
    button.set_tooltip_text(Some(tooltip));

    // Icons are GtkImage now; text glyphs are GtkLabel. Handle both by swapping
    // the child for a temporary label, then restoring the original icon.
    if let Ok(label) = child.clone().downcast::<gtk::Label>() {
        let glyph = label.text().to_string();
        label.set_text(value);
        gtk::glib::timeout_add_local_once(std::time::Duration::from_millis(1200), move || {
            label.set_text(&glyph);
            button.set_tooltip_text(previous_tooltip.as_deref());
        });
        return;
    }

    button.remove(&child);
    let label = gtk::Label::new(Some(value));
    class(&label, "eb-glyph");
    button.add(&label);
    label.show();
    gtk::glib::timeout_add_local_once(std::time::Duration::from_millis(1200), move || {
        button.remove(&label);
        button.add(&child);
        child.show();
        button.set_tooltip_text(previous_tooltip.as_deref());
    });
}

/// Attach a single-select popover to `button`.
///

/// A menu whose rows are read from a callback every time it opens. Workspace
/// names change while the composer stays mounted, so they cannot use the
/// static `attach_menu` item slice.
pub fn attach_dynamic_menu(
    button: &gtk::Button,
    items: Rc<dyn Fn() -> Vec<String>>,
    selection: Rc<std::cell::Cell<usize>>,
    position: gtk::PositionType,
    on_pick: Rc<dyn Fn(usize)>,
) -> gtk::Popover {
    let popover = gtk::Popover::new(Some(button));
    popover.set_position(position);
    class(&popover, "eb-menu");

    let column = gtk::Box::new(gtk::Orientation::Vertical, 0);
    class(&column, "eb-menu-body");
    popover.add(&column);
    hide_from_show_all(&popover);

    popover.connect_show({
        let column = column.clone();
        let items = items.clone();
        let selection = selection.clone();
        let on_pick = on_pick.clone();
        let popover = popover.clone();
        move |_| {
            for child in column.children() {
                column.remove(&child);
            }
            let values = items();
            let selected = selection.get();
            for (index, item) in values.iter().enumerate() {
                let row = flat_button("eb-menu-item");
                row.set_tooltip_text(Some(item));
                row.add(&text(item, "eb-menu-item-label"));
                if index == selected {
                    class(&row, "eb-menu-item-active");
                }
                row.connect_clicked({
                    let popover = popover.clone();
                    let on_pick = on_pick.clone();
                    move |_| {
                        popover.popdown();
                        on_pick(index);
                    }
                });
                column.pack_start(&row, false, false, 0);
            }
            column.show_all();
        }
    });

    button.connect_clicked({
        let popover = popover.clone();
        move |_| popover.popup()
    });

    popover
}

/// The product's dropdowns are portalled `wb-popover` nodes positioned against
/// their trigger; `GtkPopover` is the same idea and already handles the grab,
/// click-outside dismissal and Escape. Rows are plain buttons rather than a
/// `GtkListBox` so the styling does not depend on which theme is installed.
///
/// `selection` is only read, to mark the current row; it is repainted every time
/// the menu opens, because a closure built here never runs again. `on_pick`
/// receives the index of the chosen row, and the caller is what actually changes
/// state.
pub fn attach_menu(
    button: &gtk::Button,
    items: &[&'static str],
    selection: Rc<std::cell::Cell<usize>>,
    position: gtk::PositionType,
    on_pick: Rc<dyn Fn(usize)>,
) -> gtk::Popover {
    attach_menu_with_note(button, items, selection, position, on_pick, None)
}

/// [`attach_menu`] with a non-interactive footer explaining the menu's scope.
pub fn attach_menu_with_note(
    button: &gtk::Button,
    items: &[&'static str],
    selection: Rc<std::cell::Cell<usize>>,
    position: gtk::PositionType,
    on_pick: Rc<dyn Fn(usize)>,
    note: Option<&str>,
) -> gtk::Popover {
    let popover = gtk::Popover::new(Some(button));
    popover.set_position(position);
    class(&popover, "eb-menu");

    let column = gtk::Box::new(gtk::Orientation::Vertical, 0);
    class(&column, "eb-menu-body");
    let mut rows: Vec<gtk::Button> = Vec::new();
    for (index, item) in items.iter().enumerate() {
        let row = flat_button("eb-menu-item");
        row.set_tooltip_text(Some(item));
        row.add(&text(item, "eb-menu-item-label"));
        row.connect_clicked({
            let popover = popover.clone();
            let on_pick = on_pick.clone();
            move |_| {
                popover.popdown();
                on_pick(index);
            }
        });
        column.pack_start(&row, false, false, 0);
        rows.push(row);
    }
    if let Some(note) = note {
        let note = text(note, "eb-menu-note");
        note.set_line_wrap(true);
        note.set_max_width_chars(34);
        note.set_xalign(0.0);
        column.pack_start(&note, false, false, 0);
    }
    popover.add(&column);

    popover.connect_show(move |_| {
        let selected = selection.get();
        for (index, row) in rows.iter().enumerate() {
            let context = row.style_context();
            if index == selected {
                context.add_class("eb-menu-item-active");
            } else {
                context.remove_class("eb-menu-item-active");
            }
        }
    });

    // Show the rows now but keep the popover itself hidden, so the first
    // `popup()` measures a built tree — and the window's `show_all()` must not
    // reveal menus that were never opened.
    hide_from_show_all(&popover);

    button.connect_clicked({
        let popover = popover.clone();
        move |_| popover.popup()
    });

    popover
}

/// A vertical box that can shrink to one pixel, then wraps children that asked
/// to be wider than the width they were actually given.
///
/// `GtkTextView` reports the longest line as its minimum width, and that
/// minimum is what the message scroller turns into a horizontal scrollbar.
/// A wrapping label with `width_chars(1)` usually does not, but a run with no
/// break still can. Callers that put prose in the message column use this so
/// the column stays the design width and the text wraps inside it.
pub fn wrap_column(spacing: i32) -> gtk::Box {
    WrapColumn::new(spacing).upcast()
}

mod column {
    use gtk::glib;
    use gtk::prelude::*;
    use gtk::subclass::prelude::*;

    glib::wrapper! {
        pub struct WrapColumn(ObjectSubclass<imp::WrapColumn>)
            @extends gtk::Box, gtk::Container, gtk::Widget,
            @implements gtk::Buildable, gtk::Orientable;
    }

    impl WrapColumn {
        pub fn new(spacing: i32) -> Self {
            glib::Object::builder()
                .property("orientation", gtk::Orientation::Vertical)
                .property("spacing", spacing)
                .build()
        }
    }

    mod imp {
        use super::*;

        #[derive(Default)]
        pub struct WrapColumn;

        #[glib::object_subclass]
        impl ObjectSubclass for WrapColumn {
            const NAME: &'static str = "EbWrapColumn";
            type Type = super::WrapColumn;
            type ParentType = gtk::Box;
        }

        impl ObjectImpl for WrapColumn {}

        impl WidgetImpl for WrapColumn {
            fn preferred_width(&self) -> (i32, i32) {
                let (_min, nat) = self.parent_preferred_width();
                (1, nat.max(1))
            }

            fn preferred_width_for_height(&self, height: i32) -> (i32, i32) {
                let (_min, nat) = self.parent_preferred_width_for_height(height);
                (1, nat.max(1))
            }

            fn size_allocate(&self, allocation: &gtk::Allocation) {
                self.parent_size_allocate(allocation);
                let width = allocation.width();
                if width <= 1 {
                    return;
                }
                for child in self.obj().children() {
                    if !child.is_visible() {
                        continue;
                    }
                    let current = child.allocation();
                    // Already inside the column: leave short text at its own
                    // width so a user bubble still hugs.
                    if current.width() <= width {
                        continue;
                    }
                    let start = (current.x() - allocation.x()).max(0);
                    let child_width = (width - start * 2).max(1);
                    child.size_allocate(&gtk::Allocation::new(
                        current.x(),
                        current.y(),
                        child_width,
                        current.height().max(1),
                    ));
                }
            }
        }

        impl ContainerImpl for WrapColumn {}
        impl BoxImpl for WrapColumn {}
    }
}

use column::WrapColumn;

/// Initialise GTK once for widget tests, and only on the thread that won the
/// race: macOS aborts `gtk_init` off the main thread, and CI has no display.
/// `None` means "skipping is required".
#[cfg(test)]
pub(crate) fn try_init_gtk_for_test() -> Option<std::thread::ThreadId> {
    use std::sync::OnceLock;
    static INIT: OnceLock<Option<std::thread::ThreadId>> = OnceLock::new();
    let thread = std::thread::current().id();
    let winner = INIT.get_or_init(|| {
        std::panic::catch_unwind(|| gtk::init().is_ok())
            .unwrap_or(false)
            .then_some(thread)
    });
    winner.filter(|winner| *winner == thread)
}
