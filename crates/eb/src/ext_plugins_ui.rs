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
const COL_ACTIONS: i32 = 190;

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

/// What the page would draw right now, as one comparable string. Approval
/// content hashing stays on explicit fills/rescans and status queries rather
/// than running on every one-second watchdog tick.
fn plugin_signature() -> String {
    let accepted = eb_plugin_ext_loader::list()
        .into_iter()
        .map(|entry| {
            format!(
                "{}:{}:{:?}:{:?}:{}:{}",
                entry.id,
                entry.enabled,
                entry.phase,
                entry.declared_capabilities,
                entry.execution,
                entry.capabilities.len()
            )
        })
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
    format!("{accepted}#{rejected}#{:?}", eb_plugin_ext_loader::state_error())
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

    fill_host_invoke_registry(container);
}

/// Capability authorization-scope note required by EvoPlugin-Spec PR#10
/// before any reserved mutation method can open.
fn capability_scope_annotation(capability: &str) -> Option<&'static str> {
    match capability {
        "schedule.write" => Some(
            "授权范围标注：schedule.write 尚未加入宿主能力目录；能力目录激活时既有预声明批准须 fail-closed 强制重审（不得自动授权）",
        ),
        "secrets.own" => Some(
            "授权范围标注：secrets.own 与只读方法 secrets.list/secrets.get 共用能力；同能力新增写方法不改变批准指纹，owner 须先裁定「保留并明确披露/重审」或「拆分能力（如 secrets.write）」，落地前保持未开放",
        ),
        _ => None,
    }
}

/// One registry row's display lines, pure so probes can assert the labels
/// without a GTK display. `mutation=true` rows stay visibly not open: their
/// approval surface has not landed, so no execution is offered.
pub(crate) fn host_invoke_entry_lines(
    row: &eb_plugin_ext_loader::HostInvokeRegistryEntry,
) -> Vec<String> {
    let effect = if row.entry.mutation {
        "副作用标识：mutation=true（写入/变更宿主持久状态）"
    } else {
        "副作用标识：mutation=false（只读）"
    };
    let capability = format!("所需 capability：{}", row.entry.capability);
    let (approval, availability) = if row.open {
        (
            "批准状态：按插件批准记录逐次复核（需插件已批准该能力）".to_string(),
            "开放状态：已开放".to_string(),
        )
    } else {
        (
            "批准状态：未开放（不可批准）".to_string(),
            "开放状态：未开放（mutation=true 授权面待 EvoPlugin-Spec#2 阶段二 RPC 落地）"
                .to_string(),
        )
    };
    let mut lines = vec![
        format!("{}.{}", row.entry.service, row.entry.method),
        effect.to_string(),
        capability,
        approval,
        availability,
    ];
    if row.entry.mutation && !row.open {
        if let Some(scope) = capability_scope_annotation(row.entry.capability) {
            lines.push(scope.to_string());
        }
    }
    lines
}

fn fill_host_invoke_registry(container: &gtk::Box) {
    let entries = eb_plugin_ext_loader::host_invoke_registry();
    eprintln!(
        "{}",
        eb_plugin_ext_loader::host_invoke_registry_audit()
    );
    container.pack_start(
        &text("受控接口登记表（host.invoke）", "eb-skill-stats"),
        false,
        false,
        0,
    );
    container.pack_start(
        &text(
            "mutation=true 条目仅展示登记元数据，当前保持未开放；宿主不会执行任何副作用方法。",
            "eb-skill-source",
        ),
        false,
        false,
        0,
    );
    let wrap = |value: &str, class_name: &str| {
        let label = text(value, class_name);
        label.set_line_wrap(true);
        label.set_line_wrap_mode(gtk::pango::WrapMode::WordChar);
        label
    };
    for row in &entries {
        let card = vbox(2);
        class(&card, "eb-plugin-row");
        for line in host_invoke_entry_lines(row) {
            card.pack_start(&wrap(&line, "eb-skill-source"), false, false, 0);
        }
        container.pack_start(&card, false, false, 0);
    }
}

fn approval_state_label(state: &str) -> &'static str {
    match state {
        "approved" => "已批准",
        "pending" => "待批准",
        "revoked" => "已撤销",
        "invalid" => "批准已失效（需重新批准）",
        "unavailable" => "内容完整性不可用",
        _ => "未知状态",
    }
}

fn execution_label(execution: &str) -> String {
    match execution {
        "backend" => "执行档：backend（全权进程，声明不限制其实际权限）".to_string(),
        "declarative" => "执行档：declarative（无 backend）".to_string(),
        other => format!("执行档：{other}"),
    }
}

fn declaration_diff(
    status: &eb_plugin_ext_loader::ApprovalStatus,
) -> Vec<String> {
    let Some(approved_caps) = status.approved_capabilities.as_ref() else {
        return Vec::new();
    };
    let mut parts = Vec::new();
    let added: Vec<&str> = status
        .capabilities
        .iter()
        .map(String::as_str)
        .filter(|cap| !approved_caps.iter().any(|known| known == cap))
        .collect();
    if !added.is_empty() {
        parts.push(format!("新增 {}", added.join(" / ")));
    }
    let removed: Vec<&str> = approved_caps
        .iter()
        .map(String::as_str)
        .filter(|cap| !status.capabilities.iter().any(|known| known == cap))
        .collect();
    if !removed.is_empty() {
        parts.push(format!("移除 {}", removed.join(" / ")));
    }
    if status
        .approved_execution
        .as_deref()
        .is_some_and(|approved| approved != status.execution)
    {
        parts.push(format!(
            "执行档 {} → {}",
            status.approved_execution.as_deref().unwrap_or("?"),
            status.execution
        ));
    }
    if status
        .approved_content_hash
        .as_deref()
        .is_some_and(|approved| Some(approved) != status.content_hash.as_deref())
    {
        parts.push("内容已变化".to_string());
    }
    parts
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
        ("开关 / 管理", COL_ACTIONS),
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

    let host_capabilities = eb_plugin_ext_loader::host_capabilities();
    for entry in entries {
        let card = vbox(4);
        class(&card, "eb-plugin-row");
        let row = hbox(12);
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
        card.pack_start(&row, false, false, 0);

        let details = vbox(2);
        let caps_text = if entry.declared_capabilities.is_empty() {
            "声明能力：未声明能力".to_string()
        } else {
            let shown: Vec<String> = entry
                .declared_capabilities
                .iter()
                .map(|capability| {
                    if host_capabilities.iter().any(|known| known == capability) {
                        capability.clone()
                    } else {
                        format!("{capability}（宿主未识别）")
                    }
                })
                .collect();
            format!("声明能力：{}", shown.join(" / "))
        };
        let wrap_detail = |value: &str, class_name: &str| {
            let label = text(value, class_name);
            label.set_line_wrap(true);
            label.set_line_wrap_mode(gtk::pango::WrapMode::WordChar);
            label
        };
        details.pack_start(&wrap_detail(&caps_text, "eb-skill-source"), false, false, 0);
        details.pack_start(
            &wrap_detail(&execution_label(&entry.execution), "eb-skill-source"),
            false,
            false,
            0,
        );
        let negotiated = if entry.capabilities.is_empty() {
            "传输握手能力：未握手".to_string()
        } else {
            format!("传输握手能力：{}", entry.capabilities.join(" / "))
        };
        details.pack_start(
            &wrap_detail(&negotiated, "eb-skill-source"),
            false,
            false,
            0,
        );

        match eb_plugin_ext_loader::approval_status(&entry.id) {
            Err(reason) => {
                details.pack_start(
                    &wrap_detail(&format!("批准状态查询失败：{reason}"), "eb-plugin-note"),
                    false,
                    false,
                    0,
                );
            }
            Ok(status) => {
                let mut approval_line = format!("批准状态：{}", approval_state_label(&status.state));
                if let Some(approved_at) = status.approved_at.as_deref() {
                    approval_line.push_str(&format!(" · 记录时间 {approved_at}"));
                }
                details.pack_start(
                    &wrap_detail(&approval_line, "eb-skill-source"),
                    false,
                    false,
                    0,
                );
                let hash_line = match status.content_hash.as_deref() {
                    Some(hash) => format!("内容哈希：{hash}"),
                    None => "内容哈希：不可用".to_string(),
                };
                details.pack_start(
                    &wrap_detail(&hash_line, "eb-skill-source"),
                    false,
                    false,
                    0,
                );
                if let Some(error) = status.integrity_error.as_deref() {
                    details.pack_start(
                        &wrap_detail(&format!("内容完整性不可用：{error}"), "eb-plugin-note"),
                        false,
                        false,
                        0,
                    );
                }
                if status.changed {
                    let diff = declaration_diff(&status);
                    let mut line = "声明已变化，需重新批准".to_string();
                    if !diff.is_empty() {
                        line.push_str(&format!("（{}）", diff.join("；")));
                    }
                    details.pack_start(&wrap_detail(&line, "eb-plugin-note"), false, false, 0);
                }
                if let Some(rejection) = status.last_rejection.as_ref() {
                    details.pack_start(
                        &wrap_detail(
                            &format!(
                                "最近拒绝：{} / {} · reason={} · {}",
                                rejection.interface,
                                rejection.capability,
                                rejection.reason,
                                rejection.at
                            ),
                            "eb-plugin-note",
                        ),
                        false,
                        false,
                        0,
                    );
                }

                let approval_actions = hbox(6);
                let approve_label = if status.state == "approved" {
                    "重新批准"
                } else if status.approved_capabilities.is_some() {
                    "重新批准"
                } else {
                    "批准"
                };
                let approve = gtk::Button::with_label(approve_label);
                approve.set_sensitive(status.content_hash.is_some());
                if status.content_hash.is_none() {
                    approve.set_tooltip_text(Some("内容完整性不可用，无法批准"));
                }
                let id_for_approve = entry.id.clone();
                let for_approve = refresher.clone();
                let state_for_approve = state.clone();
                approve.connect_clicked(move |_| {
                    let id = id_for_approve.clone();
                    let result = eb_plugin_ext_loader::approve(&id);
                    *state_for_approve.notice.borrow_mut() = match result {
                        Ok(status) => format!(
                            "'{id}' 已批准（{}）",
                            approval_state_label(&status.state)
                        ),
                        Err(reason) => format!("批准失败：{reason}"),
                    };
                    for_approve.request();
                });
                approval_actions.pack_start(&approve, false, false, 0);

                if status.approved_capabilities.is_some() || status.approved_at.is_some() {
                    let revoke = gtk::Button::with_label("撤销批准");
                    if status.state == "revoked" {
                        revoke.set_sensitive(false);
                    }
                    let id_for_revoke = entry.id.clone();
                    let for_revoke = refresher.clone();
                    let state_for_revoke = state.clone();
                    revoke.connect_clicked(move |_| {
                        let id = id_for_revoke.clone();
                        let result = eb_plugin_ext_loader::revoke_approval(&id);
                        *state_for_revoke.notice.borrow_mut() = match result {
                            Ok(status) => format!(
                                "'{id}' 批准已撤销（{}）",
                                approval_state_label(&status.state)
                            ),
                            Err(reason) => format!("撤销失败：{reason}"),
                        };
                        for_revoke.request();
                    });
                    approval_actions.pack_start(&revoke, false, false, 0);
                }

                if status.last_rejection.is_some() {
                    let clear = gtk::Button::with_label("清除拒绝记录");
                    let id_for_clear = entry.id.clone();
                    let for_clear = refresher.clone();
                    let state_for_clear = state.clone();
                    clear.connect_clicked(move |_| {
                        let id = id_for_clear.clone();
                        let result = eb_plugin_ext_loader::clear_rejection(&id);
                        *state_for_clear.notice.borrow_mut() = match result {
                            Ok(()) => format!("'{id}' 最近拒绝记录已清除"),
                            Err(reason) => format!("清除失败：{reason}"),
                        };
                        for_clear.request();
                    });
                    approval_actions.pack_start(&clear, false, false, 0);
                }
                details.pack_start(&approval_actions, false, false, 0);
            }
        }
        card.pack_start(&details, false, false, 0);
        table.pack_start(&card, false, false, 0);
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

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn registry_view_shows_mutation_entries_as_not_open() {
        const SPEC_CANDIDATES: &[(&str, &str, &str)] = &[
            ("schedule", "schedule", "schedule.write"),
            ("secrets", "put", "secrets.own"),
            ("secrets", "delete", "secrets.own"),
            ("secrets", "clear", "secrets.own"),
        ];
        let rows = eb_plugin_ext_loader::host_invoke_registry();
        let mutation_rows: Vec<_> = rows.iter().filter(|row| row.entry.mutation).collect();
        assert_eq!(
            mutation_rows.len(),
            SPEC_CANDIDATES.len(),
            "all four Spec PR#10 mutation candidates must be visible in the registry view"
        );
        let actual: Vec<_> = mutation_rows
            .iter()
            .map(|row| {
                (
                    row.entry.service,
                    row.entry.method,
                    row.entry.capability,
                )
            })
            .collect();
        assert_eq!(actual, SPEC_CANDIDATES);
        for row in mutation_rows {
            assert!(!row.open, "mutation entry must stay not open");
            assert_eq!(row.status(), "not_registered");
            let joined = host_invoke_entry_lines(row).join("\n");
            assert!(joined.contains("mutation=true"), "{joined}");
            assert!(
                joined.contains(&format!("所需 capability：{}", row.entry.capability)),
                "{joined}"
            );
            assert!(joined.contains("批准状态：未开放"), "{joined}");
            assert!(
                joined.contains("开放状态：未开放")
                    && joined.contains("EvoPlugin-Spec#2 阶段二 RPC 落地"),
                "{joined}"
            );
            match row.entry.capability {
                "schedule.write" => {
                    assert!(
                        joined.contains("授权范围标注：schedule.write")
                            && joined.contains("fail-closed 强制重审"),
                        "{joined}"
                    );
                }
                "secrets.own" => {
                    assert!(
                        joined.contains("授权范围标注：secrets.own")
                            && joined.contains("secrets.list/secrets.get")
                            && joined.contains("不改变批准指纹")
                            && joined.contains("拆分能力（如 secrets.write）"),
                        "secrets rows must disclose the shared capability scope: {joined}"
                    );
                }
                other => panic!("unexpected mutation capability {other}"),
            }
        }
        let open_rows: Vec<_> = rows.iter().filter(|row| row.open).collect();
        assert!(!open_rows.is_empty(), "first-batch read entries stay open");
        for row in open_rows {
            assert!(!row.entry.mutation, "no mutation method may be open");
            assert_eq!(row.status(), "open");
            let joined = host_invoke_entry_lines(row).join("\n");
            assert!(joined.contains("开放状态：已开放"), "{joined}");
            assert!(!joined.contains("未开放"), "{joined}");
        }
    }

    #[test]
    fn registry_display_audit_is_metadata_only() {
        const SPEC_CANDIDATES: &[(&str, &str, &str, bool)] = &[
            ("schedule", "schedule", "schedule.write", false),
            ("secrets", "put", "secrets.own", true),
            ("secrets", "delete", "secrets.own", true),
            ("secrets", "clear", "secrets.own", true),
        ];
        let audit = eb_plugin_ext_loader::host_invoke_registry_audit();
        assert_eq!(audit["event"], json!("plugin.host_invoke_registry_displayed"));
        let entries = audit["entries"].as_array().expect("entries array");
        let mutation: Vec<_> = entries
            .iter()
            .filter(|entry| entry["mutation"] == json!(true))
            .collect();
        assert_eq!(mutation.len(), SPEC_CANDIDATES.len());
        for (entry, &(service, method, capability, idempotent)) in
            mutation.iter().zip(SPEC_CANDIDATES)
        {
            assert_eq!(entry["service"], json!(service));
            assert_eq!(entry["method"], json!(method));
            assert_eq!(entry["capability"], json!(capability));
            assert_eq!(entry["idempotent"], json!(idempotent));
            assert_eq!(entry["since"], json!("0.7.42"));
            assert_eq!(entry["status"], json!("not_registered"));
            assert_eq!(entry["open"], json!(false));
            assert!(
                entry.as_object().unwrap().keys().all(|key| {
                    matches!(
                        key.as_str(),
                        "service"
                            | "method"
                            | "capability"
                            | "mutation"
                            | "idempotent"
                            | "since"
                            | "open"
                            | "status"
                    )
                }),
                "display audit must stay metadata-only: {entry}"
            );
        }
        let open: Vec<_> = entries
            .iter()
            .filter(|entry| entry["open"] == json!(true))
            .collect();
        assert!(!open.is_empty());
        assert!(open.iter().all(|entry| entry["mutation"] == json!(false)));
    }
}
