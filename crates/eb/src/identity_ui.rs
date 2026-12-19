//! Settings → Identity: self-declared plugin profiles, their confirmation
//! state, and the explicit resolution of conflicts between declarations.

use std::cell::{Cell, RefCell};
use std::rc::Rc;

use gtk::prelude::*;

use crate::identity::{self, Declarer, IdentityState, IdentityView, PlaceholderReason};
use crate::shell::Refresher;
use crate::widgets::{class, clear, ellipsized, hbox, text, vbox};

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

fn wrap(value: &str, class_name: &str) -> gtk::Label {
    let label = text(value, class_name);
    label.set_line_wrap(true);
    label.set_wrap_mode(gtk::pango::WrapMode::WordChar);
    label
}

fn view_signature(view: &IdentityView) -> String {
    format!("{}:{:?}", view.generation, view.state)
}

fn status_text(declarer: &Declarer, view: &IdentityView) -> &'static str {
    match &view.state {
        IdentityState::Unverified {
            plugin_id,
            adopted_conflict,
            ..
        } if *plugin_id == declarer.plugin_id && declarer.confirmed => {
            if *adopted_conflict {
                "已采用并显示"
            } else {
                "已确认并显示"
            }
        }
        _ if declarer.confirmed => "已确认，未显示",
        _ => "待确认",
    }
}

fn run_action(
    label: &str,
    action: Result<IdentityView, String>,
    state: &Rc<PageState>,
    refresher: &Refresher,
) {
    *state.notice.borrow_mut() = match action {
        Ok(_) => format!("已{label}"),
        Err(reason) => format!("操作失败：{reason}"),
    };
    crate::ext_plugins_ui::notify_shell();
    refresher.request();
}

pub fn fill(container: &gtk::Box, refresher: &Refresher, state: &Rc<PageState>) {
    clear(container);
    let view = identity::resolve_identity();
    *state.signature.borrow_mut() = view_signature(&view);

    if let IdentityState::Conflict { declarers } = &view.state {
        let banner = vbox(4);
        class(&banner, "eb-plugin-note");
        let (title, names) = identity::conflict_banner(declarers);
        banner.pack_start(&text(&title, "eb-settings-group-title"), false, false, 0);
        banner.pack_start(
            &wrap(&names, "eb-settings-description"),
            false,
            false,
            0,
        );
        container.pack_start(&banner, false, false, 0);
    }

    container.pack_start(
        &wrap(
            "插件的 identity.json 是插件自述的身份文字。确认只决定是否在侧边栏显示这段文字，不授予文件、网络、凭据或任何其他权限；声明内容一旦变化就需要重新确认。",
            "eb-settings-description",
        ),
        false,
        false,
        0,
    );

    let seen = state.notice.borrow().clone();
    if !seen.is_empty() {
        container.pack_start(&text(&seen, "eb-plugin-note"), false, false, 0);
    }
    if let IdentityState::Placeholder(PlaceholderReason::PendingConfirmation { plugin_id }) =
        &view.state
    {
        container.pack_start(
            &text(
                &format!("插件 {plugin_id} 的身份声明等待确认，侧边栏仍显示占位身份。"),
                "eb-plugin-note",
            ),
            false,
            false,
            0,
        );
    }

    if view.declarations.is_empty() {
        container.pack_start(
            &text(
                "当前没有已启用插件提供有效的 identity.json 声明。",
                "eb-skill-source",
            ),
            false,
            false,
            0,
        );
        return;
    }

    let is_conflict = matches!(view.state, IdentityState::Conflict { .. });
    for declarer in &view.declarations {
        let row = vbox(4);
        class(&row, "eb-plugin-row");

        let title = hbox(8);
        title.pack_start(
            &ellipsized(
                &format!(
                    "{}（{}）",
                    identity::render_display_name(&declarer.claim.display_name),
                    declarer.plugin_id
                ),
                "eb-plugin-name",
            ),
            false,
            false,
            0,
        );
        title.pack_start(
            &text(status_text(declarer, &view), "eb-skill-stats"),
            false,
            false,
            0,
        );
        row.pack_start(&title, false, false, 0);

        let fingerprint_prefix: String = declarer.fingerprint.chars().take(12).collect();
        row.pack_start(
            &wrap(
                &format!(
                    "provider: {} · login: {} · 指纹: {}",
                    identity::render_text(&declarer.claim.provider),
                    identity::render_text(&declarer.claim.login),
                    fingerprint_prefix
                ),
                "eb-skill-source",
            ),
            false,
            false,
            0,
        );

        let actions = hbox(6);
        if is_conflict {
            let id = declarer.plugin_id.clone();
            let state_for = state.clone();
            let refresher_for = refresher.clone();
            let adopt = gtk::Button::with_label("采用");
            adopt.connect_clicked(move |_| {
                let action = identity::adopt(&id);
                run_action("采用", action, &state_for, &refresher_for);
            });
            actions.pack_start(&adopt, false, false, 0);
        } else if !declarer.confirmed {
            let id = declarer.plugin_id.clone();
            let state_for = state.clone();
            let refresher_for = refresher.clone();
            let confirm = gtk::Button::with_label("确认并显示");
            confirm.connect_clicked(move |_| {
                let action = identity::confirm(&id);
                run_action("确认", action, &state_for, &refresher_for);
            });
            actions.pack_start(&confirm, false, false, 0);
        }
        if declarer.confirmed {
            let id = declarer.plugin_id.clone();
            let state_for = state.clone();
            let refresher_for = refresher.clone();
            let revoke = gtk::Button::with_label("撤销显示");
            revoke.connect_clicked(move |_| {
                let action = identity::revoke(&id);
                run_action("撤销", action, &state_for, &refresher_for);
            });
            actions.pack_start(&revoke, false, false, 0);
        }
        row.pack_start(&actions, false, false, 0);
        container.pack_start(&row, false, false, 0);
    }
}

/// Repaint the page when the resolver's generation moves (for example when a
/// plugin rewrites its declaration while Settings is open).
pub fn watch(
    container: gtk::Box,
    refresher: Refresher,
    alive: Rc<Cell<bool>>,
    state: Rc<PageState>,
) {
    gtk::glib::timeout_add_local_once(std::time::Duration::from_millis(1000), move || {
        if !alive.get() {
            return;
        }
        if container.is_mapped() {
            let seen = view_signature(&identity::resolve_identity());
            if state.signature.replace(seen.clone()) != seen {
                refresher.request();
            }
        }
        watch(container.clone(), refresher.clone(), alive.clone(), state.clone());
    });
}
