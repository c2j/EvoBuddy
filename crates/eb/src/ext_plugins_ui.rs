//! External (out-of-process) plugin management, rendered as a Settings page:
//! what is installed, whether it is switched on, and what its process is doing.

use std::cell::RefCell;
use std::rc::Rc;

use gtk::prelude::*;

use crate::shell::Refresher;
use crate::widgets::*;

// What a Settings window's Plugins page last showed: the outcome of the last
// management action, and the runtime phases it was drawn with.
pub struct PageState {
    notice: RefCell<String>,
    signature: RefCell<String>,
}

impl PageState {
    pub fn new() -> Rc<PageState> {
        Rc::new(PageState {
            notice: RefCell::new(String::new()),
            signature: RefCell::new(String::new()),
        })
    }
}

const COL_NAME: i32 = 260;
const COL_PHASE: i32 = 90;
const COL_CAPS: i32 = 220;
const COL_ACTIONS: i32 = 170;

thread_local! {
    static SHELL_REPAINT: RefCell<Option<Refresher>> = const { RefCell::new(None) };
}

/// The shell reconciles plugin rows and surfaces during its own repaint. A
/// Settings action changes what the loader answers, so it has to wake the
/// shell as well as redraw the Settings page.
pub fn follow_shell(refresher: Refresher) {
    SHELL_REPAINT.with(|slot| *slot.borrow_mut() = Some(refresher));
}

pub fn notify_shell() {
    SHELL_REPAINT.with(|slot| {
        if let Some(refresher) = slot.borrow().as_ref() {
            refresher.request();
        }
    });
}

/// One runtime phase, said out loud. The detail is the degrade or dead reason.
fn plugin_phase(phase: &eb_plugin_ext_loader::Phase) -> (&'static str, String) {
    use eb_plugin_ext_loader::Phase;
    match phase {
        Phase::Stopped => ("未运行", String::new()),
        Phase::Starting => ("启动中", String::new()),
        Phase::Ready => ("就绪", String::new()),
        Phase::Degraded(reason) => ("降级", reason.clone()),
        Phase::Dead(reason) => ("已退出", reason.clone()),
    }
}

/// What the page would draw right now, as one comparable string.
fn plugin_signature() -> String {
    let accepted = eb_plugin_ext_loader::list()
        .into_iter()
        .map(|entry| format!("{}:{}:{:?}", entry.id, entry.enabled, entry.phase))
        .collect::<Vec<_>>()
        .join("|");
    let rejected = eb_plugin_ext_loader::rejected()
        .into_iter()
        .map(|item| {
            format!(
                "{}:{:?}:{}:{}:{}",
                item.root.display(),
                item.id,
                item.unknown_keys.join(","),
                item.suggested_action,
                item.reason
            )
        })
        .collect::<Vec<_>>()
        .join("|");
    format!("{accepted}#{rejected}")
}

/// A plugin's phase moves on its own — it starts when a workbench opens it and
/// dies when it crashes — so the badge would otherwise be a photo of the last
/// click. Tick while the Settings window is alive, and repaint only when the
/// runtime actually differs from what was drawn.
pub fn watch(
    container: gtk::Box,
    refresher: Refresher,
    alive: Rc<std::cell::Cell<bool>>,
    state: Rc<PageState>,
) {
    gtk::glib::timeout_add_local_once(std::time::Duration::from_millis(1000), move || {
        if !alive.get() {
            return;
        }
        if container.is_mapped() {
            let seen = plugin_signature();
            if state.signature.replace(seen.clone()) != seen {
                refresher.request();
            }
        }
        watch(container.clone(), refresher.clone(), alive.clone(), state.clone());
    });
}

/// Fill `container` with the installed-plugin table. Each control calls the
/// loader and repaints, so enabling, disabling, rescanning and unloading need
/// no host restart.
pub fn fill(container: &gtk::Box, refresher: &Refresher, state: &Rc<PageState>) {
    let head = hbox(10);
    let rescan = gtk::Button::with_label("重新扫描");
    rescan.set_valign(gtk::Align::Center);
    let for_rescan = refresher.clone();
    let state_for_rescan = state.clone();
    rescan.connect_clicked(move |_| {
        let message = match eb_plugin_ext_loader::rescan() {
            Ok(changes) => {
                for id in &changes.removed {
                    crate::identity::plugin_unloaded(id);
                }
                format!("扫描：{}", changes.summary())
            }
            Err(reason) => format!("扫描失败：{reason}"),
        };
        *state_for_rescan.notice.borrow_mut() = message;
        for_rescan.request();
    });
    head.pack_end(&rescan, false, false, 0);
    container.pack_start(&head, false, false, 0);

    for note in [
        eb_plugin_ext_loader::state_error(),
        {
            let seen = state.notice.borrow().clone();
            (!seen.is_empty()).then_some(seen)
        },
    ]
    .into_iter()
    .flatten()
    {
        container.pack_start(&text(&note, "eb-plugin-note"), false, false, 0);
    }

    let entries = eb_plugin_ext_loader::list();
    let rejected = eb_plugin_ext_loader::rejected();
    *state.signature.borrow_mut() = plugin_signature();
    if entries.is_empty() {
        container.pack_start(
            &text(
                "没有发现外部插件。把插件目录放进 ~/.evobuddy/plugins，然后点“重新扫描”。",
                "eb-skill-source",
            ),
            false,
            false,
            0,
        );
    } else {
        fill_table(container, entries, refresher, state);
    }

    if !rejected.is_empty() {
        fill_rejected(container, rejected);
    }
}

fn fill_table(
    container: &gtk::Box,
    entries: Vec<eb_plugin_ext_loader::PluginEntry>,
    refresher: &Refresher,
    state: &Rc<PageState>,
) {
    let table = vbox(8);
    let header = hbox(12);
    for (label, width) in [
        ("插件", COL_NAME),
        ("状态", COL_PHASE),
        ("能力", COL_CAPS),
        ("开关", COL_ACTIONS),
    ] {
        let label = text(label, "eb-skill-stats");
        label.set_size_request(width, -1);
        header.pack_start(&label, false, false, 0);
    }
    table.pack_start(&header, false, false, 0);
    table.pack_start(
        &gtk::Separator::new(gtk::Orientation::Horizontal),
        false,
        false,
        0,
    );

    for entry in entries {
        let row = hbox(12);
        class(&row, "eb-plugin-row");
        let left = vbox(2);
        let name = if entry.nav_label.is_empty() {
            entry.id.clone()
        } else {
            format!("{} · {}", entry.nav_label, entry.id)
        };
        left.pack_start(&ellipsized(&name, "eb-plugin-name"), false, false, 0);
        left.pack_start(
            &ellipsized(
                &format!("v{} · {}", entry.version, entry.root.display()),
                "eb-skill-source",
            ),
            false,
            false,
            0,
        );
        let name_box = vbox(0);
        name_box.set_size_request(COL_NAME, -1);
        name_box.pack_start(&left, false, false, 0);
        row.pack_start(&name_box, false, false, 0);

        let (word, detail) = plugin_phase(&entry.phase);
        let phase_box = vbox(0);
        phase_box.set_size_request(COL_PHASE, -1);
        let badge = text(word, "eb-plugin-phase");
        if !detail.is_empty() {
            class(&badge, "eb-plugin-phase-warn");
            badge.set_tooltip_text(Some(&detail));
        }
        badge.set_valign(gtk::Align::Center);
        phase_box.pack_start(&badge, false, false, 0);
        row.pack_start(&phase_box, false, false, 0);

        let caps = if entry.capabilities.is_empty() {
            "未握手".to_string()
        } else {
            entry.capabilities.join(" / ")
        };
        let caps_box = vbox(0);
        caps_box.set_size_request(COL_CAPS, -1);
        let caps_label = ellipsized(&caps, "eb-skill-source");
        caps_label.set_valign(gtk::Align::Center);
        caps_box.pack_start(&caps_label, false, false, 0);
        row.pack_start(&caps_box, false, false, 0);

        let actions = hbox(6);
        actions.set_size_request(COL_ACTIONS, -1);
        let switch = gtk::Switch::new();
        switch.set_active(entry.enabled);
        switch.set_valign(gtk::Align::Center);
        switch.set_tooltip_text(Some("禁用会立刻结束该插件的子进程"));
        let id_for_switch = entry.id.clone();
        let for_switch = refresher.clone();
        let state_for_switch = state.clone();
        switch.connect_state_set(move |_switch, want| {
            let id = id_for_switch.clone();
            let result = if want {
                eb_plugin_ext_loader::enable(&id)
            } else {
                eb_plugin_ext_loader::disable(&id)
            };
            // Disabling revokes the display confirmation before the repaint,
            // so re-enabling cannot quietly restore a plugin's claimed name.
            if result.is_ok() && !want {
                crate::identity::plugin_disabled(&id);
            }
            *state_for_switch.notice.borrow_mut() = match result {
                Ok(()) => format!("'{id}' 已{}", if want { "启用" } else { "禁用" }),
                Err(reason) => format!("操作失败：{reason}"),
            };
            for_switch.request();
            gtk::glib::Propagation::Proceed
        });
        actions.pack_start(&switch, false, false, 0);

        let id_for_unload = entry.id.clone();
        let for_unload = refresher.clone();
        let state_for_unload = state.clone();
        let unload = gtk::Button::with_label("卸载");
        unload.connect_clicked(move |_| {
            let id = id_for_unload.clone();
            let result = eb_plugin_ext_loader::unload(&id);
            if result.is_ok() {
                // Unload revokes the host-side confirmation record, so a
                // rescan that re-registers the same id needs a fresh confirm.
                crate::identity::plugin_unloaded(&id);
            }
            *state_for_unload.notice.borrow_mut() = match result {
                Ok(()) => format!("'{id}' 已卸载；磁盘上的目录仍在，重新扫描会再登记"),
                Err(reason) => format!("卸载失败：{reason}"),
            };
            for_unload.request();
        });
        actions.pack_start(&unload, false, false, 0);
        row.pack_start(&actions, false, false, 0);

        table.pack_start(&row, false, false, 0);
    }

    let scroller = gtk::ScrolledWindow::new(gtk::Adjustment::NONE, gtk::Adjustment::NONE);
    scroller.set_policy(gtk::PolicyType::Automatic, gtk::PolicyType::Never);
    scroller.add(&table);
    container.pack_start(&scroller, false, false, 0);
}

fn fill_rejected(container: &gtk::Box, rejected: Vec<eb_plugin_ext_loader::RejectedManifest>) {
    let wrap = |value: &str, class_name: &str| {
        let label = text(value, class_name);
        label.set_line_wrap(true);
        label.set_line_wrap_mode(gtk::pango::WrapMode::WordChar);
        label
    };
    container.pack_start(
        &text(&format!("被拒清单（{}）", rejected.len()), "eb-skill-stats"),
        false,
        false,
        0,
    );
    container.pack_start(
        &text(
            "以下清单校验未通过，未登记，不占用插件 id；修正后点“重新扫描”会重新校验。",
            "eb-skill-source",
        ),
        false,
        false,
        0,
    );
    for item in rejected {
        let row = vbox(2);
        class(&row, "eb-plugin-rejected");
        row.pack_start(
            &wrap(&format!("目录：{}", item.root.display()), "eb-plugin-name"),
            false,
            false,
            0,
        );
        if let Some(id) = &item.id {
            row.pack_start(
                &wrap(&format!("清单 id：{id}"), "eb-skill-source"),
                false,
                false,
                0,
            );
        }
        if !item.unknown_keys.is_empty() {
            row.pack_start(
                &wrap(
                    &format!("未知键：{}", item.unknown_keys.join("、")),
                    "eb-skill-source",
                ),
                false,
                false,
                0,
            );
        }
        row.pack_start(
            &wrap(
                &format!("建议：{}", item.suggested_action),
                "eb-plugin-note",
            ),
            false,
            false,
            0,
        );
        row.pack_start(
            &wrap(&format!("详情：{}", item.reason), "eb-skill-source"),
            false,
            false,
            0,
        );
        container.pack_start(&row, false, false, 0);
    }
}
