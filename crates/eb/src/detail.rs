//! The artifact panel — the product's `detail-panel-container`, 579 wide.
//!
//! Measured against the live capture (ui-spec §4.4):
//!
//! ```text
//! y=0    header   579x64, padding 0 16px, 4px gap, white
//!          tabs   475x32: the active tab is 240x32 on #f2f2f2, radius 8,
//!                 `padding: 0 8px`, 4px gap; then a 32x32 add button
//!          acts   68x32 = two 32px buttons
//! y=64   toolbar  579x72: file name and its actions
//! y=136  code     579x708: a 68px line-number gutter at x=861 and the code
//!                 column at x=929, 20px lines of 14px monospace
//! ```
//!
//! The real client embeds a Monaco editor. A `GtkTextView` cannot render syntax
//! colours, so the code is shown as plain monospace — the frame is faithful, the
//! highlighting is not (ui-spec §10).

use std::cell::{Cell, RefCell};
use std::path::PathBuf;
use std::rc::Rc;

use gtk::prelude::*;

use crate::delivery_view::{self, DeliveryWiring};
use crate::model::Artifact;
use crate::review_view::{self, ReviewWiring};
use crate::structured_view::{self, StructuredView};
use crate::widgets::*;
use eb_api::contrib::Contribs;
use eb_api::delivery::{DeliveryRow, ExportReport};
use eb_api::files::Access;
use eb_api::media::ImageFormat;
use eb_api::reading::{FileRow, QuoteRange, ReadStatus, Reading};
use eb_api::review::FileReview;
use eb_api::structured::kind_for_path;

/// Which page the panel body shows. `Artifacts` is the written-files tab
/// strip; `Files` is the V1 registry list plus the current reading.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum PanelPage {
    Artifacts,
    Files,
    /// V2 change review: one card per reported change event.
    Review,
    /// V3 delivery: the final-artifact marks, their bound versions, and the
    /// batch export with its per-item account.
    Delivery,
}

/// Actions the files page needs from the shell: every one is an explicit
/// user request, so the model only ever sees intentional opens.
#[derive(Clone)]
pub struct FilesWiring {
    /// Open a listed file — an explicit read at the user cap.
    pub open: Rc<dyn Fn(String)>,
    /// 「查看新版」: re-read the current snapshot's path.
    pub reload: Rc<dyn Fn()>,
    /// Pin or unpin the current reading.
    pub pin: Rc<dyn Fn(bool)>,
    /// Quote the text selection into the composer. The range is in
    /// snapshot coordinates — the model slices stored bytes, never disk.
    pub quote: Rc<dyn Fn(QuoteRange)>,
    /// Authorize one outside-workspace file, then open it.
    pub grant: Rc<dyn Fn(String)>,
    /// Resolve a markdown `![alt](src)` to an authorized local path. The
    /// model decides; the `Err` text is the refusal reason to display.
    pub resolve_image: Rc<dyn Fn(&str) -> Result<PathBuf, String>>,
    /// 「Open externally」: re-checks authorization and object identity at
    /// action time, then hands the path to the OS default app. `Err` is
    /// the refusal reason.
    pub open_external: Rc<dyn Fn() -> Result<(), String>>,
    /// Report decoded bytes held by rendered embedded images, keyed by
    /// reading path — they are a decoded-image cache and count toward the
    /// snapshot budget. Deferred to idle time by the caller. `Err` means
    /// the budget refused the charge: the caller must release the decoded
    /// widgets it just built (a rebuild re-renders with images refused).
    pub report_aux: Rc<dyn Fn(String, usize) -> Result<(), String>>,
    /// Would `bytes` more decoded image bytes still fit the snapshot
    /// budget for the reading at `path`? Asked BEFORE decoding so an
    /// over-budget embedded image is refused up front.
    pub aux_fits: Rc<dyn Fn(&str, usize) -> bool>,
}

#[derive(Clone)]
pub struct Wiring {
    /// The panel's own collapse button.
    pub close: Rc<dyn Fn()>,
    /// A tab's `×`: dismiss that one file, not the panel.
    pub tab_close: Rc<dyn Fn(usize)>,
    /// The "expand" button in the header.
    pub expand: Rc<dyn Fn()>,
    /// Open one dsh component-host plugin in the side panel.
    pub plugin: Rc<dyn Fn(&'static str)>,
    /// The V1 files page's store callbacks.
    pub files: FilesWiring,
    /// The V2 change-review page's store callbacks.
    pub review: ReviewWiring,
    /// The V3 delivery page's store callbacks.
    pub delivery: DeliveryWiring,
}

pub struct Detail {
    pub root: gtk::Box,
    pub header: gtk::Box,
    /// Repopulated on every refresh.
    pub tabs: gtk::Box,
    /// Repopulated on every refresh.
    pub body: gtk::Box,
    /// The scroller around `tabs`. Hidden while the page owns the tab strip.
    tabs_scroll: gtk::ScrolledWindow,
    /// The header `+`. Hidden with the native tab strip.
    add: gtk::Button,
    /// The files behind the tab strip and which one is shown. Tab clicks
    /// mutate `selected` and rebuild through the same `rebuild` the refresh
    /// uses, so the panel needs no round-trip through the store.
    view: Rc<RefCell<ArtifactView>>,
}

struct ArtifactView {
    tabs: gtk::Box,
    body: gtk::Box,
    files: Vec<Artifact>,
    selected: usize,
    tab_close: Rc<dyn Fn(usize)>,
    /// Which page `body` is showing.
    page: PanelPage,
    /// Chrome widgets hidden while the files page owns the panel.
    header: gtk::Box,
    tabs_scroll: gtk::ScrolledWindow,
    add: gtk::Button,
    /// Last data `fill_files` saw, kept so page toggles rebuild without a
    /// store round-trip.
    files_rows: Vec<FileRow>,
    files_reading: Option<FilesReading>,
    files_key: Option<String>,
    /// The user asked for the list even though a reading exists.
    show_files_list: bool,
    /// 成品/源码 mode for the current markdown reading: `(path, rendered)`.
    /// Kept across signature refreshes so an agent update does not flip
    /// the user's chosen view back.
    files_md_mode: Option<(String, bool)>,
    /// The code view's text widget, for selection→quote mapping.
    code_view: Option<gtk::TextView>,
    files_wiring: FilesWiring,
    /// V2 review rows the last `fill_review` saw, and the signature they
    /// came with — a refresh that changes nothing must not churn the tree.
    review_rows: Vec<FileReview>,
    review_key: Option<String>,
    review_wiring: ReviewWiring,
    /// V3 delivery rows the last `fill_delivery` saw, the signature they came
    /// with, and the last export's per-item account.
    delivery_rows: Vec<DeliveryRow>,
    delivery_key: Option<String>,
    delivery_report: Option<ExportReport>,
    delivery_wiring: DeliveryWiring,
    /// 结构化/原文 mode for the current CSV/JSON reading, keyed on the path
    /// so an agent update does not flip the user's chosen view back.
    structured_mode: Option<(String, StructuredView)>,
    /// The tab strip already built for exactly these (name, content) pairs; a
    /// refresh that changes nothing must not churn the widget tree (see the
    /// old `shown` note: a freshly created text view can paint blank
    /// offscreen).
    built: Option<Vec<(String, String)>>,
}

/// Owned display data for an image snapshot: header dims for the status
/// line plus the encoded bytes to decode — cloned only when the reading's
/// signature changes, like the text.
#[derive(Clone)]
struct FilesImage {
    width: u32,
    height: u32,
    format: &'static str,
    bytes: Vec<u8>,
}

/// Owned display data for a PDF snapshot: the document itself plus the
/// policy that says which page may be shown, at what size, and when a
/// request is refused. Cloned only when the reading's signature changes.
#[derive(Clone)]
struct FilesPdf {
    bytes: Rc<Vec<u8>>,
    document: eb_api::pdf::PdfDocument,
}

/// Owned display data for the current [`Reading`]. The snapshot text is
/// cloned only when the reading's signature changes — a refresh must not
/// copy megabytes to discover nothing moved. `text` is `Rc` so toolbar
/// closures can share it without another copy.
#[derive(Clone)]
struct FilesReading {
    path: String,
    label: String,
    status: ReadStatus,
    detail: Option<String>,
    version: Option<u64>,
    file_size: u64,
    shown_bytes: usize,
    pending_update: bool,
    object_replaced: bool,
    pinned: bool,
    text: Option<Rc<str>>,
    image: Option<FilesImage>,
    pdf: Option<FilesPdf>,
    /// A DOCX read-only preview; the host paints the model, never the file.
    office: Option<eb_api::office::DocxDocument>,
    /// An HTML/SVG static preview plus the list of what it refused to run
    /// or load.
    web: Option<eb_api::web::WebDocument>,
    /// `.md`/`.markdown`/`.mdown`/`.mkd` — earns the 成品/源码 toggle.
    is_markdown: bool,
}

fn is_markdown_path(path: &std::path::Path) -> bool {
    path.extension()
        .and_then(|ext| ext.to_str())
        .is_some_and(|ext| {
            matches!(
                ext.to_ascii_lowercase().as_str(),
                "md" | "markdown" | "mdown" | "mkd"
            )
        })
}

fn files_reading_of(reading: &Reading) -> FilesReading {
    let snapshot = reading.snapshot.as_ref();
    FilesReading {
        path: reading.path.to_string_lossy().into_owned(),
        label: reading.label.clone(),
        status: reading.status,
        detail: reading.detail.clone(),
        version: snapshot.map(|s| s.version),
        file_size: snapshot.map(|s| s.file_size).unwrap_or(0),
        shown_bytes: snapshot.map(|s| s.bytes.len()).unwrap_or(0),
        pending_update: reading.pending_update,
        object_replaced: reading.object_replaced,
        pinned: reading.pinned,
        text: snapshot.and_then(|s| s.text()).map(Rc::from),
        image: snapshot.and_then(|s| {
            s.image.map(|meta| FilesImage {
                width: meta.width,
                height: meta.height,
                format: match meta.format {
                    ImageFormat::Png => "PNG",
                    ImageFormat::Jpeg => "JPEG",
                },
                bytes: s.bytes.clone(),
            })
        }),
        pdf: snapshot.and_then(|s| {
            s.pdf.clone().map(|document| FilesPdf {
                bytes: Rc::new(s.bytes.clone()),
                document,
            })
        }),
        office: snapshot.and_then(|s| s.office.clone()),
        web: snapshot.and_then(|s| s.web.clone()),
        is_markdown: is_markdown_path(&reading.path),
    }
}

/// Identity of everything the files page paints. Text content is covered by
/// the snapshot version — same version means same bytes.
fn files_signature(rows: &[FileRow], reading: Option<&Reading>) -> String {
    let mut key = String::new();
    for row in rows {
        key.push_str(&format!(
            "{:?}|{}|{:?}|{:?}|{:?}\n",
            row.path, row.label, row.access, row.state, row.sources
        ));
    }
    if let Some(reading) = reading {
        let snap = reading.snapshot.as_ref();
        key.push_str(&format!(
            "R|{}|{}|{:?}|{:?}|{:?}|{}|{}|{}|{}|{}|{}|{}|{}|{}",
            reading.path.display(),
            reading.label,
            reading.status,
            reading.detail,
            snap.map(|s| s.version),
            snap.map(|s| s.file_size).unwrap_or(0),
            reading.pending_update,
            reading.object_replaced,
            reading.pinned,
            snap.map(|s| s.bytes.len()).unwrap_or(0),
            snap.is_some_and(|s| s.image.is_some()),
            snap.is_some_and(|s| s.pdf.is_some()),
            snap.is_some_and(|s| s.office.is_some()),
            snap.is_some_and(|s| s.web.is_some()),
        ));
    }
    key
}

fn rebuild(view: &Rc<RefCell<ArtifactView>>) {
    let (tabs, body, header, tabs_scroll, add) = {
        let view = view.borrow();
        (
            view.tabs.clone(),
            view.body.clone(),
            view.header.clone(),
            view.tabs_scroll.clone(),
            view.add.clone(),
        )
    };
    // Back from the files page: the native chrome belongs to this page.
    header
        .style_context()
        .remove_class("eb-detail-header-compact");
    reveal(&tabs_scroll);
    reveal(&add);
    clear(&tabs);
    clear(&body);
    let (selected, names) = {
        let view = view.borrow();
        (
            view.selected,
            view.files
                .iter()
                .map(|f| f.name.clone())
                .collect::<Vec<_>>(),
        )
    };
    let tab_close = view.borrow().tab_close.clone();
    for (index, name) in names.iter().enumerate() {
        tabs.pack_start(
            &tab(name, index == selected, tab_close.clone(), view, index),
            false,
            false,
            0,
        );
    }
    let mut code_view = None;
    {
        let view_for_copy = Rc::clone(view);
        let view = view.borrow();
        if let Some(file) = view.files.get(selected) {
            body.pack_start(&toolbar(&file.name, &view_for_copy), false, false, 0);
            let (scroll, text_view) = code(&file.code);
            code_view = Some(text_view);
            body.pack_start(&scroll, true, true, 0);
        }
    }
    view.borrow_mut().code_view = code_view;
    tabs.show_all();
    body.show_all();
    // Children created after the window's first `show_all` are *visible* but
    // never *allocated*: `show_all` alone does not queue a resize, and a
    // `GtkViewport` swallows resize propagations from its child (scrolling,
    // not relayout, is its answer to a growing child). Queue the relayout on
    // the window itself; the live frame clock runs it before the next paint,
    // and `selftest::snapshot` re-allocates explicitly for offscreen captures.
    if let Some(window) = tabs
        .ancestor(gtk::Window::static_type())
        .and_then(|widget| widget.downcast::<gtk::Window>().ok())
    {
        window.queue_resize();
    }
}

/// One panel-header control: a 32x32 ghost button carrying a 20px mark from
/// the generated icon set. Every control in the header goes through this, so
/// the row stays one family — same size, same weight, same hover.
fn header_action(icon: &str, tooltip: &str) -> gtk::Button {
    let button = flat_button("eb-icon");
    button.set_valign(gtk::Align::Center);
    button.set_tooltip_text(Some(tooltip));
    button.add(&crate::icons::named(icon, 20, "eb-glyph"));
    button
}

/// The hairline between two groups of header controls.
fn group_separator() -> gtk::Widget {
    let separator = gtk::Separator::new(gtk::Orientation::Vertical);
    class(&separator, "eb-detail-group-separator");
    separator.upcast()
}

/// The overflow menu: the two global UI-plugin launchers. They open a plugin
/// surface anchored on the panel, so they are not panel actions and do not
/// belong in the panel's own action row.
fn plugin_menu(button: &gtk::Button, plugin: &Rc<dyn Fn(&'static str)>) {
    let popover = gtk::Popover::new(Some(button));
    popover.set_position(gtk::PositionType::Bottom);
    class(&popover, "eb-menu");
    let column = vbox(0);
    class(&column, "eb-menu-body");
    for (label, id) in [
        ("主题 UI 插件", "ui-theme"),
        ("反馈 UI 插件", "ui-message-feedback"),
    ] {
        let row = flat_button("eb-menu-item");
        row.add(&text(label, "eb-menu-item-label"));
        let plugin = plugin.clone();
        let popover = popover.clone();
        row.connect_clicked(move |_| {
            popover.popdown();
            plugin(id);
        });
        column.pack_start(&row, false, false, 0);
    }
    popover.add(&column);
    column.show_all();
    hide_from_show_all(&popover);
    popover.popup();
}

pub fn build(wiring: &Wiring, contribs: &Contribs) -> Detail {
    let root = vbox(0);
    class(&root, "eb-detail");
    // X-level backstop for the whole panel: exposed strips of the panel's
    // own window clear to white instead of keeping the conversation pixels
    // that sat underneath before the panel opened (UOS/Kylin).
    crate::widgets::pin_opaque_window_background(
        &root.clone().upcast::<gtk::Widget>(),
        gtk::gdk::RGBA::new(1.0, 1.0, 1.0, 1.0),
    );

    // ---- tab strip ------------------------------------------------------
    let header = hbox(4);
    class(&header, "eb-detail-header");

    let tabs = hbox(4);
    tabs.set_valign(gtk::Align::Center);
    // Like the code view below, the strip must not forward its natural width:
    // two 240px tabs would push the header — and with it the whole panel — past
    // the 580px share, and GtkPaned's resize-child semantics would snap the
    // sash to that request. Overflow scrolls sideways instead.
    let tabs_scroll = gtk::ScrolledWindow::new(gtk::Adjustment::NONE, gtk::Adjustment::NONE);
    tabs_scroll.set_policy(gtk::PolicyType::External, gtk::PolicyType::Never);
    tabs_scroll.set_propagate_natural_width(false);
    tabs_scroll.set_min_content_width(120);
    tabs_scroll.set_valign(gtk::Align::Center);
    tabs_scroll.add(&tabs);
    // The header's expanding child: without this the scroller sits at its
    // 120px minimum and the strip clips the tabs to nothing.
    header.pack_start(&tabs_scroll, true, true, 0);

    // Every control in this row is one 20px mark from the generated icon set,
    // so the header cannot mix a PNG mark with a 13px text glyph again — that
    // mix is what made the row read as two unrelated families.
    let add = header_action("plus", "New tab");
    attach_notice(&add, contribs.notice("detail.new_tab"));
    header.pack_start(&add, false, false, 0);

    let actions = hbox(4);
    actions.set_valign(gtk::Align::Center);
    header.pack_end(&actions, false, false, 0);

    // The window-level group and the overflow are built here and packed with
    // the page toggles below, once `view` exists: the row reads
    // [pages] | [window] | [overflow], left to right.
    let expand = header_action("expand", "Give the panel the whole window");
    expand.connect_clicked({
        let expand = wiring.expand.clone();
        move |_| expand()
    });

    let close = header_action("collapse", "Hide artifact panel");
    close.connect_clicked({
        let close = wiring.close.clone();
        move |_| close()
    });

    // The two UI-plugin launchers are global, not panel actions — they open a
    // plugin surface anchored on the panel — so they sit behind one overflow
    // control instead of standing in the panel's own action row.
    let overflow = header_action("chevron-down", "More");
    overflow.connect_clicked({
        let plugin = wiring.plugin.clone();
        move |button| plugin_menu(button, &plugin)
    });

    root.pack_start(&header, false, false, 0);

    let body = vbox(0);
    body.set_vexpand(true);
    root.pack_start(&body, true, true, 0);

    // Windows embeds WebView2 in this area. It is created once, skipped by
    // `clear`, and hidden rather than destroyed. macOS does not pack a host
    // widget: the web view is a subview of the window. Linux packs a socket
    // for the WebKitGTK helper. `EB_PREVIEW=native` leaves it out.
    #[cfg(windows)]
    {
        let anchor = gtk::DrawingArea::new();
        anchor.set_widget_name("eb-preview-host");
        anchor.set_hexpand(true);
        anchor.set_vexpand(true);
        hide_from_show_all(&anchor);
        body.pack_start(&anchor, true, true, 0);
        crate::preview_host::attach(anchor);
    }
    #[cfg(target_os = "linux")]
    if crate::shell::preview_defaults_to_webview() {
        let anchor = gtk::Socket::new();
        anchor.set_widget_name("eb-preview-host");
        anchor.set_hexpand(true);
        anchor.set_vexpand(true);
        anchor.set_can_focus(true);
        hide_from_show_all(&anchor);
        body.pack_start(&anchor, true, true, 0);
        crate::preview_host::attach_socket(anchor);
    }

    let view = Rc::new(RefCell::new(ArtifactView {
        tabs: tabs.clone(),
        body: body.clone(),
        files: Vec::new(),
        selected: 0,
        tab_close: wiring.tab_close.clone(),
        page: PanelPage::Artifacts,
        header: header.clone(),
        tabs_scroll: tabs_scroll.clone(),
        add: add.clone(),
        files_rows: Vec::new(),
        files_reading: None,
        files_key: None,
        show_files_list: false,
        files_md_mode: None,
        code_view: None,
        files_wiring: wiring.files.clone(),
        review_rows: Vec::new(),
        review_key: None,
        review_wiring: wiring.review.clone(),
        delivery_rows: Vec::new(),
        delivery_key: None,
        delivery_report: None,
        delivery_wiring: wiring.delivery.clone(),
        structured_mode: None,
        built: None,
    }));

    // The files-page toggle sits leftmost in the icon cluster. It flips the
    // body between the artifact strip and the V1 registry list; the rebuild
    // uses the data the last `fill`/`fill_files` cached, so no store round
    // trip is needed for the switch itself.
    let files_toggle = header_action("menu", "Task files");
    files_toggle.connect_clicked({
        let view = Rc::downgrade(&view);
        move |_| {
            let Some(view) = view.upgrade() else { return };
            let page = match view.borrow().page {
                PanelPage::Artifacts => PanelPage::Files,
                PanelPage::Files => PanelPage::Artifacts,
                PanelPage::Review | PanelPage::Delivery => PanelPage::Files,
            };
            view.borrow_mut().page = page;
            rebuild_current(&view);
        }
    });

    // The V3 delivery page toggle: the panel's fourth page. Marking, binding
    // and exporting all live behind it.
    let delivery_toggle = header_action("share", "Delivery");
    delivery_toggle.connect_clicked({
        let view = Rc::downgrade(&view);
        move |_| {
            let Some(view) = view.upgrade() else { return };
            let page = match view.borrow().page {
                PanelPage::Delivery => PanelPage::Artifacts,
                _ => PanelPage::Delivery,
            };
            view.borrow_mut().page = page;
            rebuild_current(&view);
        }
    });

    // The V2 review page toggle: the panel's third page, beside the files
    // toggle. Switching back leaves through the same button.
    let review_toggle = header_action("check", "Change review");
    review_toggle.connect_clicked({
        let view = Rc::downgrade(&view);
        move |_| {
            let Some(view) = view.upgrade() else { return };
            let page = match view.borrow().page {
                PanelPage::Review => PanelPage::Artifacts,
                _ => PanelPage::Review,
            };
            view.borrow_mut().page = page;
            rebuild_current(&view);
        }
    });

    // The row, left to right: the three panel pages, then the window-level
    // actions, then the overflow. The `+` is its own group on the far side of
    // the tab strip, which already separates it from everything here.
    actions.pack_start(&files_toggle, false, false, 0);
    actions.pack_start(&delivery_toggle, false, false, 0);
    actions.pack_start(&review_toggle, false, false, 0);
    actions.pack_start(&group_separator(), false, false, 0);
    actions.pack_start(&expand, false, false, 0);
    actions.pack_start(&close, false, false, 0);
    actions.pack_start(&group_separator(), false, false, 0);
    actions.pack_start(&overflow, false, false, 0);

    Detail {
        root,
        header,
        tabs,
        body,
        tabs_scroll,
        add,
        view,
    }
}

/// Rebuild the tab strip and the editor frame for the task's written files.
///
/// `show_all` at the end is required, not cosmetic: the children are created
/// after the window's first `show_all`, and a newly created widget is not
/// visible until it is shown.
pub fn fill(detail: &Detail, files: &[Artifact]) {
    if files.is_empty() {
        return;
    }
    // Name *and* content: a rewrite of the newest file keeps the single-entry
    // name list identical, and the editor must still refresh.
    let key: Vec<(String, String)> = files
        .iter()
        .map(|file| (file.name.clone(), file.code.clone()))
        .collect();
    {
        let mut view = detail.view.borrow_mut();
        if view.built.as_ref() == Some(&key) {
            return;
        }
        let newest_changed = view
            .files
            .last()
            .map(|file| file.name.as_str())
            .unwrap_or("")
            != files.last().map(|file| file.name.as_str()).unwrap_or("");
        view.files = files.to_vec();
        if newest_changed {
            // A fresh file takes the stage; a tab closed away falls back to
            // the last remaining one.
            view.selected = files.len() - 1;
        } else {
            view.selected = view.selected.min(files.len() - 1);
        }
    }
    rebuild(&detail.view);
    detail.view.borrow_mut().built = Some(key);
}

/// Drop the native editor and show the preview host.
///
/// `built` is cleared so the next native `fill` cannot reuse the previous
/// content key. The host widget, when one is packed into `body`, stays.
pub fn detach_native_body(detail: &Detail) {
    detail.view.borrow_mut().built = None;
    let body = detail.body.clone();
    for child in body.children() {
        if child.widget_name().as_str() == "eb-preview-host" {
            continue;
        }
        let context = child.style_context();
        if context.has_class("eb-detail-toolbar") || context.has_class("eb-code-scroll") {
            body.remove(&child);
        }
    }
    conceal(&detail.tabs_scroll);
    conceal(&detail.add);
    // The page draws the document tabs, so this row is only the four icon
    // buttons. Drop the 64px tab-strip height or they float in an empty band
    // above the page's own bar.
    class(&detail.header, "eb-detail-header-compact");
    show_host(detail, true);
}

/// Put the native tab strip and `+` back before `fill`.
pub fn show_native_chrome(detail: &Detail) {
    detail
        .header
        .style_context()
        .remove_class("eb-detail-header-compact");
    reveal(&detail.tabs_scroll);
    reveal(&detail.add);
}

/// Show or hide the host.
///
/// On macOS the host is a web view aligned to `body`. On Windows it is the
/// `eb-preview-host` drawing area packed into `body`. On Linux the same name
/// is a socket, unless `EB_PREVIEW=native`.
pub fn show_host(detail: &Detail, visible: bool) {
    for child in detail.body.children() {
        if child.widget_name().as_str() != "eb-preview-host" {
            continue;
        }
        if visible {
            child.set_no_show_all(false);
            child.show_all();
        } else {
            conceal(&child);
        }
    }
    if visible {
        crate::preview_host::present(detail.body.upcast_ref());
    } else {
        crate::preview_host::dismiss();
    }
}

fn conceal(widget: &impl IsA<gtk::Widget>) {
    let widget = widget.clone().upcast::<gtk::Widget>();
    if widget.is_no_show_all() && !widget.is_visible() {
        return;
    }
    hide_from_show_all(&widget);
}

fn reveal(widget: &impl IsA<gtk::Widget>) {
    let widget = widget.clone().upcast::<gtk::Widget>();
    widget.set_no_show_all(false);
    widget.show_all();
}

/// Select one of the panel's tabs — used when a conversation artifact card is
/// clicked. A no-op while the panel holds no files.
pub fn select(detail: &Detail, index: usize) {
    {
        let mut view = detail.view.borrow_mut();
        if index >= view.files.len() || view.selected == index {
            return;
        }
        view.selected = index;
    }
    rebuild(&detail.view);
}

/// The page the panel body is showing.
pub fn page(detail: &Detail) -> PanelPage {
    detail.view.borrow().page
}

/// Switch pages and rebuild from cached data. The shell calls this when the
/// available content changes (e.g. the last file row disappears).
pub fn set_page(detail: &Detail, page: PanelPage) {
    detail.view.borrow_mut().page = page;
    rebuild_current(&detail.view);
}

/// Feed the files page the task's registry rows and current reading. The
/// widget tree only rebuilds when the painted signature changes, and the
/// snapshot text is cloned only then — a refresh per streamed token must
/// not copy the file.
pub fn fill_files(detail: &Detail, rows: &[FileRow], reading: Option<&Reading>) {
    let key = files_signature(rows, reading);
    {
        let mut view = detail.view.borrow_mut();
        // A jump has to paint its range even when the reading it opened is
        // already the one on screen — the signature alone would not rebuild.
        let pending = view.review_wiring.pending_range.borrow().is_some();
        if view.files_key.as_deref() == Some(key.as_str()) && !pending {
            return;
        }
        view.files_rows = rows.to_vec();
        view.files_reading = reading.map(files_reading_of);
        view.files_key = Some(key);
    }
    if page(detail) == PanelPage::Files {
        rebuild_files(&detail.view);
    }
}

fn rebuild_current(view: &Rc<RefCell<ArtifactView>>) {
    let page = view.borrow().page;
    match page {
        PanelPage::Artifacts => rebuild(view),
        PanelPage::Files => rebuild_files(view),
        PanelPage::Review => rebuild_review(view),
        PanelPage::Delivery => rebuild_delivery(view),
    }
}

/// Feed the delivery page the task's registry rows and the last export's
/// account. Like the other pages, the tree only rebuilds when the painted
/// signature changes.
pub fn fill_delivery(detail: &Detail, rows: &[DeliveryRow], report: Option<&ExportReport>) {
    let key = delivery_signature(rows, report);
    {
        let mut view = detail.view.borrow_mut();
        if view.delivery_key.as_deref() == Some(key.as_str()) {
            return;
        }
        view.delivery_rows = rows.to_vec();
        view.delivery_report = report.cloned();
        view.delivery_key = Some(key);
    }
    if page(detail) == PanelPage::Delivery {
        rebuild_delivery(&detail.view);
    }
}

fn delivery_signature(rows: &[DeliveryRow], report: Option<&ExportReport>) -> String {
    let mut key = String::new();
    for row in rows {
        key.push_str(&format!(
            "{}|{}|{:?}|{:?}|{}|{:?}|{:?}\n",
            row.path.display(),
            row.label,
            row.access,
            row.state,
            row.final_artifact,
            row.bound.as_ref().map(|bound| bound.version),
            row.blocked,
        ));
    }
    if let Some(report) = report {
        key.push_str(&format!(
            "X|{}|{}|{}|{}\n",
            report.destination.display(),
            report.published(),
            report.conflicts(),
            report.failures()
        ));
        for item in &report.items {
            key.push_str(&format!(
                "I|{}|{:?}|{:?}\n",
                item.label,
                item.target,
                item.outcome
            ));
        }
    }
    key
}

fn rebuild_delivery(view: &Rc<RefCell<ArtifactView>>) {
    let (body, rows, report, wiring) = {
        let view = view.borrow();
        files_chrome(&view);
        (
            view.body.clone(),
            view.delivery_rows.clone(),
            view.delivery_report.clone(),
            view.delivery_wiring.clone(),
        )
    };
    clear(&body);
    body.pack_start(
        &delivery_view::build(&rows, report.as_ref(), &wiring),
        true,
        true,
        0,
    );
    body.show_all();
    if let Some(window) = body
        .ancestor(gtk::Window::static_type())
        .and_then(|widget| widget.downcast::<gtk::Window>().ok())
    {
        window.queue_resize();
    }
}

/// Feed the review page the task's change events. Like the files page, the
/// tree only rebuilds when the painted signature changes.
pub fn fill_review(detail: &Detail, reviews: &[FileReview]) {
    let key = review_signature(reviews);
    {
        let mut view = detail.view.borrow_mut();
        if view.review_key.as_deref() == Some(key.as_str()) {
            return;
        }
        view.review_rows = reviews.to_vec();
        view.review_key = Some(key);
    }
    if page(detail) == PanelPage::Review {
        rebuild_review(&detail.view);
    }
}

fn review_signature(reviews: &[FileReview]) -> String {
    let mut key = String::new();
    for file in reviews {
        key.push_str(&format!(
            "{}|{}|{:?}|{:?}\n",
            file.key,
            file.pending,
            file.reviewed.as_ref().map(|mark| mark.version),
            file.mark_blocked,
        ));
        for event in &file.events {
            key.push_str(&format!(
                "E|{}|{:?}|{}|{}|{:?}|{:?}|{}\n",
                event.id,
                event.kind,
                event.added,
                event.removed,
                event.baseline,
                event.target,
                matches!(event.jump, eb_api::review::JumpDecision::Locate(_)),
            ));
            key.push_str(&event.lines.len().to_string());
        }
    }
    key
}

fn rebuild_review(view: &Rc<RefCell<ArtifactView>>) {
    let (body, rows, wiring) = {
        let view = view.borrow();
        files_chrome(&view);
        (
            view.body.clone(),
            view.review_rows.clone(),
            view.review_wiring.clone(),
        )
    };
    // A jump leaves the review page before it runs: the file it verifies
    // becomes the panel's reading, and the refresh the jump requests paints
    // it. A refused jump comes back to this page with its reason.
    let jump = {
        let inner = wiring.jump.clone();
        let view = Rc::downgrade(view);
        Rc::new(move |event_id: u64| -> Result<(), String> {
            if let Some(view) = view.upgrade() {
                view.borrow_mut().page = PanelPage::Files;
            }
            let result = inner(event_id);
            if result.is_err() {
                if let Some(view) = view.upgrade() {
                    view.borrow_mut().page = PanelPage::Review;
                    rebuild_review(&view);
                }
            }
            result
        })
    };
    let wiring = ReviewWiring {
        jump,
        quote: wiring.quote.clone(),
        mark: wiring.mark.clone(),
        pending_range: wiring.pending_range.clone(),
    };
    clear(&body);
    body.pack_start(&review_view::build(&rows, &wiring), true, true, 0);
    body.show_all();
    if let Some(window) = body
        .ancestor(gtk::Window::static_type())
        .and_then(|widget| widget.downcast::<gtk::Window>().ok())
    {
        window.queue_resize();
    }
}

/// The files page owns the body: the tab strip and `+` hide, the header
/// keeps only its icon buttons (the web view's compact treatment).
fn files_chrome(view: &ArtifactView) {
    conceal(&view.tabs_scroll);
    conceal(&view.add);
    view.header
        .style_context()
        .add_class("eb-detail-header-compact");
}

fn rebuild_files(view: &Rc<RefCell<ArtifactView>>) {
    let (body, rows, reading, show_list, wiring) = {
        let view = view.borrow();
        files_chrome(&view);
        (
            view.body.clone(),
            view.files_rows.clone(),
            view.files_reading.clone(),
            view.show_files_list,
            view.files_wiring.clone(),
        )
    };
    clear(&body);
    let current_path = reading.as_ref().map(|r| r.path.clone());
    if show_list || reading.is_none() {
        files_list(&body, &rows, current_path.as_deref(), &wiring, view);
    } else if let Some(reading) = reading {
        reading_page(&body, &reading, &wiring, view);
    }
    body.show_all();
    if let Some(window) = body
        .ancestor(gtk::Window::static_type())
        .and_then(|widget| widget.downcast::<gtk::Window>().ok())
    {
        window.queue_resize();
    }
}

/// One registry row: label plus its source/state/access badges. Clicking
/// opens the file — an explicit read, the only way a snapshot is replaced.
fn file_row(
    row: &FileRow,
    is_current: bool,
    wiring: &FilesWiring,
    view: &Rc<RefCell<ArtifactView>>,
) -> gtk::Button {
    let button = flat_button("eb-file-row");
    if is_current {
        class(&button, "eb-file-row-current");
    }
    button.set_tooltip_text(Some(&row.path.display().to_string()));

    let line = hbox(8);
    line.set_valign(gtk::Align::Center);
    let label = ellipsized(&row.label, "eb-file-row-label");
    label.set_hexpand(true);
    line.pack_start(&label, true, true, 0);

    let mut badges = Vec::new();
    if row.sources.contains(eb_api::files::FileSources::READ) {
        badges.push("read");
    }
    if row.sources.contains(eb_api::files::FileSources::WRITTEN) {
        badges.push("written");
    }
    match row.state {
        eb_api::files::ObjectState::Missing => badges.push("missing"),
        eb_api::files::ObjectState::Replaced => badges.push("replaced"),
        eb_api::files::ObjectState::Present => {}
    }
    if row.access == Access::External {
        badges.push("external");
    }
    if !badges.is_empty() {
        line.pack_start(
            &text(&badges.join(" · "), "eb-file-badges"),
            false,
            false,
            0,
        );
    }
    button.add(&line);

    let path = row.path.to_string_lossy().into_owned();
    let is_current = is_current;
    let view_weak = Rc::downgrade(view);
    let open = wiring.open.clone();
    button.connect_clicked(move |_| {
        if is_current {
            // Already the reading on screen: just leave the list.
            if let Some(view) = view_weak.upgrade() {
                view.borrow_mut().show_files_list = false;
                rebuild_files(&view);
            }
            return;
        }
        if let Some(view) = view_weak.upgrade() {
            // Leave the list so the opened file's reading page shows —
            // one click enters the reading, not just queues the open.
            view.borrow_mut().show_files_list = false;
        }
        open(path.clone());
    });
    button
}

/// The registry list: every reliably reported file, in report order.
fn files_list(
    body: &gtk::Box,
    rows: &[FileRow],
    current: Option<&str>,
    wiring: &FilesWiring,
    view: &Rc<RefCell<ArtifactView>>,
) {
    let scroll = gtk::ScrolledWindow::new(gtk::Adjustment::NONE, gtk::Adjustment::NONE);
    scroll.set_policy(gtk::PolicyType::Automatic, gtk::PolicyType::Automatic);
    scroll.set_propagate_natural_width(false);
    scroll.set_min_content_width(120);
    class(&scroll, "eb-files-scroll");
    let column = vbox(0);
    class(&column, "eb-files-list");
    if rows.is_empty() {
        column.pack_start(
            &text("No files reported for this task yet.", "eb-files-empty"),
            false,
            false,
            0,
        );
    }
    for row in rows {
        let is_current = current == Some(row.path.to_string_lossy().as_ref());
        column.pack_start(&file_row(row, is_current, wiring, view), false, false, 0);
    }
    scroll.add(&column);
    body.pack_start(&scroll, true, true, 0);
}

/// The one-line status under the reading's name: state, version, size and
/// the update hints — every `ReadStatus` has words, never a blank.
fn status_line(reading: &FilesReading) -> String {
    let mut parts = vec![reading.status.label().to_string()];
    if let Some(version) = reading.version {
        parts.push(format!("v{version:016x}"));
    }
    if let Some(image) = &reading.image {
        parts.push(format!("{} {}x{}", image.format, image.width, image.height));
    }
    if reading.office.is_some() {
        parts.push("DOCX 只读预览".into());
    }
    if let Some(preview) = &reading.web {
        parts.push(format!("{} 静态预览（不执行脚本、不加载外部资源）", preview.kind().label()));
    }
    if reading.file_size > 0 && reading.shown_bytes < reading.file_size as usize {
        parts.push(format!(
            "showing {} of {} bytes",
            reading.shown_bytes, reading.file_size
        ));
    }
    if reading.object_replaced {
        parts.push("file was replaced".into());
    }
    if reading.pending_update {
        parts.push("update available".into());
    }
    if let Some(detail) = &reading.detail {
        parts.push(detail.clone());
    }
    parts.join(" · ")
}

/// The current reading: toolbar (back, name, status, actions) over the
/// snapshot — image, rendered markdown, source text, or the status
/// explanation when there are no bytes.
fn reading_page(
    body: &gtk::Box,
    reading: &FilesReading,
    wiring: &FilesWiring,
    view: &Rc<RefCell<ArtifactView>>,
) {
    let column = vbox(0);
    class(&column, "eb-files-reading");

    // A jump's range belongs to the reading it was verified for: every page
    // build consumes it, and it is applied only when path and version match,
    // so a range can never land on a file opened later.
    let pending = review_view::take_pending(
        &view.borrow().review_wiring.pending_range,
        std::path::Path::new(&reading.path),
        reading.version,
    );

    // 成品/源码 only exists for markdown with displayable text, and the
    // mode survives refreshes via `files_md_mode` keyed on the path.
    let mut markdown_rendered = reading.is_markdown
        && reading.text.is_some()
        && match &view.borrow().files_md_mode {
            Some((path, rendered)) if *path == reading.path => *rendered,
            _ => true,
        };
    // A jump verified line numbers against the source text, and neither the
    // rendered nor the structured view maps back to lines. So a pending range
    // switches the page to 源码 before it paints, and the selection lands on
    // the bytes the range was verified against.
    if pending.is_some() && markdown_rendered {
        markdown_rendered = false;
        view.borrow_mut().files_md_mode = Some((reading.path.clone(), false));
    }
    // Quoting maps a guttered source selection back to snapshot lines —
    // the rendered view has no such mapping, so it cannot quote.
    let quotable = reading.text.is_some() && !(reading.is_markdown && markdown_rendered);

    let bar = hbox(8);
    class(&bar, "eb-detail-toolbar");

    let back = icon_button("‹", "eb-icon-mini", "Back to the file list");
    {
        let view = Rc::downgrade(view);
        back.connect_clicked(move |_| {
            if let Some(view) = view.upgrade() {
                view.borrow_mut().show_files_list = true;
                rebuild_files(&view);
            }
        });
    }
    bar.pack_start(&back, false, false, 0);

    let name = gtk::Label::new(Some(&reading.label));
    name.set_ellipsize(gtk::pango::EllipsizeMode::Middle);
    class(&name, "eb-detail-file");
    bar.pack_start(&name, false, false, 0);

    let status = text(&status_line(reading), "eb-files-status");
    status.set_ellipsize(gtk::pango::EllipsizeMode::End);
    bar.pack_start(&status, true, true, 0);

    // A `.pdf` is rasterized by the platform engine (`crate::pdf_view`) and
    // carries no selectable text, so it keeps the plain toolbar; the
    // switches below exist only for readings that do carry text.
    let structured_kind = kind_for_path(std::path::Path::new(&reading.path));
    let mut structured_state = view
        .borrow()
        .structured_mode
        .clone()
        .filter(|(path, _)| *path == reading.path)
        .map(|(_, state)| state)
        .unwrap_or_default();
    if pending.is_some() && structured_kind.is_some() && !structured_state.raw {
        // Same reason as 源码 above: a jump needs the guttered source view.
        structured_state.raw = true;
        view.borrow_mut().structured_mode = Some((reading.path.clone(), structured_state.clone()));
    }
    if structured_kind.is_some() && reading.text.is_some() {
        // The panel's own bar owns the 结构化/原文 switch so both directions
        // stay reachable from the same control.
        let toggle = flat_button("eb-files-md");
        let label = if structured_state.raw {
            "结构化"
        } else {
            "原文"
        };
        toggle.set_tooltip_text(Some("Switch between the structured view and 原文"));
        toggle.add(&text(label, "eb-files-md-label"));
        {
            let view = Rc::downgrade(view);
            let path = reading.path.clone();
            let state = structured_state.clone();
            toggle.connect_clicked(move |_| {
                if let Some(view) = view.upgrade() {
                    let mut next = state.clone();
                    next.raw = !next.raw;
                    view.borrow_mut().structured_mode = Some((path.clone(), next));
                    rebuild_files(&view);
                }
            });
        }
        bar.pack_end(&toggle, false, false, 0);
    }

    if reading.is_markdown && reading.text.is_some() {
        let toggle = flat_button("eb-files-md");
        let label = if markdown_rendered {
            "源码"
        } else {
            "成品"
        };
        toggle.set_tooltip_text(Some("Switch between rendered and source view"));
        toggle.add(&text(label, "eb-files-md-label"));
        {
            let view = Rc::downgrade(view);
            let path = reading.path.clone();
            let rendered = markdown_rendered;
            toggle.connect_clicked(move |_| {
                if let Some(view) = view.upgrade() {
                    view.borrow_mut().files_md_mode = Some((path.clone(), !rendered));
                    rebuild_files(&view);
                }
            });
        }
        bar.pack_end(&toggle, false, false, 0);
    }

    let copy = icon_button("⧉", "eb-icon-mini", "Copy the snapshot text");
    {
        let text = reading.text.clone();
        copy.connect_clicked(move |button| {
            let Some(text) = &text else {
                flash(button, "!", "Nothing to copy");
                return;
            };
            let clipboard = gtk::Clipboard::get(&gtk::gdk::SELECTION_CLIPBOARD);
            clipboard.set_text(text);
            clipboard.store();
            flash(button, "✓", "Copied");
        });
    }
    copy.set_sensitive(reading.text.is_some());
    bar.pack_end(&copy, false, false, 0);

    let external = icon_button(
        "↗",
        "eb-icon-mini",
        "Open the file on disk with the default app",
    );
    {
        let open_external = wiring.open_external.clone();
        external.connect_clicked(move |button| {
            if let Err(reason) = open_external() {
                flash(button, "!", &reason);
            }
        });
    }
    bar.pack_end(&external, false, false, 0);

    let reload = icon_button("↻", "eb-icon-mini", "View latest version");
    {
        let reload_cb = wiring.reload.clone();
        reload.connect_clicked(move |_| reload_cb());
    }
    bar.pack_end(&reload, false, false, 0);

    let pin_label = if reading.pinned { "Unpin" } else { "Pin" };
    let pin = flat_button("eb-files-pin");
    pin.set_tooltip_text(Some("Keep this file; agent writes never move it"));
    pin.add(&text(pin_label, "eb-files-pin-label"));
    {
        let pin_cb = wiring.pin.clone();
        let pinned = reading.pinned;
        pin.connect_clicked(move |_| pin_cb(!pinned));
    }
    bar.pack_end(&pin, false, false, 0);

    if reading.status == ReadStatus::Unauthorized {
        let grant = flat_button("eb-files-grant");
        grant.set_tooltip_text(Some("Authorize this file outside the workspace"));
        grant.add(&text("Authorize", "eb-files-grant-label"));
        {
            let grant_cb = wiring.grant.clone();
            let path = reading.path.clone();
            grant.connect_clicked(move |_| grant_cb(path.clone()));
        }
        bar.pack_end(&grant, false, false, 0);
    }

    let quote = icon_button("❝", "eb-icon-mini", "Quote the selection into the chat");
    quote.set_sensitive(quotable);
    if !quotable && reading.text.is_some() {
        quote.set_tooltip_text(Some("Switch to the source view to quote"));
    }
    {
        let view = Rc::downgrade(view);
        let quote_cb = wiring.quote.clone();
        quote.connect_clicked(move |button| {
            let Some(view) = view.upgrade() else { return };
            let text_view = view.borrow().code_view.clone();
            let Some(text_view) = text_view else {
                flash(button, "!", "Nothing to quote");
                return;
            };
            let buffer = buffer_of(&text_view);
            let Some((start, end)) = buffer.selection_bounds() else {
                flash(button, "!", "Select text to quote");
                return;
            };
            match selection_range(&buffer, &start, &end) {
                Some(range) => quote_cb(range),
                None => flash(button, "!", "Select text to quote"),
            }
        });
    }
    bar.pack_end(&quote, false, false, 0);

    column.pack_start(&bar, false, false, 0);

    if reading.is_markdown && reading.text.is_some() && !markdown_rendered {
        // Source mode holds no embedded-image cache: release whatever the
        // rendered view reported.
        report_files_aux(wiring, view, &reading.path, 0);
    }

    if let Some(pdf) = &reading.pdf {
        view.borrow_mut().code_view = None;
        column.pack_start(
            &crate::pdf_view::build(
                pdf.bytes.clone(),
                pdf.document.clone(),
                crate::pdf_render::limits(),
            ),
            true,
            true,
            0,
        );
    } else if let Some(document) = &reading.office {
        view.borrow_mut().code_view = None;
        column.pack_start(&crate::document_view::docx(document), true, true, 0);
    } else if let Some(preview) = &reading.web {
        view.borrow_mut().code_view = None;
        column.pack_start(&crate::document_view::web(preview), true, true, 0);
    } else if let Some(image) = &reading.image {
        view.borrow_mut().code_view = None;
        let widget = crate::images::widget_for_bytes(&image.bytes);
        let scroll = gtk::ScrolledWindow::new(gtk::Adjustment::NONE, gtk::Adjustment::NONE);
        scroll.set_policy(gtk::PolicyType::Automatic, gtk::PolicyType::Automatic);
        scroll.add(&widget);
        column.pack_start(&scroll, true, true, 0);
    } else if let Some(text) = &reading.text {
        if let Some(kind) = structured_kind.filter(|_| !structured_state.raw) {
            view.borrow_mut().code_view = None;
            let on_change = {
                let view = Rc::downgrade(view);
                let path = reading.path.clone();
                Rc::new(move |next: StructuredView| {
                    if let Some(view) = view.upgrade() {
                        view.borrow_mut().structured_mode = Some((path.clone(), next));
                        rebuild_files(&view);
                    }
                })
            };
            column.pack_start(
                &structured_view::build(
                    kind,
                    text,
                    reading.status == ReadStatus::Truncated,
                    &structured_state,
                    on_change,
                ),
                true,
                true,
                0,
            );
        } else if reading.is_markdown && markdown_rendered {
            view.borrow_mut().code_view = None;
            column.pack_start(
                &markdown_file_view(text, wiring, view, &reading.path),
                true,
                true,
                0,
            );
        } else {
            let (scroll, text_view) = code(text);
            if let Some((start_line, end_line)) = pending {
                select_lines(&text_view, start_line, end_line);
            }
            view.borrow_mut().code_view = Some(text_view);
            column.pack_start(&scroll, true, true, 0);
        }
    } else {
        view.borrow_mut().code_view = None;
        let note = text(
            reading.detail.as_deref().unwrap_or(reading.status.label()),
            "eb-files-note",
        );
        note.set_line_wrap(true);
        note.set_margin_start(12);
        note.set_margin_top(12);
        note.set_margin_bottom(12);
        column.pack_start(&note, false, false, 0);
        column.pack_start(&gtk::Label::new(None), true, true, 0);
    }
    body.pack_start(&column, true, true, 0);
}

/// Report embedded-image decoded bytes to the snapshot budget on an idle
/// tick — `fill_files` runs while the store is borrowed, so a synchronous
/// callback would double-borrow it. Path-keyed so a task switch in between
/// cannot misattribute the charge. A refused report means decoded widgets
/// are on screen but uncounted: rebuild the page so the images are
/// refused up front (`aux_fits`) and their pixbufs released.
fn report_files_aux(
    wiring: &FilesWiring,
    view: &Rc<RefCell<ArtifactView>>,
    path: &str,
    bytes: usize,
) {
    let report = wiring.report_aux.clone();
    let path = path.to_string();
    let view = Rc::downgrade(view);
    gtk::glib::idle_add_local_once(move || {
        if report(path, bytes).is_err() {
            if let Some(view) = view.upgrade() {
                gtk::glib::idle_add_local_once(move || rebuild_files(&view));
            }
        }
    });
}

/// The 成品 view: rendered markdown in a scroller. Embedded images resolve
/// through the model (`resolve_image`) — remote/absolute/escaping sources
/// come back as reason labels, never reads. Decoded bytes are summed and
/// reported to the snapshot budget; a source-mode or non-markdown rebuild
/// reports zero so the aux charge cannot linger.
fn markdown_file_view(
    source: &Rc<str>,
    wiring: &FilesWiring,
    view: &Rc<RefCell<ArtifactView>>,
    path: &str,
) -> gtk::ScrolledWindow {
    let decoded = Rc::new(Cell::new(0usize));
    let resolve = {
        let resolve_image = wiring.resolve_image.clone();
        let aux_fits = wiring.aux_fits.clone();
        let decoded = decoded.clone();
        let path = path.to_string();
        move |_alt: &str, src: &str| -> gtk::Widget {
            match resolve_image(src) {
                Ok(image_path) => {
                    // Pre-decode admission: the header-estimated decoded
                    // size plus what earlier images already hold must fit
                    // the remaining budget, or the image is refused with
                    // a reason instead of decoded-then-dropped.
                    let running = decoded.clone();
                    let key = path.clone();
                    let admit = |estimated: u64| {
                        aux_fits(&key, running.get() + estimated as usize)
                    };
                    let (widget, bytes) =
                        crate::images::widget_for_path(&image_path, &admit);
                    decoded.set(decoded.get() + bytes);
                    widget
                }
                Err(reason) => {
                    let note = text(&format!("Image not shown: {reason}"), "eb-files-note");
                    note.set_line_wrap(true);
                    note.set_margin_start(12);
                    note.set_margin_top(8);
                    note.set_margin_bottom(8);
                    note.upcast()
                }
            }
        }
    };
    let rendered = crate::markdown::render_file(source, &resolve);
    report_files_aux(wiring, view, path, decoded.get());
    let scroll = gtk::ScrolledWindow::new(gtk::Adjustment::NONE, gtk::Adjustment::NONE);
    scroll.set_policy(gtk::PolicyType::Automatic, gtk::PolicyType::Automatic);
    scroll.add(&rendered);
    scroll
}

/// Map a `GtkTextBuffer` selection back to snapshot line/column coordinates.
/// The code view's buffer is `{number}\t{line}` per row, so the gutter is
/// subtracted here — the model then slices only bytes the user saw.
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
        let prefix = full.find('\t').map(|i| i + 1).unwrap_or(0);
        let before = buffer.text(&line_start, iter, false)?;
        let col = before.chars().count().saturating_sub(prefix);
        Some((line as usize, col))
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

/// Measured: 240x32, radius 8, `padding: 0 8px`, 4px gap, 14px/600 when active.
///
/// The tab body is a box rather than a button: the measured close affordance
/// inside it is its own control, and a button parent would swallow its clicks.
/// The box listens for presses itself to select the tab; the close button
/// consumes its own press first, so closing never also selects.
fn tab(
    name: &str,
    active: bool,
    tab_close: Rc<dyn Fn(usize)>,
    view: &Rc<RefCell<ArtifactView>>,
    index: usize,
) -> gtk::Box {
    let button = hbox(4);
    class(&button, "eb-tab");
    if active {
        class(&button, "eb-tab-active");
    }
    // Share whatever the strip has left, so a couple of short names fill the
    // header like the capture instead of hugging the left edge.
    button.set_hexpand(true);
    button.set_tooltip_text(Some(name));
    button.add_events(gtk::gdk::EventMask::BUTTON_PRESS_MASK);
    let view = {
        let view = view.clone();
        Rc::downgrade(&view)
    };
    button.connect_button_press_event(move |_widget, event| {
        if event.button() == 1 {
            // Rebuild on idle, not inside the handler: the press would
            // otherwise destroy this very box before its button-release
            // arrives, and GTK asserts the widget is realized for its event.
            let view = view.clone();
            gtk::glib::idle_add_local_once(move || {
                let Some(view) = view.upgrade() else { return };
                view.borrow_mut().selected = index;
                rebuild(&view);
            });
            return gtk::glib::Propagation::Stop;
        }
        gtk::glib::Propagation::Proceed
    });

    button.pack_start(&glyph("▤"), false, false, 0);

    let label = gtk::Label::new(Some(name));
    label.set_ellipsize(gtk::pango::EllipsizeMode::Middle);
    // The capture's 240px tab is the *ceiling*, not the size: names are
    // typically short, and fixed-width tabs would push all but one off a
    // 580px strip. `max_width_chars` caps long names at roughly the measured
    // width and the label takes whatever is left of the tab.
    label.set_max_width_chars(24);
    label.set_hexpand(true);
    class(&label, "eb-tab-name");
    button.pack_start(&label, true, true, 0);

    let dismiss = flat_button("eb-tab-close");
    dismiss.set_tooltip_text(Some("Close artifact"));
    dismiss.add(&glyph("×"));
    dismiss.connect_clicked(move |_| tab_close(index));
    button.pack_start(&dismiss, false, false, 0);

    button
}

/// Measured: 579x72. The real client shows the file name, a copy action and a
/// small tool cluster; only the name and copy are reproduced, since the rest of
/// the cluster's meaning was not captured.
fn toolbar(name: &str, view: &Rc<RefCell<ArtifactView>>) -> gtk::Box {
    let bar = hbox(8);
    class(&bar, "eb-detail-toolbar");

    let label = gtk::Label::new(Some(name));
    label.set_ellipsize(gtk::pango::EllipsizeMode::Middle);
    class(&label, "eb-detail-file");
    bar.pack_start(&label, false, false, 0);

    let copy = icon_button("⧉", "eb-icon-mini", "Copy file contents");
    // Read the file on screen at click time. The WebView removes this bar;
    // its copy is the editor selection, which came from `/file`.
    let view = Rc::clone(view);
    copy.connect_clicked(move |button| {
        let code = {
            let view = view.borrow();
            view.files
                .get(view.selected)
                .map(|file| file.code.clone())
                .unwrap_or_default()
        };
        let clipboard = gtk::Clipboard::get(&gtk::gdk::SELECTION_CLIPBOARD);
        clipboard.set_text(&code);
        clipboard.store();
        flash(button, "✓", "Copied");
    });
    bar.pack_start(&copy, false, false, 0);

    bar
}

/// Measured: 579x708, a 68px gutter and a 14px monospace column with 20px lines.
///
/// The line numbers live in the same buffer as the code, separated by a tab
/// stop at the measured 68px: one line box per line, so numbers and code
/// cannot drift apart. Two side-by-side text views used to stay in step only
/// while every line measured the same height — ASCII does; CJK falls back to
/// a taller font and the gutter walked away from the code line by line.
///
/// Returns the scroller and the text view inside it; the files page keeps
/// the view so a quote can map the selection back to snapshot coordinates.
fn code(source: &str) -> (gtk::ScrolledWindow, gtk::TextView) {
    let scroll = gtk::ScrolledWindow::new(gtk::Adjustment::NONE, gtk::Adjustment::NONE);
    scroll.set_policy(gtk::PolicyType::Automatic, gtk::PolicyType::Automatic);
    // A non-wrapping text view requests a minimum width equal to its longest
    // line, and a `GtkScrolledWindow` forwards that request by default. The
    // artifact panel then refuses to shrink to its measured 579px — the sash
    // clamps instead. Turning propagation off keeps the pane resizable and lets
    // the code scroll sideways, which is what the capture shows.
    scroll.set_propagate_natural_width(false);
    scroll.set_min_content_width(120);
    class(&scroll, "eb-code-scroll");

    let lines: Vec<&str> = source.lines().collect();
    let number_width = lines.len().to_string().len();
    let numbered = lines
        .iter()
        .enumerate()
        .map(|(index, line)| format!("{:>width$}\t{line}", index + 1, width = number_width))
        .collect::<Vec<_>>()
        .join("\n");

    let source_view = read_only(&numbered, "eb-code", gtk::Justification::Left);
    // Gray numbers behind a 68px tab stop, replicating the old gutter's
    // measured 68px column and its `alpha(black, .3)` ink.
    let buffer = crate::widgets::buffer_of(&source_view);
    let gray = gtk::TextTag::new(Some("eb-gutter-fg"));
    gray.set_foreground(Some("rgba(0,0,0,0.3)"));
    let table = buffer
        .tag_table()
        .expect("the view's buffer has a tag table");
    table.add(&gray);
    let tabs_tag = gtk::TextTag::new(Some("eb-gutter-tabs"));
    let mut tabs = gtk::pango::TabArray::new(1, false);
    tabs.set_tab(0, gtk::pango::TabAlign::Left, 68 * gtk::pango::SCALE);
    tabs_tag.set_property("tabs", tabs);
    table.add(&tabs_tag);
    let mut start_iter = buffer.start_iter();
    let mut end_iter = buffer.start_iter();
    for (index, line) in lines.iter().enumerate() {
        // Gray exactly the number prefix, then step both iters across the
        // rest of the line and its newline together.
        let prefix = format!("{:>width$}\t", index + 1, width = number_width);
        end_iter.forward_chars(prefix.chars().count() as i32);
        buffer.apply_tag(&gray, &start_iter, &end_iter);
        start_iter = end_iter;
        end_iter.forward_chars(line.chars().count() as i32 + 1);
        start_iter = end_iter;
    }

    // A non-wrapping `GtkTextView` reports the width of the lines it has laid
    // out, and it can never lay out more than the width it was allocated — so
    // its request settles at whatever the allocation was and a long line is
    // clipped with nothing to scroll to. Measuring the widest line with Pango
    // and requesting that width is what gives the scroller a wider child.
    if let Some(width) = widest_line_width(&source_view, source) {
        source_view.set_size_request(width + 68, -1);
    }

    // Full redraw on every scroll step. Scrolling a viewport on X11 copies the
    // window's pixels and repaints only the exposed strips, and any pixel a
    // draw leaves unpainted keeps the previous frame's content: on UOS/Kylin
    // the alpha text then re-blended over stale glyphs every step and the
    // code area darkened as it scrolled. An opaque view background alone did
    // not cover every path, so repaint the view (and the scroller's own
    // background) from scratch each step — it is one panel tall, redraws
    // are cheap, and nothing can accumulate.
    for adjustment in [scroll.hadjustment(), scroll.vadjustment()] {
        let views: Vec<gtk::Widget> = std::iter::once(scroll.clone().upcast::<gtk::Widget>())
            .chain(std::iter::once(source_view.clone().upcast::<gtk::Widget>()))
            .collect();
        adjustment.connect_value_changed(move |_| {
            for view in &views {
                view.queue_draw();
            }
        });
    }

    // The X-level backstop. On UOS/Kylin the exposed strips around a scroll
    // or a panel toggle keep the previous frame's content (a whole widget —
    // the conversation's green diff card — ghosted through the panel), and
    // the GTK draw layer only repaints part of them. Pin the gdk windows'
    // backgrounds opaque so the X server clears every exposed strip to the
    // card colour before GTK paints anything.
    crate::widgets::pin_opaque_window_background(
        &source_view.clone().upcast::<gtk::Widget>(),
        gtk::gdk::RGBA::new(1.0, 1.0, 1.0, 1.0),
    );
    crate::widgets::pin_opaque_window_background(
        &scroll.clone().upcast::<gtk::Widget>(),
        gtk::gdk::RGBA::new(1.0, 1.0, 1.0, 1.0),
    );

    scroll.add(&source_view);
    (scroll, source_view)
}

/// The pixel width of the widest line, in the code view's own font.
fn widest_line_width(view: &gtk::TextView, source: &str) -> Option<i32> {
    let widest = source.lines().max_by_key(|line| line.chars().count())?;
    if widest.is_empty() {
        return None;
    }
    // A little slack: Pango measures the glyphs, the view also has a caret and
    // a right margin to fit.
    Some(view.create_pango_layout(Some(widest)).pixel_size().0 + 24)
}

/// Select a verified 1-based inclusive source line range in a guttered code
/// view and scroll it into view. The buffer holds one row per source line,
/// so the buffer row is the source line minus one.
fn select_lines(view: &gtk::TextView, start_line: usize, end_line: usize) {
    let buffer = buffer_of(view);
    let mut start = buffer.iter_at_line(start_line.saturating_sub(1) as i32);
    let mut end = buffer.iter_at_line(end_line.saturating_sub(1) as i32);
    end.forward_to_line_end();
    buffer.select_range(&start, &end);
    view.scroll_to_iter(&mut start, 0.1, false, 0.0, 0.0);
}

/// A text view with editing and the caret turned off — a viewer, not an input.
fn read_only(value: &str, class_name: &str, justify: gtk::Justification) -> gtk::TextView {
    let view = gtk::TextView::new();
    view.set_editable(false);
    view.set_cursor_visible(false);
    view.set_monospace(true);
    view.set_wrap_mode(gtk::WrapMode::None);
    view.set_justification(justify);
    view.set_valign(gtk::Align::Start);
    view.set_top_margin(0);
    view.set_bottom_margin(0);
    view.set_left_margin(0);
    view.set_right_margin(0);
    // Allocation changes (the pane resizing) are full redraws too, so a
    // resize can never mix old glyphs into the new layout.
    view.set_redraw_on_allocate(true);
    class(&view, class_name);
    buffer_of(&view).set_text(value);
    view
}
