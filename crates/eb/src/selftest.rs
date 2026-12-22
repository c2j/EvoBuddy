//! Smoke test, run with `EB_SELFTEST=1`.
//!
//! GTK reports neither a CSS parse failure nor a mistyped `@define-color` name:
//! a stylesheet with one bad line is dropped wholesale and the app silently
//! falls back to the default theme, which looks plausible enough to pass a
//! visual check. And a colour can resolve correctly while being applied to the
//! wrong node. So the test does two separate things:
//!
//!   * resolve the colour names the shell depends on, and
//!   * print the geometry each probed widget actually ended up with, to compare
//!     against the captured numbers in `docs/ui-spec/ui-spec.md`.
//!
//! Set `EB_SHOT=<path>` to also render the window to a PNG, which is the only
//! check that catches a colour on the wrong node or text clipped by a too-small
//! allocation. `EB_DEMO=1` submits a message first, so the conversation state can
//! be photographed too.
//!
//! `EB_ASSERT=1` turns the printed geometry report into an exit-code check (the
//! CI verify scripts use it) and does the same for the plugin flow's route
//! check; `EB_CLICK_ASSERT=1` does it for the click audit's stable observations.
//! All of them skip values that move with the window server, fonts or layout
//! timing.

use std::cell::{Cell, RefCell};
use std::rc::Rc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::OnceLock;

use gtk::glib::translate::{ToGlibPtr, ToGlibPtrMut};
use gtk::prelude::*;

use crate::shell::{Probes, Views};
use crate::spec;
/// Colour names the shell relies on.
///
/// The first five come from the generated token set; the last three are the
/// component-level alpha values measured off the live renderer, which are not in
/// `tokens.css` and so are defined locally in `ui/gtk.css`.
const COLOURS: [&str; 9] = [
    "bg_secondary",
    "bg_tertiary",
    "bg_hover_light",
    "bg_card",
    "border_strong",
    "color_bg_card_hover",
    "eb_text_primary",
    "eb_text_secondary",
    "eb_text_tertiary",
];

/// Whether any harness flag is set.
///
/// The harness drives everything from the first allocation, so *every* `EB_*`
/// flag needs it attached — the flags used to require `EB_SELFTEST=1` alongside
/// them, which silently did nothing when it was left out.
pub fn requested() -> bool {
    [
        "EB_SELFTEST",
        "EB_SHOT",
        "EB_ENTER",
        "EB_CLICK",
        "EB_CLICK_ASSERT",
        "EB_ASSERT",
        "EB_DEMO",
        "EB_DEMO_BLOCKS",
        "EB_ACP_DEMO",
        "EB_SCHEDULE_SMOKE",
        "EB_SCHEDULE_SHOTS",
        "EB_SCHEDULE_FLOW",
        "EB_PLUGIN_FLOW",
        "EB_PLUGIN_MOUNT",
        "EB_PANEL_RESTORE",
        "EB_ARTIFACT_MAX",
        "EB_PERMISSION_MAX",
        "EB_SCOPE_HINT",
        "EB_MAX_SHOT",
        "EB_TRANSFER_TASK",
    ]
    .iter()
    .any(|name| std::env::var_os(name).is_some())
}

/// The reading `EB_PANEL_RESTORE` seeds: one file, one snapshot, and no
/// written artifact — the state a user collapses the panel in.
pub const PANEL_RESTORE_NAME: &str = "restore-notes.txt";
pub const PANEL_RESTORE_BODY: &str = "collapse restore probe";

pub fn attach(
    views: &Rc<Views>,
    probes: &Probes,
    application: &gtk::Application,
    store: &crate::model::Store,
) {
    let window = views.window.clone();
    let probes: Vec<(String, gtk::Widget)> = probes
        .iter()
        .map(|(name, widget)| ((*name).to_string(), widget.clone()))
        .collect();
    let shot = std::env::var_os("EB_SHOT").map(|path| path.to_string_lossy().into_owned());
    let shot_delay = std::env::var("EB_SHOT_AFTER_MS")
        .ok()
        .and_then(|value| value.parse::<u64>().ok());

    // ---- the geometry report, once the first frame has been allocated ----
    let reported = Rc::new(Cell::new(false));
    let probe_store = store.clone();
    {
        let views = views.clone();
        let probes = probes.clone();
        let application = application.clone();
        let store = probe_store;
        window.connect_size_allocate(move |window, _| {
            // Fires again on every resize; only the first allocation matters.
            if reported.replace(true) {
                return;
            }
            // A widget receives ::size-allocate *before* its children are
            // allocated, so acting here reads a half-built tree: child
            // allocations are still stale. Defer to an idle callback, by which
            // point the frame has settled.
            let window = window.clone();
            let views = views.clone();
            let probes = probes.clone();
            let application = application.clone();
            let store = store.clone();
            gtk::glib::idle_add_local_once(move || {
                report(&window, &views, &probes);
                if enter_requested() {
                    // The composer defers its repaint through an idle, so the
                    // route only changes after this callback returns. Report
                    // from a further idle rather than blocking here —
                    // `test_widget_wait_for_draw` would wait for a frame that
                    // cannot be produced while the main loop is blocked.
                    let editor = enter_test(&views);
                    let views = views.clone();
                    let application = application.clone();
                    gtk::glib::idle_add_local_once(move || {
                        let detail = match &editor {
                            Some(editor) => format!("buffer={:?}", text_of(editor)),
                            None => "no eb-editor text view found".into(),
                        };
                        println!(
                            "enter: after={} (want conversation), {detail}",
                            views
                                .stack
                                .visible_child_name()
                                .map(|name| name.to_string())
                                .unwrap_or_else(|| "<none>".into())
                        );
                        application.quit();
                    });
                    return;
                }
                if std::env::var_os("EB_SCHEDULE_SMOKE").is_some() {
                    start_schedule_smoke(&views, &application);
                    return;
                }
                if let Some(dir) = std::env::var_os("EB_SCHEDULE_SHOTS") {
                    start_schedule_shots(
                        &views,
                        &application,
                        std::path::PathBuf::from(dir.to_string_lossy().into_owned()),
                    );
                    return;
                }
                if let Some(dir) = std::env::var_os("EB_SCHEDULE_FLOW") {
                    start_schedule_flow(
                        &views,
                        &application,
                        std::path::PathBuf::from(dir.to_string_lossy().into_owned()),
                    );
                    return;
                }
                if let Some(dir) = std::env::var_os("EB_PLUGIN_MOUNT") {
                    start_mount_flow(
                        &views,
                        &application,
                        std::path::PathBuf::from(dir.to_string_lossy().into_owned()),
                    );
                    return;
                }
                if let Some(dir) = std::env::var_os("EB_PLUGIN_FLOW") {
                    start_plugin_flow(
                        &views,
                        &application,
                        std::path::PathBuf::from(dir.to_string_lossy().into_owned()),
                    );
                    return;
                }
                if std::env::var_os("EB_PERMISSION_MAX").is_some() {
                    start_permission_max(&views, &store, &application);
                    return;
                }
                if std::env::var_os("EB_SCOPE_HINT").is_some() {
                    start_scope_hint(&views, &application);
                    return;
                }
                if std::env::var_os("EB_ARTIFACT_MAX").is_some() {
                    start_artifact_max(&views, &application);
                    return;
                }
                if std::env::var_os("EB_TRANSFER_TASK").is_some() {
                    start_transfer_flow(&views, &application);
                    return;
                }
                if click_requested() {
                    // The audit is a chain of click/observe pairs; each
                    // observation has to wait for the deferred repaint, so it
                    // drives itself through idles and quits at the end.
                    start_click_audit(&views, &application);
                    return;
                }
                if panel_restore_requested() {
                    start_panel_restore(&views, &application);
                    return;
                }
                if shot_requested() {
                    return;
                }
                application.quit();
            });
        });
    }

    // ---- optional: switch to the other artifact tab before the capture ----
    // Proves the live paint — not just the snapshot's forced allocation —
    // renders the tab a click selected.
    if std::env::var_os("EB_TAB_CLICK").is_some() {
        let views = views.clone();
        gtk::glib::timeout_add_local_once(std::time::Duration::from_millis(1500), move || {
            let tabs: Vec<gtk::Widget> = widgets(&views)
                .into_iter()
                .filter(|widget| widget.style_context().has_class("eb-tab"))
                .collect();
            if let Some(tab) = tabs.first() {
                click(tab, &views.window);
                eprintln!("tabclick: clicked {} of {} tabs", 1, tabs.len());
            } else {
                eprintln!("tabclick: no tabs to click");
            }
        });
    }

    // ---- the screenshot, on the first real paint ----
    //
    // `gtk_widget_draw` checks that the widget is *drawable*, which is only true
    // once the compositor has mapped and painted the toplevel. Drawing earlier
    // writes an empty — but perfectly well-formed — surface, so a timer is not
    // enough to make this deterministic. A paint of the window proves the
    // condition, so the first one schedules the capture.
    let Some(path) = shot else {
        return;
    };
    let captured = Rc::new(Cell::new(false));
    let application = application.clone();
    let views = views.clone();
    window.connect_draw(move |_, _| {
        if !captured.replace(true) {
            let views = views.clone();
            let path = path.clone();
            let application = application.clone();
            if let Some(delay) = shot_delay {
                gtk::glib::timeout_add_local_once(
                    std::time::Duration::from_millis(delay),
                    move || {
                        snapshot(&views, &path);
                        application.quit();
                    },
                );
            } else {
                gtk::glib::idle_add_local_once(move || {
                    snapshot(&views, &path);
                    application.quit();
                });
            }
        }
        gtk::glib::Propagation::Proceed
    });
}

fn shot_requested() -> bool {
    std::env::var_os("EB_SHOT").is_some()
}

fn enter_requested() -> bool {
    std::env::var_os("EB_ENTER").is_some()
}

fn click_requested() -> bool {
    std::env::var_os("EB_CLICK").is_some() || click_assert_requested()
}

/// `EB_ASSERT=1` turns the geometry/colour report into an exit-code assertion.
fn assert_requested() -> bool {
    std::env::var_os("EB_ASSERT").is_some()
}

/// `EB_CLICK_ASSERT=1` asserts the audit's stable observations, not just prints.
fn click_assert_requested() -> bool {
    std::env::var_os("EB_CLICK_ASSERT").is_some()
}

/// `EB_CLICK_SIGNAL=1` activates controls by emitting `clicked` instead of
/// synthesising pointer events, to tell "the handler is missing" apart from
/// "the event never arrived".
fn signal_only() -> bool {
    std::env::var_os("EB_CLICK_SIGNAL").is_some()
}

// ------------------------------------------------------------- the audit
//
// Every control the UI draws is activated in turn and the state it is supposed
// to move is read back afterwards. A control that reports "no change" is either
// unwired or unreachable, which is exactly the question this answers — the
// duplicate cue in the output is deliberate, since only an observable change
// proves a click did anything.

struct Step {
    label: String,
    activate: Rc<dyn Fn(&Views)>,
    observe: Rc<dyn Fn(&Views) -> String>,
}

/// Counted across the audit; `EB_CLICK_ASSERT=1` turns a non-zero count into a
/// failing exit status at the end.
static CLICK_FAILURES: AtomicUsize = AtomicUsize::new(0);

/// Counted by the plugin flow's own assertions (`EB_ASSERT=1` turns the count
/// into a failing exit status), kept apart from the click audit's counter.
static PLUGIN_FAILURES: AtomicUsize = AtomicUsize::new(0);

/// The observations that must hold for each step. Deliberately *not* the whole
/// line: toplevel counts, popover coordinates and the code pane's measured
/// scroll width move with the window server, fonts and layout timing.
fn expected_click(label: &str) -> &'static [&'static str] {
    // The audit runs with and without the EB_ARTIFACT seed; the seeded task's
    // prompt and two-file tab strip differ from the demo agent's one artifact,
    // so the steps that touch them branch on the seed.
    let seeded = std::env::var_os("EB_ARTIFACT").is_some();
    match label {
        "chip[0]" => &["Help me plan and build a small desktop utility."],
        "segmented 'Code'" => &["active segments: [1]"],
        "nav[1] (Experts)" => &["route=unbuilt"],
        "nav[0] (New Task)" => &["route=welcome"],
        "sidebar collapse" => &["sidebar visible=false", "reveal visible=true"],
        "sidebar reveal" => &["sidebar visible=true", "reveal visible=false"],
        "sidebar search" => &["menu open: visible=true", "5 of 5 menu rows visible"],
        "sidebar mini programs" => &["notice=\"Mini programs"],
        "sidebar filter menu" => &["11 of 11 menu rows visible"],
        "composer '+' menu" => &["4 of 4 menu rows visible"],
        "model selector menu" => {
            // Default + one row per manifest entry + dsh + Custom Model, so the
            // count follows the table instead of a number kept in step by hand.
            static ROWS: OnceLock<Vec<&'static str>> = OnceLock::new();
            ROWS.get_or_init(|| {
                let rows = crate::router::menu_labels().len();
                vec![Box::leak(
                    format!("{rows} of {rows} menu rows visible").into_boxed_str(),
                )]
            })
            .as_slice()
        }
        "Enter (submit via chip text)" => &["route=conversation", "Ask anything"],
        "chat search" => &["search bar visible=true"],
        "chat search close" => &["search bar visible=false"],
        "chat share" => &["notice=\"Sharing a task"],
        "task row (artifact seed)" => {
            if seeded {
                &["detail visible=true", "tabs=2", "file=\"demo.py\""]
            } else {
                &["detail visible=true", "tabs=1"]
            }
        }
        "artifact expand" => &["detail visible=true"],
        "artifact expand (back)" => &["detail visible=true"],
        "artifact card" => {
            if seeded {
                &[
                    "detail visible=true",
                    "tabs=2",
                    "file=\"notes.md\"",
                    "cards=2",
                ]
            } else {
                // Without the seed the open task may still be streaming, and
                // cards only settle under a completed answer; the panel state
                // is what the step can assert there.
                &["detail visible=true", "tabs=1"]
            }
        }
        "artifact tab" => {
            if seeded {
                &["detail visible=true", "tabs=2", "file=\"notes.md\""]
            } else {
                &["detail visible=true", "tabs=1"]
            }
        }
        "artifact new tab" => &["notice=\"Create an artifact tab"],
        "artifact tab close (x)" => {
            if seeded {
                &["detail visible=true", "tabs=1", "file=\"demo.py\""]
            } else {
                &["detail visible=false"]
            }
        }
        "artifact panel close (header)" => &["detail visible=false"],
        "task row (reopens panel)" => {
            if seeded {
                &["detail visible=true"]
            } else {
                // Without the seed the click lands on the task already open,
                // so the route — not the panel — is what the step proves.
                &["detail visible=false", "route=conversation"]
            }
        }
        "panel toggle (close)" => &[
            // Seeded: closes the panel the row above reopened. Unseeded: the
            // task has no artifact, so the toggle is a no-op on a closed panel.
            "detail visible=false",
        ],
        "copy message" => &["Copied"],
        "edit message" => {
            if seeded {
                &["Explain the selected artifact."]
            } else {
                &["Help me plan and build a small desktop utility."]
            }
        }
        "regenerate answer" => &["2 user bubbles"],
        "rate answer" => &["notice=\"This UI-only"],
        "section label (Workspaces)" => &["GtkButton:hidden"],
        "section label (Workspaces expand again)" => &["GtkButton:shown"],
        "user row menu" => &["1 of 1 menu rows visible"],
        "send button (empty input)" => &["route=conversation"],
        _ => &[],
    }
}

/// The needles this step's observation is missing; empty when it holds.
fn missing_click_observation(label: &str, observed: &str) -> Vec<&'static str> {
    expected_click(label)
        .iter()
        .copied()
        .filter(|needle| native_editor_needle_applies(observed, needle))
        .filter(|needle| !observed.contains(needle))
        .collect()
}

fn assert_click_observation(label: &str, observed: &str) {
    if !click_assert_requested() {
        return;
    }
    let expected = expected_click(label);
    if expected.is_empty() {
        eprintln!("click: ASSERT FAILED: no expectation for step {label:?}");
        CLICK_FAILURES.fetch_add(1, Ordering::SeqCst);
        return;
    }
    let missing = missing_click_observation(label, observed);
    if missing.is_empty() {
        return;
    }
    eprintln!("click: ASSERT FAILED: {label}: missing {missing:?} in {observed:?}");
    CLICK_FAILURES.fetch_add(1, Ordering::SeqCst);
}

/// `EB_SCHEDULE_SHOTS=<dir>` walks the Scheduled page and its two dialogs,
/// writing a PNG of each surface for visual comparison against the design
/// mockup. State comes from the seeded `EB_STATE` directory.
/// Draw the toplevel window whose title equals `title` into a PNG. Modal
/// dialogs are their own toplevels, so `snapshot` (which draws the main
/// window) cannot see them.
fn snapshot_titled(title: &str, path: &str) -> bool {
    let windows = gtk::Window::list_toplevels();
    for widget in &windows {
        let Ok(window) = widget.clone().downcast::<gtk::Window>() else {
            continue;
        };
        if window.title().as_deref() != Some(title) || !window.is_visible() {
            continue;
        }
        window.size_allocate(&window.allocation());
        let allocation = window.allocation();
        let (width, height) = (allocation.width(), allocation.height());
        if width <= 0 || height <= 0 {
            return false;
        }
        let Some(surface) =
            gtk::cairo::ImageSurface::create(gtk::cairo::Format::ARgb32, width, height).ok()
        else {
            return false;
        };
        let Some(context) = gtk::cairo::Context::new(&surface).ok() else {
            return false;
        };
        window.draw(&context);
        let Ok(mut file) = std::fs::File::create(path) else {
            return false;
        };
        if surface.write_to_png(&mut file).is_err() {
            return false;
        }
        println!("schedule-shots: wrote {path} ({width}x{height})");
        return true;
    }
    false
}

/// Click the first button whose label starts with `prefix` (tab labels embed
/// a live count, e.g. `Approvals (2)`).
fn click_labeled_prefix(prefix: &str) -> bool {
    let windows = gtk::Window::list_toplevels();
    for widget in &windows {
        let Ok(window) = widget.clone().downcast::<gtk::Window>() else {
            continue;
        };
        let mut button = None;
        walk_widgets(window.upcast_ref(), &mut |widget| {
            if button.is_some() {
                return;
            }
            if let Ok(found) = widget.clone().downcast::<gtk::Button>() {
                if found
                    .label()
                    .as_deref()
                    .is_some_and(|text| text.starts_with(prefix))
                {
                    button = Some(found);
                }
            }
        });
        if let Some(button) = button {
            button.emit_clicked();
            return true;
        }
    }
    false
}

fn start_schedule_shots(
    views: &Rc<Views>,
    application: &gtk::Application,
    dir: std::path::PathBuf,
) {
    let _ = std::fs::create_dir_all(&dir);
    views.window.present();
    let shot_main = {
        let views = views.clone();
        let dir = dir.clone();
        move |name: &str| {
            snapshot(&views, &dir.join(name).to_string_lossy());
            true
        }
    };
    let shot_dialog = {
        let dir = dir.clone();
        move |title: &str, name: &str| snapshot_titled(title, &dir.join(name).to_string_lossy())
    };
    let steps: Vec<FlowStep> = vec![
        FlowStep::Act("open-scheduled", {
            let views = views.clone();
            Box::new(move || smoke_open(&views).map(|_| true))
        }),
        FlowStep::Act("tasks", {
            let shot_main = shot_main.clone();
            Box::new(move || {
                shot_main("1-tasks.png");
                Ok(true)
            })
        }),
        FlowStep::Act(
            "to-approvals",
            Box::new(|| Ok(click_labeled_prefix("Approvals ("))),
        ),
        FlowStep::Act("approvals", {
            let shot_main = shot_main.clone();
            Box::new(move || {
                shot_main("2-approvals.png");
                Ok(true)
            })
        }),
        FlowStep::Act("to-records", Box::new(|| Ok(click_labeled("Records")))),
        FlowStep::Act("records", {
            let shot_main = shot_main.clone();
            Box::new(move || {
                shot_main("3-records.png");
                Ok(true)
            })
        }),
        FlowStep::Act("back-to-tasks", Box::new(|| Ok(click_labeled("Tasks")))),
        FlowStep::Act(
            "open-daily-plan",
            Box::new(|| Ok(click_labeled("Daily plan"))),
        ),
        FlowStep::Act("plan-dialog", {
            let shot_dialog = shot_dialog.clone();
            Box::new(move || {
                shot_dialog("Daily plan", "4-plan-dialog.png");
                Ok(true)
            })
        }),
        FlowStep::Act("close-plan", Box::new(|| Ok(click_labeled("Cancel")))),
        FlowStep::Act("open-new", Box::new(|| Ok(click_labeled("+ New")))),
        FlowStep::Act("new-dialog", {
            let shot_dialog = shot_dialog.clone();
            Box::new(move || {
                shot_dialog("New Scheduled Task", "5-new-dialog.png");
                Ok(true)
            })
        }),
        FlowStep::Act(
            "tile-periodic-click",
            Box::new(|| Ok(click_labeled("Periodic"))),
        ),
        FlowStep::WaitMs(300),
        FlowStep::Act("tile-periodic", {
            let shot_dialog = shot_dialog.clone();
            Box::new(move || {
                shot_dialog("New Scheduled Task", "6-tile-periodic.png");
                Ok(true)
            })
        }),
        FlowStep::Act(
            "tile-interval-click",
            Box::new(|| Ok(click_labeled("Interval"))),
        ),
        FlowStep::WaitMs(300),
        FlowStep::Act("tile-interval", {
            let shot_dialog = shot_dialog.clone();
            Box::new(move || {
                shot_dialog("New Scheduled Task", "7-tile-interval.png");
                Ok(true)
            })
        }),
        FlowStep::Act("tile-plan-click", {
            Box::new(|| Ok(click_labeled("Plan · approve · dispatch")))
        }),
        FlowStep::WaitMs(300),
        FlowStep::Act("tile-plan", {
            let shot_dialog = shot_dialog.clone();
            Box::new(move || {
                shot_dialog("New Scheduled Task", "8-tile-plan.png");
                Ok(true)
            })
        }),
        FlowStep::Act("close-new", Box::new(|| Ok(click_labeled("Cancel")))),
    ];
    let done = Rc::new(Cell::new(false));
    {
        let done = done.clone();
        gtk::glib::timeout_add_seconds_local(120, move || {
            if !done.get() {
                eprintln!("schedule-shots: FAIL timed out");
                std::process::exit(1);
            }
            gtk::glib::ControlFlow::Break
        });
    }
    let views = views.clone();
    let application = application.clone();
    gtk::glib::idle_add_local_once(move || {
        drive_shots(
            views,
            application,
            dir,
            Rc::new(steps),
            Rc::new(Cell::new(0)),
            done,
        );
    });
}

fn drive_shots(
    views: Rc<Views>,
    application: gtk::Application,
    dir: std::path::PathBuf,
    steps: Rc<Vec<FlowStep>>,
    index: Rc<Cell<usize>>,
    done: Rc<Cell<bool>>,
) {
    let position = index.get();
    if position >= steps.len() {
        done.set(true);
        println!("schedule-shots: OK -> {}", dir.display());
        application.quit();
        return;
    }
    match &steps[position] {
        FlowStep::WaitMs(ms) => {
            let views = views.clone();
            let application = application.clone();
            let steps = steps.clone();
            let index = index.clone();
            let dir = dir.clone();
            let done = done.clone();
            gtk::glib::timeout_add_local_once(std::time::Duration::from_millis(*ms), move || {
                index.set(position + 1);
                drive_shots(views, application, dir, steps, index, done);
            });
            return;
        }
        FlowStep::Act(label, run) => match run() {
            Ok(true) => println!("schedule-shots: step {position} {label} ok"),
            Ok(false) => {
                eprintln!("schedule-shots: FAIL step {position} ({label})");
                std::process::exit(1);
            }
            Err(reason) => {
                eprintln!("schedule-shots: FAIL step {position} ({label}): {reason}");
                std::process::exit(1);
            }
        },
    }
    index.set(position + 1);
    let views = views.clone();
    let application = application.clone();
    gtk::glib::idle_add_local_once(move || {
        drive_shots(views, application, dir, steps, index, done);
    });
}

fn click_sidebar_task(title: &str) -> bool {
    let windows = gtk::Window::list_toplevels();
    for widget in &windows {
        let Ok(window) = widget.clone().downcast::<gtk::Window>() else {
            continue;
        };
        let mut target = None;
        walk_widgets(window.upcast_ref(), &mut |widget| {
            if target.is_some() {
                return;
            }
            if let Ok(label) = widget.clone().downcast::<gtk::Label>() {
                if label.text() == title {
                    target = Some(label);
                }
            }
        });
        if let Some(label) = target {
            let Some(button) = label.ancestor(gtk::Button::static_type()) else {
                return false;
            };
            let Ok(button) = button.downcast::<gtk::Button>() else {
                return false;
            };
            button.emit_clicked();
            return true;
        }
    }
    false
}

enum FlowStep {
    /// Run the action. `Ok(true)` done, `Ok(false)` retry (up to 10), `Err` fail.
    Act(&'static str, Box<dyn Fn() -> Result<bool, String>>),
    WaitMs(u64),
}

/// `EB_SCHEDULE_FLOW=<dir>` walks create → edit → scheduled run → approval →
/// dispatch → conversation, capturing a PNG at each stage.
fn start_schedule_flow(views: &Rc<Views>, application: &gtk::Application, dir: std::path::PathBuf) {
    let _ = std::fs::create_dir_all(&dir);
    views.window.present();
    let steps: Vec<FlowStep> = vec![
        FlowStep::Act("open-scheduled", {
            let views = views.clone();
            Box::new(move || smoke_open(&views).map(|_| true))
        }),
        FlowStep::Act("open-create", {
            let views = views.clone();
            Box::new(move || smoke_open_dialog(&views).map(|_| true))
        }),
        FlowStep::Act("fill-create", {
            let dir = dir.clone();
            Box::new(move || {
                fill_daily_plan_dialog(Some(&dir.join("01-create-filled.png").to_string_lossy()))
                    .map(|_| true)
            })
        }),
        FlowStep::Act("task-created", {
            let dir = dir.clone();
            let views = views.clone();
            Box::new(move || {
                let page = widget_text_all();
                if !page.contains("Morning plan") {
                    return Err("saved plan is not on the Tasks tab".into());
                }
                snapshot(&views, &dir.join("02-task-created.png").to_string_lossy());
                Ok(true)
            })
        }),
        FlowStep::Act("run-now", {
            let views = views.clone();
            Box::new(|| smoke_run().map(|_| true))
        }),
        FlowStep::Act("to-approval-queue", {
            let views = views.clone();
            Box::new(|| smoke_approvals_tab().map(|_| true))
        }),
        FlowStep::Act("approval-queue", {
            let dir = dir.clone();
            let views = views.clone();
            Box::new(move || {
                snapshot(&views, &dir.join("03-approval-queue.png").to_string_lossy());
                Ok(true)
            })
        }),
        FlowStep::Act("open-edit", {
            let dir = dir.clone();
            Box::new(move || {
                if !click_labeled("Edit") {
                    return Err("Edit button is missing".into());
                }
                snapshot_titled(
                    "Edit this item",
                    &dir.join("04-edit-item.png").to_string_lossy(),
                );
                Ok(true)
            })
        }),
        FlowStep::Act("close-edit", {
            Box::new(|| {
                if !click_labeled("Cancel") {
                    return Err("Cancel button is missing".into());
                }
                Ok(true)
            })
        }),
        FlowStep::Act("approve", {
            let views = views.clone();
            Box::new(|| smoke_approve().map(|_| true))
        }),
        FlowStep::WaitMs(1500),
        FlowStep::Act("dispatched", {
            let views = views.clone();
            Box::new(move || {
                smoke_dispatched(&views)?;
                Ok(true)
            })
        }),
        FlowStep::Act("records", {
            let dir = dir.clone();
            let views = views.clone();
            Box::new(move || {
                if !click_labeled("Records") {
                    return Err("Records tab is missing".into());
                }
                snapshot(&views, &dir.join("05-run-records.png").to_string_lossy());
                Ok(true)
            })
        }),
        FlowStep::Act("open-conversation", {
            Box::new(move || {
                if !click_sidebar_task("Write the changelog") {
                    return Ok(false); // the sidebar row can lag one refresh
                }
                Ok(true)
            })
        }),
        FlowStep::WaitMs(1500),
        FlowStep::Act("conversation", {
            let dir = dir.clone();
            let views = views.clone();
            Box::new(move || {
                snapshot(&views, &dir.join("06-conversation.png").to_string_lossy());
                Ok(true)
            })
        }),
    ];
    let done = Rc::new(Cell::new(false));
    {
        let done = done.clone();
        gtk::glib::timeout_add_seconds_local(120, move || {
            if !done.get() {
                eprintln!("schedule-flow: FAIL timed out");
                std::process::exit(1);
            }
            gtk::glib::ControlFlow::Break
        });
    }
    let views = views.clone();
    let application = application.clone();
    gtk::glib::idle_add_local_once(move || {
        drive_flow(
            views,
            application,
            dir,
            Rc::new(steps),
            Rc::new(Cell::new(0)),
            Rc::new(Cell::new(0)),
            done,
        );
    });
}

fn drive_flow(
    views: Rc<Views>,
    application: gtk::Application,
    dir: std::path::PathBuf,
    steps: Rc<Vec<FlowStep>>,
    index: Rc<Cell<usize>>,
    retries: Rc<Cell<usize>>,
    done: Rc<Cell<bool>>,
) {
    let position = index.get();
    if position >= steps.len() {
        done.set(true);
        println!("schedule-flow: OK -> {}", dir.display());
        application.quit();
        return;
    }
    match &steps[position] {
        FlowStep::WaitMs(ms) => {
            let views = views.clone();
            let application = application.clone();
            let steps = steps.clone();
            let index = index.clone();
            let retries = retries.clone();
            let dir = dir.clone();
            let done = done.clone();
            gtk::glib::timeout_add_local_once(std::time::Duration::from_millis(*ms), move || {
                index.set(position + 1);
                retries.set(0);
                drive_flow(views, application, dir, steps, index, retries, done);
            });
            return;
        }
        FlowStep::Act(label, run) => match run() {
            Ok(true) => {
                println!("schedule-flow: step {position} {label} ok");
                index.set(position + 1);
                retries.set(0);
            }
            Ok(false) => {
                let retry = retries.get() + 1;
                if retry > 10 {
                    eprintln!("schedule-flow: FAIL step {position} ({label}): gave up retrying");
                    std::process::exit(1);
                }
                retries.set(retry);
                println!("schedule-flow: step {position} {label} retry {retry}");
            }
            Err(reason) => {
                eprintln!("schedule-flow: FAIL step {position} ({label}): {reason}");
                std::process::exit(1);
            }
        },
    }
    // A deferred repaint must land before the next click or the next shot.
    let views = views.clone();
    let application = application.clone();
    gtk::glib::idle_add_local_once(move || {
        drive_flow(views, application, dir, steps, index, retries, done);
    });
}

/// `EB_SCHEDULE_SMOKE=1` opens Scheduled, saves a daily plan, runs it, approves
/// the standing task, and checks the open page stays put.
/// `EB_TRANSFER_TASK=<index>` drives the one-click transfer entry through the
/// same sidebar task action menu callback the app uses, then polls the status
/// JSON written by `crate::transfer`.
fn start_transfer_flow(views: &Rc<Views>, application: &gtk::Application) {
    let index = std::env::var("EB_TRANSFER_TASK")
        .ok()
        .and_then(|value| value.parse::<usize>().ok())
        .unwrap_or(0);
    let Some(status_path) = std::env::var("EVOBUDDY_TRANSFER_STATUS")
        .ok()
        .filter(|value| !value.trim().is_empty())
        .map(std::path::PathBuf::from)
    else {
        eprintln!("transfer-flow: FAIL EVOBUDDY_TRANSFER_STATUS is required");
        std::process::exit(1);
    };
    let views = views.clone();
    let application = application.clone();
    gtk::glib::timeout_add_local_once(std::time::Duration::from_millis(200), move || {
        if std::env::var_os("EB_TRANSFER_CHILD_TREE").is_some() {
            use eb_api::process::{ProcessSupervisor, SidecarSpec};
            let supervisor = crate::process_supervisor::active()
                .expect("host process supervisor not mounted");
            let spec = SidecarSpec {
                name: "transfer-harness-child-tree".into(),
                program: std::path::PathBuf::from("/bin/sh"),
                args: vec!["-c".into(), "sleep 300 & sleep 300 & wait".into()],
                env: Vec::new(),
                cwd: None,
                kill_on_host_exit: true,
            };
            match supervisor.spawn_managed("transfer-harness", spec) {
                Ok(pid) => println!("transfer-flow: spawned live child tree {:?}", pid),
                Err(error) => {
                    eprintln!("transfer-flow: FAIL could not spawn child tree: {error}");
                    std::process::exit(1);
                }
            }
            std::thread::sleep(std::time::Duration::from_millis(150));
        }
        (views.open_task)(index);
        views.run_task_action(crate::sidebar::TaskAction::Transfer, index);
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(120);
        let application = application.clone();
        let status_path = status_path.clone();
        gtk::glib::timeout_add_local(std::time::Duration::from_millis(100), move || {
            if let Ok(text) = std::fs::read_to_string(&status_path) {
                if let Ok(value) = serde_json::from_str::<serde_json::Value>(&text) {
                    let state = value["state"].as_str().unwrap_or("");
                    if state == "succeeded" {
                        println!("transfer-flow: OK {}", text);
                        application.quit();
                        return gtk::glib::ControlFlow::Break;
                    }
                    if state == "failed" {
                        eprintln!("transfer-flow: FAIL {}", text);
                        std::process::exit(1);
                    }
                }
            }
            if std::time::Instant::now() >= deadline {
                eprintln!("transfer-flow: FAIL timed out waiting for {}", status_path.display());
                std::process::exit(1);
            }
            gtk::glib::ControlFlow::Continue
        });
    });
}

fn start_schedule_smoke(views: &Rc<Views>, application: &gtk::Application) {
    views.window.present();
    if let Some(window) = views.window.window() {
        window.focus(gtk::gdk::ffi::GDK_CURRENT_TIME as u32);
    }
    let done = Rc::new(Cell::new(false));
    let done_flag = done.clone();
    gtk::glib::timeout_add_seconds_local(12, move || {
        if !done_flag.get() {
            eprintln!("schedule-smoke: FAIL timed out");
            std::process::exit(1);
        }
        gtk::glib::ControlFlow::Break
    });
    let views = views.clone();
    let application = application.clone();
    gtk::glib::idle_add_local_once(move || {
        drive_schedule_smoke(views, application, Rc::new(Cell::new(0)), done);
    });
}

fn drive_schedule_smoke(
    views: Rc<Views>,
    application: gtk::Application,
    step: Rc<Cell<u8>>,
    done: Rc<Cell<bool>>,
) {
    let index = step.get();
    let result = match index {
        0 => smoke_open(&views),
        1 => smoke_open_dialog(&views),
        2 => smoke_dialog(),
        3 => smoke_run(),
        4 => smoke_approvals_tab(),
        5 => smoke_approve(),
        6 => smoke_dispatched(&views),
        _ => {
            done.set(true);
            println!("schedule-smoke: OK");
            application.quit();
            return;
        }
    };
    if let Err(reason) = result {
        eprintln!("schedule-smoke: FAIL step {index}: {reason}");
        eprintln!(
            "schedule-smoke: page:\n{}",
            widget_text(views.window.upcast_ref())
        );
        done.set(true);
        application.quit();
        std::process::exit(1);
    }
    step.set(index + 1);
    gtk::glib::idle_add_local_once(move || {
        drive_schedule_smoke(views, application, step, done);
    });
}

fn smoke_open(views: &Views) -> Result<(), String> {
    // Find the row by its label: nav indices shift whenever the plugin adds
    // or removes a row, and this smoke test only cares which page opens.
    let button = views
        .sidebar
        .nav
        .borrow()
        .iter()
        .find(|button| widget_text(button.upcast_ref()).contains("Scheduled"))
        .cloned()
        .ok_or_else(|| {
            format!(
                "no Scheduled nav row among {} rows",
                views.sidebar.nav.borrow().len()
            )
        })?;
    // Emit `clicked` directly. The repaint is queued on the next idle, so the
    // following step is what observes the Scheduled page.
    button.clicked();
    Ok(())
}

fn smoke_open_dialog(views: &Views) -> Result<(), String> {
    let page = widget_text(views.window.upcast_ref());
    if !page.contains("Scheduled Tasks") || !page.contains("Daily plan") {
        let route = views
            .stack
            .visible_child_name()
            .map(|name| name.to_string())
            .unwrap_or_else(|| "<none>".into());
        return Err(format!("Scheduled page did not paint (route={route})"));
    }
    if !click_labeled("Daily plan") {
        return Err("Daily plan button is missing".into());
    }
    Ok(())
}

fn smoke_dialog() -> Result<(), String> {
    fill_daily_plan_dialog(None)
}

/// Fill the open Daily plan dialog; when `shot` is given, capture the filled
/// dialog before saving.
fn fill_daily_plan_dialog(shot: Option<&str>) -> Result<(), String> {
    let Some(dialog) = gtk::Window::list_toplevels()
        .into_iter()
        .find_map(|widget| {
            let window = widget.downcast::<gtk::Window>().ok()?;
            if window.title().as_deref() == Some("Daily plan") && window.is_visible() {
                Some(window)
            } else {
                None
            }
        })
    else {
        return Err("daily plan dialog did not open".into());
    };
    let mut entries = Vec::new();
    let mut editor = None;
    walk_widgets(dialog.upcast_ref(), &mut |widget| {
        if let Ok(entry) = widget.clone().downcast::<gtk::Entry>() {
            entries.push(entry);
        }
        if editor.is_none() {
            if let Ok(view) = widget.clone().downcast::<gtk::TextView>() {
                editor = Some(view);
            }
        }
    });
    if entries.len() < 2 {
        return Err(format!("dialog has {} entries", entries.len()));
    }
    entries[0].set_text("Morning plan");
    entries[1].set_text("08:30");
    let Some(editor) = editor else {
        return Err("dialog has no text view".into());
    };
    let Some(buffer) = editor.buffer() else {
        return Err("dialog text view has no buffer".into());
    };
    buffer.set_text("Write the changelog");
    if let Some(path) = shot {
        snapshot_titled("Daily plan", path);
    }
    if !click_labeled("Schedule") {
        return Err("Schedule button is missing".into());
    }
    Ok(())
}

fn smoke_run() -> Result<(), String> {
    let page = widget_text_all();
    if !page.contains("Morning plan") {
        return Err("saved plan is not on the Tasks tab".into());
    }
    if !click_labeled("Run now") {
        return Err("Run now button is missing".into());
    }
    Ok(())
}

fn smoke_approvals_tab() -> Result<(), String> {
    let page = widget_text_all();
    if !page.contains("Approvals (1)") {
        return Err("run now did not leave one plan waiting".into());
    }
    if !click_labeled("Approvals (1)") {
        return Err("Approvals tab is missing".into());
    }
    Ok(())
}

fn smoke_approve() -> Result<(), String> {
    let page = widget_text_all();
    if !page.contains("pre-approve tool calls") {
        return Err("approval card does not say tool calls are pre-approved".into());
    }
    if !page.contains("Write the changelog") {
        return Err("standing task is not on the approval card".into());
    }
    if !click_labeled("Approve all") {
        return Err("Approve all button is missing".into());
    }
    Ok(())
}

fn smoke_dispatched(views: &Views) -> Result<(), String> {
    let route = views
        .stack
        .visible_child_name()
        .map(|name| name.to_string())
        .unwrap_or_default();
    if route != "unbuilt" {
        return Err(format!("approving switched the open page to {route}"));
    }
    let page = widget_text_all();
    if !page.contains("No plans waiting for approval.") {
        return Err("approved plan is still in the queue".into());
    }
    if !page.contains("Write the changelog") {
        return Err("approved item did not become a sidebar task".into());
    }
    Ok(())
}

fn click_labeled(label: &str) -> bool {
    let windows = gtk::Window::list_toplevels();
    for widget in &windows {
        let Ok(window) = widget.clone().downcast::<gtk::Window>() else {
            continue;
        };
        let mut button = None;
        walk_widgets(window.upcast_ref(), &mut |widget| {
            if button.is_some() {
                return;
            }
            if let Ok(found) = widget.clone().downcast::<gtk::Button>() {
                if found.label().as_deref() == Some(label) {
                    button = Some(found);
                }
            }
        });
        if let Some(button) = button {
            button.clicked();
            return true;
        }
    }
    false
}

fn widget_text_all() -> String {
    let mut text = String::new();
    for window in gtk::Window::list_toplevels() {
        text.push_str(&widget_text(&window));
    }
    text
}

fn widget_text(widget: &gtk::Widget) -> String {
    let mut text = String::new();
    walk_widgets(widget, &mut |widget| {
        if let Ok(label) = widget.clone().downcast::<gtk::Label>() {
            text.push_str(&label.text());
            text.push('\n');
        }
        if let Ok(button) = widget.clone().downcast::<gtk::Button>() {
            if let Some(label) = button.label() {
                text.push_str(&label);
                text.push('\n');
            }
        }
    });
    text
}

fn walk_widgets(widget: &gtk::Widget, visit: &mut dyn FnMut(&gtk::Widget)) {
    visit(widget);
    if let Ok(container) = widget.clone().downcast::<gtk::Container>() {
        for child in container.children() {
            walk_widgets(&child, visit);
        }
    }
}

fn panel_restore_requested() -> bool {
    std::env::var_os("EB_PANEL_RESTORE").is_some()
}

/// Issue #54 V1, end to end: collapse the panel while a reading page is on
/// screen, reopen it, and the same file's reading page has to come back — not
/// the written-files strip, not the file list. `main.rs` seeds the task under
/// the same flag.
fn start_panel_restore(views: &Rc<Views>, application: &gtk::Application) {
    views.window.present();
    let views = views.clone();
    let application = application.clone();
    gtk::glib::idle_add_local_once(move || {
        drive_panel_restore(views, application, Rc::new(Cell::new(0)));
    });
}

fn drive_panel_restore(views: Rc<Views>, application: gtk::Application, step: Rc<Cell<u8>>) {
    let index = step.get();
    let result = match index {
        0 => expect_reading_page(&views, "before the collapse"),
        1 => click_tooltip(&views, "Hide artifact panel"),
        2 => expect_panel_collapsed(&views),
        3 => click_tooltip(&views, "Open right panel ⇧⌘B"),
        4 => expect_reading_page(&views, "after the reopen"),
        _ => {
            println!("panel-restore: OK");
            application.quit();
            return;
        }
    };
    if let Err(reason) = result {
        eprintln!("panel-restore: FAIL step {index}: {reason}");
        eprintln!(
            "panel-restore: panel:\n{}",
            widget_text(views.detail.root.upcast_ref())
        );
        application.quit();
        std::process::exit(1);
    }
    step.set(index + 1);
    gtk::glib::idle_add_local_once(move || {
        drive_panel_restore(views, application, step);
    });
}

fn click_tooltip(views: &Views, tooltip: &str) -> Result<(), String> {
    let button =
        by_tooltip(views, tooltip).ok_or_else(|| format!("no {tooltip:?} button on screen"))?;
    click(&button, &views.window);
    Ok(())
}

fn expect_panel_collapsed(views: &Views) -> Result<(), String> {
    if views.detail.root.is_visible() {
        return Err("the panel did not collapse".into());
    }
    Ok(())
}

/// The panel is open, the reading page is the page on screen, and it shows
/// the seeded file with the seeded snapshot bytes.
fn expect_reading_page(views: &Views, when: &str) -> Result<(), String> {
    if !views.detail.root.is_visible() {
        return Err(format!("the panel is not open {when}"));
    }
    let column = by_class(views, "eb-files-reading")
        .ok_or_else(|| format!("the reading page is not the page on screen {when}"))?;
    let mut name = None;
    let mut body = String::new();
    walk_widgets(&column, &mut |widget| {
        if name.is_none() && widget.style_context().has_class("eb-detail-file") {
            if let Ok(label) = widget.clone().downcast::<gtk::Label>() {
                name = Some(label.text().to_string());
            }
        }
        if let Ok(view) = widget.clone().downcast::<gtk::TextView>() {
            body.push_str(&text_of(&view));
        }
    });
    let name = name.ok_or_else(|| format!("the reading page has no file name {when}"))?;
    if name != PANEL_RESTORE_NAME {
        return Err(format!(
            "the reading page shows {name:?} {when}, want {PANEL_RESTORE_NAME:?}"
        ));
    }
    if !body.contains(PANEL_RESTORE_BODY) {
        return Err(format!(
            "the snapshot text is gone {when} (page shows {body:?})"
        ));
    }
    Ok(())
}

#[derive(Clone, Copy)]
struct ArtifactMaxGeom {
    window_w: i32,
    outer_pos: i32,
    detail_w: i32,
    messages_w: i32,
    detail_visible: bool,
    stack_visible: bool,
    conv_visible: bool,
}

fn artifact_max_geometry(views: &Views, phase: &str) -> ArtifactMaxGeom {
    let alloc = |widget: &gtk::Widget| {
        let a = widget.allocation();
        format!("{}x{}", a.width(), a.height())
    };
    let geom = ArtifactMaxGeom {
        window_w: views.window.size().0,
        outer_pos: views.outer.position(),
        detail_w: views.detail.root.allocation().width(),
        messages_w: views.conversation.messages.allocation().width(),
        detail_visible: views.detail.root.is_visible(),
        stack_visible: views.stack.is_visible(),
        conv_visible: views.conversation.root.is_visible(),
    };
    println!(
        "artifact-max: {phase} window={}x{} outer-pos={} inner={} sidebar={} stack={} conv={} messages={} composer={} detail={} detail-visible={} stack-visible={} conv-visible={}",
        geom.window_w,
        views.window.size().1,
        geom.outer_pos,
        alloc(&views.inner.clone().upcast::<gtk::Widget>()),
        alloc(&views.sidebar.root.clone().upcast::<gtk::Widget>()),
        alloc(&views.stack.clone().upcast::<gtk::Widget>()),
        alloc(&views.conversation.root.clone().upcast::<gtk::Widget>()),
        alloc(&views.conversation.messages.clone().upcast::<gtk::Widget>()),
        alloc(&views.chat_composer.root.clone().upcast::<gtk::Widget>()),
        alloc(&views.detail.root.clone().upcast::<gtk::Widget>()),
        geom.detail_visible,
        geom.stack_visible,
        geom.conv_visible,
    );
    geom
}

fn max_check(failures: &Cell<usize>, phase: &str, ok: bool, message: &str) {
    if !ok {
        eprintln!("artifact-max: ASSERT FAILED ({phase}): {message}");
        failures.set(failures.get() + 1);
    }
}

fn start_artifact_max(views: &Rc<Views>, application: &gtk::Application) {
    views.window.present();
    let views = views.clone();
    let application = application.clone();
    let failures = Rc::new(Cell::new(0usize));
    gtk::glib::timeout_add_local_once(std::time::Duration::from_millis(250), move || {
        drive_artifact_max(views, application, Rc::new(Cell::new(0u8)), failures);
    });
}

fn drive_artifact_max(
    views: Rc<Views>,
    application: gtk::Application,
    step: Rc<Cell<u8>>,
    failures: Rc<Cell<usize>>,
) {
    let index = step.get();
    step.set(index + 1);
    let sidebar = spec::SIDEBAR_WIDTH;
    // GtkPaned's separator is the CSS 1px sash between the two children.
    const HANDLE: i32 = 1;
    match index {
        0 => {
            let g = artifact_max_geometry(&views, "before");
            max_check(
                &failures,
                "before",
                g.detail_visible && g.stack_visible && g.outer_pos > sidebar && g.messages_w > 1,
                "expected an open panel beside a laid-out conversation",
            );
            if let Some(button) = by_tooltip(&views, "Give the panel the whole window") {
                click(&button, &views.window);
            } else {
                println!("artifact-max: maximize button missing");
                application.quit();
                std::process::exit(1);
            }
        }
        1 => {
            let g = artifact_max_geometry(&views, "maximised");
            let full = g.window_w - sidebar - HANDLE;
            max_check(
                &failures,
                "maximised",
                g.detail_visible
                    && !g.stack_visible
                    && g.outer_pos == sidebar
                    && g.detail_w == full,
                &format!(
                    "panel should fill {full}px (outer-pos {sidebar}); got outer-pos {} detail {}",
                    g.outer_pos, g.detail_w
                ),
            );
            if let Some(path) = std::env::var_os("EB_MAX_SHOT") {
                snapshot(&views, &path.to_string_lossy());
            }
            // A drag right while maximised must not reopen a gap over the
            // hidden conversation.
            views.outer.set_position(sidebar + 320);
        }
        2 => {
            let g = artifact_max_geometry(&views, "maximised after drag");
            let full = g.window_w - sidebar - HANDLE;
            max_check(
                &failures,
                "maximised after drag",
                g.detail_visible
                    && !g.stack_visible
                    && g.outer_pos == sidebar
                    && g.detail_w == full,
                &format!(
                    "maximised sash should stay pinned at {sidebar}; got outer-pos {} detail {}",
                    g.outer_pos, g.detail_w
                ),
            );
            if let Some(button) = by_tooltip(&views, "Give the panel the whole window") {
                click(&button, &views.window);
            }
        }
        3 => {
            let g = artifact_max_geometry(&views, "restored");
            max_check(
                &failures,
                "restored",
                g.detail_visible
                    && g.stack_visible
                    && g.outer_pos > sidebar
                    && g.detail_w == g.window_w - g.outer_pos - HANDLE
                    && g.messages_w > 1,
                &format!(
                    "restore should bring the shared layout back; got outer-pos {} detail {} messages {}",
                    g.outer_pos, g.detail_w, g.messages_w
                ),
            );
            // Drag left past the conversation's real minimum: GtkPaned
            // clamps, and the message column must follow the clamped pane.
            views.outer.set_position(700);
        }
        4 => {
            let g = artifact_max_geometry(&views, "left-drag clamp");
            let pane = g.outer_pos - sidebar;
            let expected_messages = crate::shell::adaptive_message_width(pane, true);
            max_check(
                &failures,
                "left-drag clamp",
                g.stack_visible
                    && g.outer_pos > 700
                    && g.outer_pos > sidebar
                    && g.detail_w == g.window_w - g.outer_pos - HANDLE
                    && g.messages_w == expected_messages,
                &format!(
                    "left drag should clamp above 700 and lay out for the actual pane; got outer-pos {} detail {} messages {} (want {expected_messages})",
                    g.outer_pos, g.detail_w, g.messages_w
                ),
            );
            // Drag right past the panel's content minimum.
            views.outer.set_position(g.window_w - 100);
        }
        5 => {
            let g = artifact_max_geometry(&views, "right-drag clamp");
            let pane = g.outer_pos - sidebar;
            let expected_messages = crate::shell::adaptive_message_width(pane, true);
            let panel_min = views.detail.root.preferred_width().0;
            max_check(
                &failures,
                "right-drag clamp",
                g.stack_visible
                    && g.outer_pos < g.window_w - 100
                    && g.outer_pos > sidebar
                    && g.detail_w >= panel_min
                    && g.detail_w == g.window_w - g.outer_pos - HANDLE
                    && g.messages_w == expected_messages,
                &format!(
                    "right drag should clamp at the panel minimum {panel_min}; got outer-pos {} detail {} messages {} (want {expected_messages})",
                    g.outer_pos, g.detail_w, g.messages_w
                ),
            );
            if let Some(button) = by_tooltip(&views, "Give the panel the whole window") {
                click(&button, &views.window);
            }
        }
        6 => {
            let g = artifact_max_geometry(&views, "maximised again");
            let full = g.window_w - sidebar - HANDLE;
            max_check(
                &failures,
                "maximised again",
                g.detail_visible
                    && !g.stack_visible
                    && g.outer_pos == sidebar
                    && g.detail_w == full,
                &format!(
                    "maximising after a drag should refill {full}px; got outer-pos {} detail {}",
                    g.outer_pos, g.detail_w
                ),
            );
            // Switching task resets the transient maximised view state.
            (views.open_task)(0);
        }
        _ => {
            let g = artifact_max_geometry(&views, "task-switch reset");
            max_check(
                &failures,
                "task-switch reset",
                g.detail_visible
                    && g.stack_visible
                    && g.outer_pos > sidebar
                    && g.detail_w == g.window_w - g.outer_pos - HANDLE
                    && g.messages_w > 1,
                &format!(
                    "task switch should restore the shared layout; got outer-pos {} detail {} messages {} stack-visible {}",
                    g.outer_pos, g.detail_w, g.messages_w, g.stack_visible
                ),
            );
            let failed = failures.get();
            if assert_requested() && failed > 0 {
                eprintln!("artifact-max: {failed} assertion(s) failed");
                application.quit();
                std::process::exit(1);
            }
            if assert_requested() {
                println!("artifact-max: OK");
            }
            application.quit();
            return;
        }
    }
    gtk::glib::timeout_add_local_once(std::time::Duration::from_millis(300), move || {
        drive_artifact_max(views, application, step, failures);
    });
}

/// `EB_PERMISSION_MAX=1` (with `EB_FAKE_AGENT=1` and
/// `EB_FAKE_PERMISSION_ASK=1`; the flag seeds its own artifact task): an
/// approval arriving while the panel is maximised and the conversation stack
/// is hidden must still render in a well-formed, clickable surface for both
/// permission paths — the inline card and the host popover. The probe clicks
/// Allow once in each, waits for the fake agent to finish, then restores the
/// layout.
struct PermissionMaxState {
    phase: u8,
    tick: u32,
    inline_rx: Option<std::sync::mpsc::Receiver<eb_api::PermissionDecision>>,
}

fn permission_max_fail(application: &gtk::Application, message: &str) -> ! {
    eprintln!("permission-max: ASSERT FAILED: {message}");
    application.quit();
    std::process::exit(1);
}

fn permission_max_set(state: &Rc<RefCell<PermissionMaxState>>, phase: u8) {
    let mut state = state.borrow_mut();
    state.phase = phase;
    state.tick = 0;
}

fn permission_max_maximised_ok(views: &Views) -> (bool, String) {
    let sidebar = spec::SIDEBAR_WIDTH;
    const HANDLE: i32 = 1;
    let window_w = views.window.size().0;
    let window_h = views.window.size().1;
    let outer_pos = views.outer.position();
    let detail_w = views.detail.root.allocation().width();
    let detail_h = views.detail.root.allocation().height();
    let full = window_w - sidebar - HANDLE;
    let detail_visible = views.detail.root.is_visible();
    let stack_visible = views.stack.is_visible();
    let conv_visible = views.conversation.root.is_visible();
    let ok = detail_visible && !stack_visible && outer_pos == sidebar && detail_w == full;
    (
        ok,
        format!(
            "window={window_w}x{window_h} outer-pos={outer_pos} detail={detail_w}x{detail_h} stack-visible={stack_visible} conv-visible={conv_visible}"
        ),
    )
}

fn button_with_label_under(root: &gtk::Widget, label: &str) -> Option<gtk::Button> {
    let mut found = None;
    walk_widgets(root, &mut |widget: &gtk::Widget| {
        if found.is_some() {
            return;
        }
        if let Ok(button) = widget.clone().downcast::<gtk::Button>() {
            if button.label().map(|text| text.to_string() == label).unwrap_or(false) {
                found = Some(button);
            }
        }
    });
    found
}

fn labels_under(root: &gtk::Widget) -> Vec<String> {
    let mut labels = Vec::new();
    walk_widgets(root, &mut |widget: &gtk::Widget| {
        if let Ok(label) = widget.clone().downcast::<gtk::Label>() {
            labels.push(label.text().to_string());
        }
    });
    labels
}

/// `EB_SCOPE_HINT=1`: the permission-mode and expert-tier scope hints must be
/// on screen, not only in source. Checks the ◇ pill tooltip and menu footer,
/// the ⓘ context popover row, and the Experts panel tier note.
fn scope_hint_fail(application: &gtk::Application, message: &str) -> ! {
    eprintln!("scope-hint: ASSERT FAILED: {message}");
    application.quit();
    std::process::exit(1);
}

fn scope_hint_button(views: &Views, tooltip: &str) -> Option<gtk::Button> {
    widgets(views).into_iter().find_map(|widget| {
        let button = widget.downcast::<gtk::Button>().ok()?;
        let matches = button
            .tooltip_text()
            .map(|text| text == tooltip)
            .unwrap_or(false);
        (matches && button.is_visible()).then_some(button)
    })
}

fn scope_hint_button_with_label(views: &Views, needle: &str) -> Option<gtk::Button> {
    widgets(views).into_iter().find_map(|widget| {
        let button = widget.downcast::<gtk::Button>().ok()?;
        if !button.is_visible() {
            return None;
        }
        let mut matches = false;
        walk_widgets(&button.clone().upcast::<gtk::Widget>(), &mut |child| {
            if let Ok(label) = child.clone().downcast::<gtk::Label>() {
                if label.text() == needle {
                    matches = true;
                }
            }
        });
        matches.then_some(button)
    })
}

fn scope_hint_label(root: &gtk::Widget, class_name: &str, needle: &str) -> Option<gtk::Label> {
    let mut found = None;
    walk_widgets(root, &mut |widget| {
        if found.is_some() {
            return;
        }
        if let Ok(label) = widget.clone().downcast::<gtk::Label>() {
            if widget.style_context().has_class(class_name) && label.text().contains(needle) {
                found = Some(label);
            }
        }
    });
    found
}

fn scope_hint_label_visible(label: &gtk::Label) -> bool {
    label.is_visible() && label.allocation().width() > 0 && label.allocation().height() > 0
}

fn start_scope_hint(views: &Rc<Views>, application: &gtk::Application) {
    views.window.present();
    let views = views.clone();
    let application = application.clone();
    gtk::glib::timeout_add_local_once(std::time::Duration::from_millis(250), move || {
        drive_scope_hint(&views, &application, &Rc::new(Cell::new(0)));
    });
}

fn drive_scope_hint(views: &Rc<Views>, application: &gtk::Application, phase: &Rc<Cell<u8>>) {
    let step = phase.get();
    let next = |delay_ms: u64| {
        let views = views.clone();
        let application = application.clone();
        let phase = phase.clone();
        phase.set(step + 1);
        gtk::glib::timeout_add_local_once(std::time::Duration::from_millis(delay_ms), move || {
            drive_scope_hint(&views, &application, &phase);
        });
    };
    match step {
        0 => {
            let hint = crate::composer::PERMISSION_SCOPE_HINT;
            let Some(pill) = scope_hint_button(views, hint) else {
                scope_hint_fail(
                    application,
                    "no visible ◇ permission pill carries the Custom Model scope tooltip",
                );
            };
            println!("scope-hint: permission pill tooltip={:?}", pill.tooltip_text());
            click(&pill.clone().upcast::<gtk::Widget>(), &views.window);
            next(200);
        }
        1 => {
            views.window.size_allocate(&views.window.allocation());
            let Some(popover) = gtk::grab_get_current()
                .and_then(|widget| widget.downcast::<gtk::Popover>().ok())
            else {
                scope_hint_fail(application, "permission menu did not open");
            };
            let hint = crate::composer::PERMISSION_SCOPE_HINT;
            let Some(note) = scope_hint_label(
                &popover.clone().upcast::<gtk::Widget>(),
                "eb-menu-note",
                hint,
            ) else {
                let labels = labels_under(&popover.clone().upcast::<gtk::Widget>());
                scope_hint_fail(
                    application,
                    &format!("permission menu footer missing; labels={labels:?}"),
                );
            };
            if !scope_hint_label_visible(&note) {
                scope_hint_fail(application, "permission menu footer is not on screen");
            }
            println!("scope-hint: permission menu note visible text={:?}", note.text());
            popover.popdown();
            let Some(context) = scope_hint_button(views, "This turn's context") else {
                scope_hint_fail(application, "ⓘ context button missing");
            };
            click(&context.clone().upcast::<gtk::Widget>(), &views.window);
            next(150);
        }
        2 => {
            views.window.size_allocate(&views.window.allocation());
            let Some(popover) = gtk::grab_get_current()
                .and_then(|widget| widget.downcast::<gtk::Popover>().ok())
            else {
                scope_hint_fail(application, "context popover did not open");
            };
            let labels = labels_under(&popover.clone().upcast::<gtk::Widget>());
            let Some(row) = labels
                .iter()
                .find(|text| text.contains("Permissions:") && text.contains("Custom Model tools"))
            else {
                scope_hint_fail(
                    application,
                    &format!("context popover has no permissions scope row; labels={labels:?}"),
                );
            };
            println!("scope-hint: context popover row={row:?}");
            popover.popdown();
            let Some(experts) = scope_hint_button_with_label(
                views,
                "Experts · Skills · Connectors",
            ) else {
                scope_hint_fail(application, "Experts nav row missing");
            };
            click(&experts.clone().upcast::<gtk::Widget>(), &views.window);
            next(250);
        }
        3 => {
            views.window.size_allocate(&views.window.allocation());
            let Some(tab) = scope_hint_button_with_label(views, "Experts") else {
                scope_hint_fail(application, "Experts catalog tab missing");
            };
            click(&tab.clone().upcast::<gtk::Widget>(), &views.window);
            next(200);
        }
        4 => {
            views.window.size_allocate(&views.window.allocation());
            let root = views.unbuilt_root.clone().upcast::<gtk::Widget>();
            let Some(note) = scope_hint_label(
                &root,
                "eb-skill-meta",
                "Expert tiers restrict Custom Model built-in tools only",
            ) else {
                let labels = labels_under(&root);
                scope_hint_fail(
                    application,
                    &format!("Experts panel tier scope note missing; labels={labels:?}"),
                );
            };
            if !scope_hint_label_visible(&note) {
                scope_hint_fail(application, "Experts panel tier scope note is not on screen");
            }
            println!("scope-hint: experts note visible text={:?}", note.text());
            println!("scope-hint: OK");
            application.quit();
        }
        _ => application.quit(),
    }
}

fn start_permission_max(
    views: &Rc<Views>,
    store: &crate::model::Store,
    application: &gtk::Application,
) {
    if std::env::var_os("EB_FAKE_AGENT").is_none()
        || std::env::var_os("EB_FAKE_PERMISSION_ASK").is_none()
    {
        permission_max_fail(
            application,
            "requires EB_FAKE_AGENT=1 and EB_FAKE_PERMISSION_ASK=1 (plus EB_PERMISSION_MAX=1 or EB_ARTIFACT=1)",
        );
    }
    views.window.present();
    let views = views.clone();
    let store = store.clone();
    let application = application.clone();
    let state = Rc::new(RefCell::new(PermissionMaxState {
        phase: 0,
        tick: 0,
        inline_rx: None,
    }));
    gtk::glib::timeout_add_local_once(std::time::Duration::from_millis(250), move || {
        drive_permission_max(views, store, application, state);
    });
}

fn drive_permission_max(
    views: Rc<Views>,
    store: crate::model::Store,
    application: gtk::Application,
    state: Rc<RefCell<PermissionMaxState>>,
) {
    let (phase, tick) = {
        let mut state = state.borrow_mut();
        state.tick += 1;
        (state.phase, state.tick)
    };
    let sidebar = spec::SIDEBAR_WIDTH;
    const HANDLE: i32 = 1;
    'tick: {
    match phase {
        0 => {
            let before_ok = views.detail.root.is_visible()
                && views.stack.is_visible()
                && views.conversation.root.is_visible();
            println!(
                "permission-max: before window={}x{} outer-pos={} detail-visible={} stack-visible={} conv-visible={}",
                views.window.size().0,
                views.window.size().1,
                views.outer.position(),
                views.detail.root.is_visible(),
                views.stack.is_visible(),
                views.conversation.root.is_visible(),
            );
            if !before_ok {
                permission_max_fail(&application, "expected an open panel beside a visible conversation");
            }
            let Some(button) = by_tooltip(&views, "Give the panel the whole window") else {
                permission_max_fail(&application, "maximize button missing");
            };
            click(&button, &views.window);
            permission_max_set(&state, 1);
        }
        1 => {
            let (ok, line) = permission_max_maximised_ok(&views);
            if !ok {
                if tick <= 10 {
                    break 'tick;
                }
                permission_max_fail(
                    &application,
                    &format!("maximised geometry wrong before approval: {line}"),
                );
            }
            let anchor_mapped = views.permission_anchor.is_mapped();
            println!(
                "permission-max: maximised {line} anchor-mapped={anchor_mapped}"
            );
            if !anchor_mapped {
                permission_max_fail(&application, "fallback permission anchor is not mapped while maximised");
            }

            let (tx, rx) = std::sync::mpsc::channel();
            let responder = eb_api::PermissionResponder::new(tx);
            let applied = {
                let mut app = store.borrow_mut();
                app.apply_agent_event(
                    0,
                    eb_api::AgentEvent::PermissionRequested {
                        request: eb_api::PermissionRequest {
                            title: "Inline permission while maximised".to_string(),
                            options: vec![
                                eb_api::PermissionOption {
                                    id: "inline-allow".to_string(),
                                    label: "Allow once".to_string(),
                                    kind: "allow_once".to_string(),
                                },
                                eb_api::PermissionOption {
                                    id: "inline-reject".to_string(),
                                    label: "Reject".to_string(),
                                    kind: "reject_once".to_string(),
                                },
                            ],
                        },
                        responder,
                        scope: eb_api::PermissionScope {
                            tool_class: Some("fs.write".to_string()),
                            path: None,
                        },
                    },
                )
            };
            if !applied {
                permission_max_fail(&application, "could not apply synthetic PermissionRequested event");
            }
            state.borrow_mut().inline_rx = Some(rx);
            views.refresh(&store);
            println!("permission-max: inline permission requested while maximised");
            permission_max_set(&state, 2);
        }
        2 => {
            views.window.size_allocate(&views.window.allocation());
            let Some(card) = by_class(&views, "eb-permission-overlay-card") else {
                if tick <= 15 {
                    break 'tick;
                }
                permission_max_fail(
                    &application,
                    "inline permission card not mounted in the window overlay while maximised",
                );
            };
            let alloc = card.allocation();
            let (x, y) = card
                .translate_coordinates(&views.window, 0, 0)
                .unwrap_or((-9999, -9999));
            let labels = labels_under(&card.clone().upcast::<gtk::Widget>());
            let title_ok = labels.iter().any(|label| label == "Inline permission while maximised");
            let allow = button_with_label_under(&card.clone().upcast::<gtk::Widget>(), "Allow once");
            let button_ok = allow
                .as_ref()
                .is_some_and(|button| button.is_visible() && button.is_mapped() && button.is_sensitive());
            println!(
                "permission-max: inline-card visible={} mapped={} alloc={}x{} at {x},{y} title={title_ok} allow-button={button_ok}",
                card.is_visible(),
                card.is_mapped(),
                alloc.width(),
                alloc.height(),
            );
            if !card.is_visible() || !card.is_mapped() {
                if tick <= 15 {
                    break 'tick;
                }
                permission_max_fail(&application, "inline permission card is not visible/mapped while maximised");
            }
            let window_w = views.window.size().0;
            let window_h = views.window.size().1;
            if alloc.width() < 150 || alloc.height() < 40 {
                permission_max_fail(
                    &application,
                    &format!(
                        "inline permission card is malformed: alloc {}x{}",
                        alloc.width(),
                        alloc.height()
                    ),
                );
            }
            if x < 0
                || y < 0
                || x + alloc.width() > window_w
                || y + alloc.height() > window_h
            {
                permission_max_fail(
                    &application,
                    &format!(
                        "inline permission card is outside the window: at {x},{y} alloc {}x{} window {window_w}x{window_h}",
                        alloc.width(),
                        alloc.height()
                    ),
                );
            }
            if !title_ok {
                permission_max_fail(&application, "inline permission card is missing its title");
            }
            let Some(allow) = allow else {
                permission_max_fail(&application, "inline permission card is missing the Allow once button");
            };
            if !button_ok {
                permission_max_fail(&application, "inline permission Allow once button is not visible/mapped/sensitive");
            }
            click(allow.upcast_ref::<gtk::Widget>(), &views.window);
            println!("permission-max: inline click Allow once");
            permission_max_set(&state, 3);
        }
        3 => {
            let received = {
                let mut state = state.borrow_mut();
                state.inline_rx.as_mut().map(|rx| rx.try_recv())
            };
            match received {
                Some(Ok(decision)) => {
                    if decision != eb_api::PermissionDecision::Selected("inline-allow".to_string()) {
                        permission_max_fail(
                            &application,
                            &format!("inline Allow once delivered wrong decision: {decision:?}"),
                        );
                    }
                    state.borrow_mut().inline_rx = None;
                    println!("permission-max: inline decision={decision:?}");
                }
                Some(Err(std::sync::mpsc::TryRecvError::Empty)) if tick <= 10 => return,
                Some(Err(std::sync::mpsc::TryRecvError::Empty)) => {
                    permission_max_fail(&application, "inline Allow once click did not deliver a decision");
                }
                Some(Err(error)) => {
                    permission_max_fail(&application, &format!("inline decision channel failed: {error:?}"));
                }
                None => {}
            }
            let overlay_present = by_class(&views, "eb-permission-overlay-card").is_some();
            let pending_cleared = store
                .borrow()
                .tasks
                .get(0)
                .is_some_and(|task| task.pending_permission.is_none());
            if overlay_present || !pending_cleared {
                if tick <= 15 {
                    break 'tick;
                }
                permission_max_fail(
                    &application,
                    &format!(
                        "inline permission did not settle after answer: overlay={overlay_present} pending-cleared={pending_cleared}"
                    ),
                );
            }
            println!("permission-max: inline overlay cleared pending-cleared={pending_cleared}");
            views.agent.submit("permission request while maximised".to_string());
            println!("permission-max: fake-agent submitted");
            permission_max_set(&state, 4);
        }
        4 => {
            let popover = gtk::grab_get_current()
                .and_then(|widget| widget.clone().downcast::<gtk::Popover>().ok());
            let Some(popover) = popover else {
                if tick > 120 {
                    permission_max_fail(
                        &application,
                        &format!(
                            "permission popover did not open while maximised (agent-busy={})",
                            views.agent.is_busy()
                        ),
                    );
                }
                break 'tick;
            };
            // A popover is allocated during the window's layout pass; force one
            // just like the click audit does so a stalled frame clock cannot
            // make a healthy popover look 0x0.
            views.window.size_allocate(&views.window.allocation());
            let alloc = popover.allocation();
            if (!popover.is_mapped() || alloc.width() <= 1 || alloc.height() <= 1) && tick <= 20 {
                break 'tick;
            }
            let (x, y) = popover
                .translate_coordinates(&views.window, 0, 0)
                .unwrap_or((-9999, -9999));
            let (window_w, window_h) = views.window.size();
            let (anchor_x, anchor_y) = views
                .permission_anchor
                .translate_coordinates(&views.window, 0, 0)
                .unwrap_or((-9999, -9999));
            let anchor_w = views.permission_anchor.allocation().width();
            let anchor_center = f64::from(anchor_x) + f64::from(anchor_w) / 2.0;
            let popover_center = f64::from(x) + f64::from(alloc.width()) / 2.0;
            let popover_bottom = y + alloc.height();
            let anchored_ok = anchor_x > 0
                && anchor_y > 0
                && (popover_center - anchor_center).abs() <= 8.0
                && (anchor_y - popover_bottom).abs() <= 48;
            let labels = labels_under(&popover.clone().upcast::<gtk::Widget>());
            let title_ok = labels.iter().any(|label| label == "Fake agent wants to write notes.txt");
            let scope_ok = labels
                .iter()
                .any(|label| label.contains("Tool class: fs.write"));
            let allow = button_with_label_under(&popover.clone().upcast::<gtk::Widget>(), "Allow once");
            let button_ok = allow
                .as_ref()
                .is_some_and(|button| button.is_visible() && button.is_mapped() && button.is_sensitive());
            let mut inside = Vec::new();
            walk(&popover.clone().upcast::<gtk::Widget>(), &mut inside);
            let buttons = inside.iter().filter(|widget| widget.is::<gtk::Button>()).count();
            println!(
                "permission-max: popover visible={} mapped={} alloc={}x{} at {x},{y} window={window_w}x{window_h} anchor={anchor_x},{anchor_y} anchored={anchored_ok} buttons={buttons} title={title_ok} scope={scope_ok} allow-button={button_ok}",
                popover.is_visible(),
                popover.is_mapped(),
                alloc.width(),
                alloc.height(),
            );
            if !popover.is_visible() || !popover.is_mapped() {
                permission_max_fail(&application, "permission popover is not visible/mapped while maximised");
            }
            if alloc.width() < 160 || alloc.height() < 60 {
                permission_max_fail(
                    &application,
                    &format!(
                        "permission popover is malformed: alloc {}x{} (expected at least 160x60)",
                        alloc.width(),
                        alloc.height()
                    ),
                );
            }
            if x <= 0 || y <= 0 {
                permission_max_fail(
                    &application,
                    &format!(
                        "permission popover fell back to the malformed corner position: at {x},{y} alloc {}x{}",
                        alloc.width(),
                        alloc.height()
                    ),
                );
            }
            if x < 0
                || y < 0
                || x + alloc.width() > window_w
                || y + alloc.height() > window_h
            {
                permission_max_fail(
                    &application,
                    &format!(
                        "permission popover is outside the window: at {x},{y} alloc {}x{} window {window_w}x{window_h}",
                        alloc.width(),
                        alloc.height()
                    ),
                );
            }
            if !anchored_ok {
                permission_max_fail(
                    &application,
                    &format!(
                        "permission popover is not anchored to the mapped fallback anchor: popover at {x},{y} alloc {}x{} bottom {popover_bottom}, anchor at {anchor_x},{anchor_y} center {anchor_center}",
                        alloc.width(),
                        alloc.height()
                    ),
                );
            }
            if !title_ok || !scope_ok {
                permission_max_fail(
                    &application,
                    &format!("permission popover content missing: title={title_ok} scope={scope_ok} labels={labels:?}"),
                );
            }
            let Some(allow) = allow else {
                permission_max_fail(&application, "permission popover is missing the Allow once button");
            };
            if !button_ok {
                permission_max_fail(&application, "permission popover Allow once button is not visible/mapped/sensitive");
            }
            click(allow.upcast_ref::<gtk::Widget>(), &views.window);
            println!("permission-max: popover click Allow once");
            permission_max_set(&state, 5);
        }
        5 => {
            if views.agent.is_busy() {
                if tick <= 120 {
                    break 'tick;
                }
                permission_max_fail(&application, "fake agent did not finish after the maximised popover answer");
            }
            if gtk::grab_get_current().is_some() {
                permission_max_fail(&application, "popover grab remained after the maximised popover answer");
            }
            let agent = {
                let app = store.borrow();
                app.tasks.get(0).and_then(|task| {
                    task.turns.iter().rev().find_map(|turn| match turn {
                        crate::model::Turn::Agent {
                            blocks,
                            streaming,
                            status,
                            ..
                        } => {
                            let text = blocks
                                .iter()
                                .filter_map(|block| match block {
                                    crate::model::Block::Text(text) => Some(text.as_str()),
                                    _ => None,
                                })
                                .collect::<Vec<_>>()
                                .join("\n");
                            Some((text, *streaming, status.clone()))
                        }
                        crate::model::Turn::User { .. } => None,
                    })
                })
            };
            let Some((text, streaming, status)) = agent else {
                permission_max_fail(&application, "fake-agent turn missing after finished");
            };
            if streaming || !text.contains("Fake stream finished.") || status.is_some() {
                permission_max_fail(
                    &application,
                    &format!(
                        "fake agent did not finish cleanly after approval: streaming={streaming} status={status:?} text={text:?}"
                    ),
                );
            }
            let (ok, line) = permission_max_maximised_ok(&views);
            println!("permission-max: fake-agent finished still-maximised={ok} {line}");
            if !ok {
                permission_max_fail(
                    &application,
                    &format!("maximised layout drifted while approval was open: {line}"),
                );
            }
            let Some(button) = by_tooltip(&views, "Give the panel the whole window") else {
                permission_max_fail(&application, "restore button missing after approval");
            };
            click(&button, &views.window);
            println!("permission-max: click restore");
            permission_max_set(&state, 6);
        }
        _ => {
            views.window.size_allocate(&views.window.allocation());
            let window_w = views.window.size().0;
            let window_h = views.window.size().1;
            let outer_pos = views.outer.position();
            let detail_w = views.detail.root.allocation().width();
            let messages_w = views.conversation.messages.allocation().width();
            let detail_visible = views.detail.root.is_visible();
            let stack_visible = views.stack.is_visible();
            let conv_visible = views.conversation.root.is_visible();
            let overlay_present = by_class(&views, "eb-permission-overlay-card").is_some();
            let ok = detail_visible
                && stack_visible
                && conv_visible
                && outer_pos > sidebar
                && detail_w == window_w - outer_pos - HANDLE
                && messages_w > 1
                && !overlay_present;
            if !ok && tick <= 20 {
                break 'tick;
            }
            println!(
                "permission-max: restored window={window_w}x{window_h} outer-pos={outer_pos} detail={detail_w}x{} messages={messages_w} stack-visible={stack_visible} conv-visible={conv_visible} overlay={overlay_present}",
                views.detail.root.allocation().height(),
            );
            if !ok {
                permission_max_fail(
                    &application,
                    &format!(
                        "layout did not restore cleanly after approval: outer-pos={outer_pos} detail={detail_w} messages={messages_w} stack-visible={stack_visible} conv-visible={conv_visible} overlay={overlay_present}"
                    ),
                );
            }
            println!("permission-max: OK");
            permission_max_set(&state, 255);
            application.quit();
            break 'tick;
        }
    }
    }
    if state.borrow().phase != 255 {
        gtk::glib::timeout_add_local_once(std::time::Duration::from_millis(100), move || {
            drive_permission_max(views, store, application, state);
        });
    }
}

fn start_click_audit(views: &Rc<Views>, application: &gtk::Application) {
    let steps: Vec<Step> = build_steps();
    println!("click: --- audit ({} steps) ---", steps.len());
    if click_assert_requested() && steps.len() != 33 {
        eprintln!(
            "click: ASSERT FAILED: expected 33 steps, the audit now has {}",
            steps.len()
        );
        CLICK_FAILURES.fetch_add(1, Ordering::SeqCst);
    }
    // A user's window is active; a bare `cargo run` has nothing to activate it,
    // and several GTK paths behave differently for an inactive window, so ask
    // for activation explicitly before judging what does not respond.
    views.window.present();
    if let Some(window) = views.window.window() {
        window.focus(gtk::gdk::ffi::GDK_CURRENT_TIME as u32);
    }
    println!(
        "click: at rest: {} window active={} mapped={}",
        popover_state(views),
        views.window.is_active(),
        views.window.is_mapped(),
    );
    let views = views.clone();
    let application = application.clone();
    gtk::glib::idle_add_local_once(move || {
        println!(
            "click: after present(): window active={}",
            views.window.is_active()
        );
        drive(views, Rc::new(steps), Rc::new(Cell::new(0)), application);
    });
}

/// Steps whose click target the shell may rebuild underneath them, so a missing
/// observation is retried rather than counted. "regenerate answer" resubmits a
/// turn whose attempt fails asynchronously; when that failure lands the shell
/// rebuilds the transcript, destroying the button the next step clicked
/// together with the popover it opened. A user would click again; only the last
/// attempt decides.
const RETRYABLE_CLICKS: &[&str] = &["rate answer"];

/// Attempts spent on the step in flight, reset when the audit advances.
static CLICK_RETRIES: AtomicUsize = AtomicUsize::new(0);
const CLICK_RETRY_LIMIT: usize = 3;

fn drive(
    views: Rc<Views>,
    steps: Rc<Vec<Step>>,
    index: Rc<Cell<usize>>,
    application: gtk::Application,
) {
    let position = index.get();
    if position >= steps.len() {
        println!("click: --- end ---");
        let failures = CLICK_FAILURES.load(Ordering::SeqCst);
        if click_assert_requested() {
            if failures == 0 {
                println!("click: assertions passed ({} steps)", steps.len());
            } else {
                eprintln!("click: {failures} assertion(s) failed");
                application.quit();
                std::process::exit(1);
            }
        }
        application.quit();
        return;
    }
    let step = &steps[position];
    let (label, activate, observe) = (
        step.label.clone(),
        step.activate.clone(),
        step.observe.clone(),
    );
    activate(&views);

    let views = views.clone();
    let steps = steps.clone();
    let index = index.clone();
    let application = application.clone();
    gtk::glib::idle_add_local_once(move || {
        let observed = observe(&views);
        println!("click: {label:<34} {observed}");
        let spent = CLICK_RETRIES.load(Ordering::SeqCst);
        if spent < CLICK_RETRY_LIMIT
            && click_assert_requested()
            && RETRYABLE_CLICKS.contains(&label.as_str())
            && !expected_click(&label).is_empty()
            && !missing_click_observation(&label, &observed).is_empty()
        {
            CLICK_RETRIES.store(spent + 1, Ordering::SeqCst);
            println!(
                "click:   retrying {label} ({}/{CLICK_RETRY_LIMIT}): the UI was rebuilt under the click",
                spent + 1
            );
            drive(views, steps, index, application);
            return;
        }
        CLICK_RETRIES.store(0, Ordering::SeqCst);
        assert_click_observation(&label, &observed);
        index.set(position + 1);
        drive(views, steps, index, application);
    });
}

fn observe_route(views: &Views) -> String {
    format!(
        "route={}",
        views
            .stack
            .visible_child_name()
            .map(|name| name.to_string())
            .unwrap_or_else(|| "<none>".into())
    )
}

fn observe_text(views: &Views) -> String {
    let text = text_of(&views.welcome_composer.view);
    format!("composer={text:?}")
}

fn observe_sidebar(views: &Views) -> String {
    // The reveal button's glyph is the check that `hide_from_show_all` worked:
    // a `no_show_all` button whose glyph was never shown renders as an empty
    // square, which is exactly what "partially broken UI" looks like.
    let glyph = views
        .welcome
        .reveal
        .child()
        .and_then(|child| child.downcast::<gtk::Label>().ok())
        .map(|label| {
            format!(
                "glyph {:?} visible={}",
                label.text().to_string(),
                label.is_visible()
            )
        })
        .unwrap_or_else(|| "no glyph child".into());
    format!(
        "sidebar visible={} reveal visible={} ({glyph})",
        views.sidebar.root.is_visible(),
        views.welcome.reveal.is_visible()
    )
}

fn observe_popover(views: &Views) -> String {
    popover_state(views)
}

/// What the dropdowns are doing.
///
/// A `GtkPopover` is not a separate toplevel window — GTK parents it to the
/// window of the widget it is anchored to and draws it there — so the widget
/// walk cannot see one either (it is only added to the tree when it pops up).
/// The input grab and the popover's own state are what can be observed.
fn popover_state(views: &Views) -> String {
    // Two fields of this line move with the environment, not with the code:
    // the toplevel *count* — macOS pre-creates a hidden GtkTooltipWindow in
    // some sessions and not others — and the popover's *absolute* position,
    // which includes the window origin the window server chooses. Compare
    // steps and notice copy across runs; do not diff this line byte for byte.
    //
    // A popover is allocated by the window's own layout pass, which the stalled
    // frame clock of a headless run never delivers — the same reason the
    // screenshot path re-runs allocation before drawing. Do that first, so the
    // size below is the size a real frame would give it.
    views.window.size_allocate(&views.window.allocation());

    let toplevels = gtk::Window::list_toplevels();
    let visible = toplevels
        .iter()
        .filter(|window| window.is_visible())
        .count();
    // A hidden toplevel is exactly the kind of thing that only shows up as a
    // count otherwise; name every window so the audit line explains itself.
    let names = toplevels
        .iter()
        .map(|window| {
            format!(
                "{}{}",
                window.type_().name(),
                if window.is_visible() { "" } else { "(hidden)" }
            )
        })
        .collect::<Vec<_>>()
        .join(",");
    let state = match gtk::grab_get_current() {
        Some(widget) => match widget.clone().downcast::<gtk::Popover>() {
            Ok(popover) => {
                let position = popover
                    .translate_coordinates(&views.window, 0, 0)
                    .map(|(x, y)| format!("at {x},{y}"))
                    .unwrap_or_else(|| "at ?".into());
                let mut inside = Vec::new();
                walk(&popover.clone().upcast::<gtk::Widget>(), &mut inside);
                let label = inside
                    .iter()
                    .filter(|child| child.style_context().has_class("eb-missing-label"))
                    .filter_map(|child| child.clone().downcast::<gtk::Label>().ok())
                    .map(|label| label.text().to_string())
                    .next();
                let body = match label {
                    Some(text) => format!("notice={text:?}"),
                    None => {
                        let rows = inside
                            .iter()
                            .filter(|child| child.style_context().has_class("eb-menu-item"))
                            .collect::<Vec<_>>();
                        let shown = rows.iter().filter(|child| child.is_visible()).count();
                        format!("{shown} of {} menu rows visible", rows.len())
                    }
                };
                format!(
                    "menu open: visible={} mapped={} alloc={}x{} {position}, {body}",
                    popover.is_visible(),
                    popover.is_mapped(),
                    popover.allocation().width(),
                    popover.allocation().height(),
                )
            }
            Err(_) => format!("grab held by {}", widget.type_().name()),
        },
        None => "no menu open, no grab".to_string(),
    };
    format!("toplevels={visible}/{} [{names}]; {state}", toplevels.len())
}

/// Which of the segmented control's two items carries the "selected" class.
fn observe_segment(views: &Views) -> String {
    let marked: Vec<usize> = widgets(views)
        .into_iter()
        .filter(|widget| widget.style_context().has_class("eb-segment"))
        .enumerate()
        .filter(|(_, widget)| widget.style_context().has_class("eb-segment-active"))
        .map(|(index, _)| index)
        .collect();
    format!("active segments: {marked:?}")
}

/// One detail-panel observation line.
///
/// `host_webview` is set only when the process default is the web view and
/// neither the code scroller nor the file label is on screen. The native
/// editor's `file=` and `code scroll` needles do not apply to that line.
/// A file label that is still there keeps the native line, so the artifact
/// audit (which paints `GtkTextView`) does not lose `file=`.
fn detail_observation(
    visible: bool,
    position: i32,
    tabs: usize,
    file: Option<&str>,
    code: Option<&str>,
    host_webview: bool,
) -> String {
    if host_webview && file.is_none() && code.is_none() {
        return format!(
            "detail visible={visible} maximised-pos={position} tabs={tabs} host=webview"
        );
    }
    let file = file.unwrap_or("");
    let code = code.unwrap_or("no code view");
    format!("detail visible={visible} maximised-pos={position} tabs={tabs} file={file:?} ({code})")
}

/// `file=` and `code scroll` describe the native editor. They are skipped when
/// the observation says the web host is showing and those widgets are absent.
fn native_editor_needle_applies(observed: &str, needle: &str) -> bool {
    if observed.contains("host=webview")
        && (needle.starts_with("file=") || needle.contains("code scroll"))
    {
        return false;
    }
    true
}

fn observe_detail(views: &Views) -> String {
    // The code view is a non-wrapping `GtkTextView` inside a scroller whose
    // natural width is deliberately not propagated, so the only way to tell
    // "scrolls sideways" from "clips" is the horizontal adjustment: `upper`
    // above `page_size` means there is content off to the right to scroll to.
    let code = widgets(views)
        .into_iter()
        .find(|widget| widget.style_context().has_class("eb-code-scroll"))
        .and_then(|widget| widget.downcast::<gtk::ScrolledWindow>().ok())
        .map(|scroll| {
            let horizontal = scroll.hadjustment();
            format!(
                "code scroll {:.0} of {:.0} wide",
                horizontal.page_size(),
                horizontal.upper()
            )
        });
    // The toolbar's file label names the tab whose contents are on screen.
    let file = widgets(views)
        .into_iter()
        .find(|widget| widget.style_context().has_class("eb-detail-file"))
        .and_then(|widget| {
            widget
                .downcast::<gtk::Label>()
                .ok()
                .map(|label| label.text().to_string())
        });
    let host_webview =
        crate::shell::preview_defaults_to_webview() && code.is_none() && file.is_none();
    detail_observation(
        views.detail.root.is_visible(),
        views.outer.position(),
        widgets(views)
            .into_iter()
            .filter(|widget| widget.style_context().has_class("eb-tab"))
            .count(),
        file.as_deref(),
        code.as_deref(),
        host_webview,
    )
}

/// The visibility chain from a task row up to the window.
///
/// `is_visible` is true only when every ancestor is visible too, so a row that
/// reports invisible has to say *where* the chain stops.
fn task_row_state(views: &Views) -> String {
    let rows: Vec<String> = widgets(views)
        .into_iter()
        .filter(|widget| {
            widget.style_context().has_class("eb-task")
                && !widget.style_context().has_class("eb-task-new")
        })
        .map(|widget| {
            let mut chain = Vec::new();
            let mut node = Some(widget);
            while let Some(current) = node {
                chain.push(format!(
                    "{}:{}",
                    current.type_().name(),
                    if current.is_visible() {
                        "shown"
                    } else {
                        "hidden"
                    }
                ));
                node = current.parent();
            }
            chain.join(" < ")
        })
        .collect();
    if rows.is_empty() {
        "no task row at all".into()
    } else {
        rows.join(" | ")
    }
}

fn build_steps() -> Vec<Step> {
    let mut steps: Vec<Step> = Vec::new();

    // ---- landing page -----------------------------------------------------
    steps.push(Step {
        label: "chip[0]".into(),
        activate: Rc::new(|views| {
            if let Some(chip) = nth_class(views, "eb-chip", 0) {
                click(&chip, &views.window);
            }
        }),
        observe: Rc::new(observe_text),
    });
    steps.push(Step {
        label: "segmented 'Code'".into(),
        activate: Rc::new(|views| {
            if let Some(button) = nth_class(views, "eb-segment", 1) {
                click(&button, &views.window);
            }
        }),
        observe: Rc::new(observe_segment),
    });
    steps.push(Step {
        label: "nav[1] (Experts)".into(),
        activate: Rc::new(|views| {
            if let Some(row) = nth_class(views, "eb-nav", 1) {
                click(&row, &views.window);
            }
        }),
        observe: Rc::new(observe_route),
    });
    steps.push(Step {
        label: "nav[0] (New Task)".into(),
        activate: Rc::new(|views| {
            if let Some(row) = nth_class(views, "eb-nav", 0) {
                click(&row, &views.window);
            }
        }),
        observe: Rc::new(observe_route),
    });
    steps.push(Step {
        label: "sidebar collapse".into(),
        activate: Rc::new(|views| {
            if let Some(button) = by_tooltip(views, "Hide sidebar") {
                click(&button, &views.window);
            }
        }),
        observe: Rc::new(observe_sidebar),
    });
    steps.push(Step {
        label: "sidebar reveal".into(),
        activate: Rc::new(|views| {
            if let Some(button) = by_tooltip(views, "Show sidebar") {
                click(&button, &views.window);
            }
        }),
        observe: Rc::new(observe_sidebar),
    });
    steps.push(Step {
        label: "sidebar search".into(),
        activate: Rc::new(|views| {
            if let Some(button) = by_tooltip(views, "Search") {
                click(&button, &views.window);
            }
        }),
        observe: Rc::new(observe_popover),
    });
    steps.push(Step {
        label: "sidebar mini programs".into(),
        activate: Rc::new(|views| {
            if let Some(button) = by_tooltip(views, "Mini programs") {
                click(&button, &views.window);
            }
        }),
        observe: Rc::new(observe_popover),
    });
    steps.push(Step {
        label: "sidebar filter menu".into(),
        activate: Rc::new(|views| {
            if let Some(button) = by_tooltip(views, "Filter tasks") {
                click(&button, &views.window);
                if let Some(path) = std::env::var_os("EB_FILTER_SHOT") {
                    snapshot(views, &path.to_string_lossy());
                }
            }
        }),
        observe: Rc::new(observe_popover),
    });
    steps.push(Step {
        label: "composer '+' menu".into(),
        activate: Rc::new(|views| {
            if let Some(button) = by_tooltip(views, "Add context") {
                click(&button, &views.window);
            }
        }),
        observe: Rc::new(observe_popover),
    });
    steps.push(Step {
        label: "model selector menu".into(),
        activate: Rc::new(|views| {
            if let Some(button) = by_tooltip(views, "Choose model") {
                click(&button, &views.window);
                if let Some(path) = std::env::var_os("EB_MENU_SHOT") {
                    snapshot(views, &path.to_string_lossy());
                }
            }
        }),
        observe: Rc::new(observe_popover),
    });

    // ---- into a task ------------------------------------------------------
    // Chip[0] left text in the composer, so Return now submits it and the
    // conversation route is reached the same way a user reaches it. Focus is
    // faked first, because a user can only press Return at all with the window
    // active and the editor focused.
    steps.push(Step {
        label: "Enter (submit via chip text)".into(),
        activate: Rc::new(|views| {
            focus_editor(&views.welcome_composer.view);
            send_return(&views.welcome_composer.view, &views.window);
        }),
        observe: Rc::new(|views| {
            format!(
                "{} composer={:?}",
                observe_route(views),
                text_of(&views.welcome_composer.view)
            )
        }),
    });
    steps.push(Step {
        label: "chat search".into(),
        activate: Rc::new(|views| {
            if let Some(button) = by_tooltip(views, "Search in conversation ⌘F") {
                click(&button, &views.window);
                if let Some(path) = std::env::var_os("EB_SEARCH_SHOT") {
                    snapshot(views, &path.to_string_lossy());
                }
            }
        }),
        observe: Rc::new(|views| {
            format!(
                "search bar visible={:?}",
                views.conversation.search_bar.get_visible()
            )
        }),
    });
    steps.push(Step {
        label: "chat search close".into(),
        activate: Rc::new(|views| {
            if let Some(button) = by_tooltip(views, "Close search") {
                click(&button, &views.window);
            }
        }),
        observe: Rc::new(|views| {
            format!(
                "search bar visible={:?}",
                views.conversation.search_bar.get_visible()
            )
        }),
    });
    steps.push(Step {
        label: "chat share".into(),
        activate: Rc::new(|views| {
            if let Some(button) = by_tooltip(views, "Share") {
                click(&button, &views.window);
            }
        }),
        observe: Rc::new(observe_popover),
    });

    // ---- the seeded two-file task (EB_ARTIFACT) ---------------------------
    // The chat steps below run on the seeded task, where the tab strip shows
    // two files; the Enter-submitted task before them keeps the single-tab
    // expectations for search and share.
    steps.push(Step {
        label: "task row (artifact seed)".into(),
        activate: Rc::new(|views| {
            if let Some(row) = by_class(views, "eb-task") {
                click(&row, &views.window);
            }
        }),
        observe: Rc::new(observe_detail),
    });
    // The card row under the settled answer: the first card is the first
    // written file, and clicking it re-selects that tab in the open panel.
    steps.push(Step {
        label: "artifact card".into(),
        activate: Rc::new(|views| {
            if let Some(card) = by_class(views, "eb-artifact-card") {
                click(&card, &views.window);
            }
        }),
        observe: Rc::new(|views| {
            let cards = widgets(views)
                .into_iter()
                .filter(|widget| widget.style_context().has_class("eb-artifact-card"))
                .count();
            format!("{} cards={cards}", observe_detail(views))
        }),
    });
    steps.push(Step {
        label: "artifact expand".into(),
        activate: Rc::new(|views| {
            if let Some(button) = by_tooltip(views, "Give the panel the whole window") {
                click(&button, &views.window);
            }
        }),
        observe: Rc::new(observe_detail),
    });
    steps.push(Step {
        label: "artifact expand (back)".into(),
        activate: Rc::new(|views| {
            if let Some(button) = by_tooltip(views, "Give the panel the whole window") {
                click(&button, &views.window);
            }
        }),
        observe: Rc::new(observe_detail),
    });
    steps.push(Step {
        label: "artifact tab".into(),
        activate: Rc::new(|views| {
            if let Some(tab) = by_class(views, "eb-tab") {
                click(&tab, &views.window);
            }
        }),
        observe: Rc::new(observe_detail),
    });
    steps.push(Step {
        label: "artifact new tab".into(),
        activate: Rc::new(|views| {
            // The tab step's select rebuild ran on idle, so by now the panel
            // shows the *other* file — capture that switched state.
            if let Some(path) = std::env::var_os("EB_TAB_SHOT") {
                snapshot(views, &path.to_string_lossy());
            }
            if let Some(button) = by_tooltip(views, "New tab") {
                click(&button, &views.window);
            }
        }),
        observe: Rc::new(observe_popover),
    });
    steps.push(Step {
        label: "artifact tab close (x)".into(),
        activate: Rc::new(|views| {
            if let Some(button) = by_tooltip(views, "Close artifact") {
                click(&button, &views.window);
            }
        }),
        observe: Rc::new(observe_detail),
    });
    steps.push(Step {
        label: "artifact panel close (header)".into(),
        activate: Rc::new(|views| {
            if let Some(button) = by_tooltip(views, "Hide artifact panel") {
                click(&button, &views.window);
            }
        }),
        observe: Rc::new(observe_detail),
    });
    steps.push(Step {
        label: "task row (reopens panel)".into(),
        activate: Rc::new(|views| {
            if let Some(button) = by_class(views, "eb-task") {
                click(&button, &views.window);
            }
        }),
        observe: Rc::new(|views| format!("{} {}", observe_route(views), observe_detail(views))),
    });
    // The always-present topbar toggle: closes the panel the row above just
    // reopened (seeded); on the unseeded one-file-less task it is a no-op.
    steps.push(Step {
        label: "panel toggle (close)".into(),
        activate: Rc::new(|views| {
            let tooltip = if views.conversation.artifact_button.tooltip_text()
                == Some("Close right panel ⇧⌘B".into())
            {
                "Close right panel ⇧⌘B"
            } else {
                "Open right panel ⇧⌘B"
            };
            if let Some(button) = by_tooltip(views, tooltip) {
                click(&button, &views.window);
            }
        }),
        observe: Rc::new(observe_detail),
    });
    steps.push(Step {
        label: "copy message".into(),
        activate: Rc::new(|views| {
            if let Some(button) = by_tooltip(views, "Copy message") {
                click(&button, &views.window);
            }
        }),
        observe: Rc::new(|views| {
            let tooltips: Vec<String> = widgets(views)
                .into_iter()
                .filter(|widget| widget.style_context().has_class("eb-icon-mini"))
                .filter_map(|widget| widget.tooltip_text().map(|text| text.to_string()))
                .collect();
            format!("mini-button tooltips: {tooltips:?}")
        }),
    });
    steps.push(Step {
        label: "edit message".into(),
        activate: Rc::new(|views| {
            if let Some(button) = by_tooltip(views, "Edit and resend") {
                click(&button, &views.window);
            }
        }),
        observe: Rc::new(|views| format!("chat composer={:?}", text_of(&views.chat_composer.view))),
    });
    steps.push(Step {
        label: "regenerate answer".into(),
        activate: Rc::new(|views| {
            if let Some(button) = by_tooltip(views, "Regenerate answer") {
                click(&button, &views.window);
            }
        }),
        observe: Rc::new(|views| {
            let bubbles = widgets(views)
                .into_iter()
                .filter(|widget| widget.style_context().has_class("eb-bubble"))
                .count();
            format!("{} user bubbles resent", bubbles)
        }),
    });
    steps.push(Step {
        label: "rate answer".into(),
        activate: Rc::new(|views| {
            if let Some(button) = by_tooltip(views, "Good answer") {
                click(&button, &views.window);
            }
        }),
        observe: Rc::new(observe_popover),
    });
    steps.push(Step {
        label: "section label (Workspaces)".into(),
        activate: Rc::new(|views| {
            println!("click:   before: {}", task_row_state(views));
            if let Some(button) = nth_class(views, "eb-section-label", 1) {
                click(&button, &views.window);
            }
        }),
        observe: Rc::new(task_row_state),
    });
    steps.push(Step {
        label: "section label (Workspaces expand again)".into(),
        activate: Rc::new(|views| {
            if let Some(button) = nth_class(views, "eb-section-label", 1) {
                click(&button, &views.window);
            }
        }),
        observe: Rc::new(task_row_state),
    });
    steps.push(Step {
        label: "user row menu".into(),
        activate: Rc::new(|views| {
            if let Some(button) = by_class(views, "eb-user") {
                click(&button, &views.window);
            }
        }),
        observe: Rc::new(observe_popover),
    });
    steps.push(Step {
        label: "send button (empty input)".into(),
        activate: Rc::new(|views| {
            if let Some(button) = by_class(views, "eb-send") {
                click(&button, &views.window);
            }
        }),
        observe: Rc::new(observe_route),
    });

    steps
}

// ------------------------------------ a plugin that arrives while the host runs
//
// `EB_PLUGIN_MOUNT=<plugin dir>` is the Step 2 gate. The host starts without that
// plugin installed, the harness copies it in mid-run, and one 重新扫描 click must
// produce the sidebar row, the stack child, and a live workbench route — with no
// restart. 卸载 then takes the surfaces away, and the rescan afterwards must
// return the row to the index it held before: rows are appended and hidden rather
// than removed, which is what keeps every other row's click landing where it did.
// The installed copy is deleted at the end so the run leaves no plugin behind.
// Steps 4 and 5 slide the chat drawer in and out through the pane's own state and
// compare the widths the pane was actually given, because an uncapped drawer
// squeezes the plugin to a strip while the route, the surface and the process
// count all stay green.
// Screenshots go to `EB_PLUGIN_SHOTS`, or the temp dir when that is unset.

/// What the mount leg carries between steps: where the plugin came from, where it
/// was installed, and the nav index its row first took.
#[derive(Default)]
struct MountState {
    src: std::path::PathBuf,
    id: RefCell<Option<String>>,
    install: RefCell<Option<std::path::PathBuf>>,
    index: RefCell<Option<usize>>,
}

/// What a step promises the shell has done, so each observation line is also the
/// assertion for it.
#[derive(Clone, Copy, PartialEq, Eq)]
enum MountExpect {
    OnDiskOnly,
    Mounted,
    Workbench,
    DrawerOn,
    DrawerOff,
    Unmounted,
    Remounted,
    DiskClear,
}

fn start_mount_flow(
    views: &Rc<Views>,
    application: &gtk::Application,
    src: std::path::PathBuf,
) {
    views.window.present();
    let state = Rc::new(MountState {
        src,
        ..Default::default()
    });
    let flow = |label: &'static str,
                settle: u64,
                act: Rc<dyn Fn(&Views)>,
                expect: MountExpect|
     -> PluginFlow {
        let observed = state.clone();
        PluginFlow {
            label,
            settle,
            act,
            observe: Rc::new(move |views| observe_mount(views, &observed, expect)),
        }
    };
    let open_page: Rc<dyn Fn(&Views)> = Rc::new(|_| {
        if open_plugin_settings().is_none() {
            eprintln!("mount: could not open Settings → Plugins");
        }
    });
    let install: Rc<dyn Fn(&Views)> = {
        let state = state.clone();
        Rc::new(move |_| match mount_install(&state) {
            Ok(path) => *state.install.borrow_mut() = Some(path),
            Err(error) => eprintln!("mount: install failed: {error}"),
        })
    };
    let rescan: Rc<dyn Fn(&Views)> = Rc::new(|views| {
        if let Some(button) = button(views, "重新扫描") {
            click_owning(&button);
        } else {
            eprintln!("mount: no 重新扫描 button on the page");
        }
    });
    let open_workbench: Rc<dyn Fn(&Views)> = Rc::new(|views| {
        if let Some((row, _)) = plugin_nav_button(views) {
            click(&row.upcast(), &views.window);
        } else {
            eprintln!("mount: no plugin row to open");
        }
    });
    let uninstall: Rc<dyn Fn(&Views)> = Rc::new(|views| {
        if let Some(button) = button(views, "卸载") {
            click_owning(&button);
        } else {
            eprintln!("mount: no 卸载 button on the page");
        }
    });
    let cleanup: Rc<dyn Fn(&Views)> = {
        let state = state.clone();
        Rc::new(move |_| mount_cleanup(&state))
    };
    let drawer_on: Rc<dyn Fn(&Views)> = Rc::new(|views| views.set_chat_drawer(true));
    let drawer_off: Rc<dyn Fn(&Views)> = Rc::new(|views| views.set_chat_drawer(false));
    let steps: Vec<PluginFlow> = vec![
        flow("0-clean", 300, open_page, MountExpect::OnDiskOnly),
        flow("1-install", 600, install, MountExpect::OnDiskOnly),
        flow("2-rescan", 900, rescan.clone(), MountExpect::Mounted),
        flow("3-workbench", 2500, open_workbench, MountExpect::Workbench),
        flow("4-drawer-on", 1200, drawer_on, MountExpect::DrawerOn),
        flow("5-drawer-off", 1200, drawer_off, MountExpect::DrawerOff),
        flow("6-unload", 900, uninstall, MountExpect::Unmounted),
        flow("7-rescan-back", 900, rescan, MountExpect::Remounted),
        flow("8-cleanup", 400, cleanup, MountExpect::DiskClear),
    ];
    drive_plugin_flow(
        views.clone(),
        Rc::new(steps),
        Rc::new(Cell::new(0)),
        application.clone(),
        mount_shot_dir(),
    );
}

/// Where the mount leg writes its screenshots.
fn mount_shot_dir() -> std::path::PathBuf {
    let dir = std::env::var_os("EB_PLUGIN_SHOTS")
        .map(std::path::PathBuf::from)
        .unwrap_or_else(|| std::env::temp_dir().join("eb-plugin-mount"));
    let _ = std::fs::create_dir_all(&dir);
    dir
}

/// The plugin id from a manifest, which is what every shell surface is keyed on.
fn mount_plugin_id(src: &std::path::Path) -> Option<String> {
    let text = std::fs::read_to_string(src.join("plugin.json")).ok()?;
    serde_json::from_str::<serde_json::Value>(&text)
        .ok()?
        .get("id")?
        .as_str()
        .map(str::to_string)
}

/// The directory a plugin must land in to be discovered: the user's plugin root, or
/// `EB_PLUGIN_TARGET` when the caller aims the leg at a scratch root instead.
fn mount_target_root() -> std::path::PathBuf {
    if let Some(dir) = std::env::var_os("EB_PLUGIN_TARGET") {
        return std::path::PathBuf::from(dir);
    }
    std::path::PathBuf::from(std::env::var_os("HOME").unwrap_or_default())
        .join(".evobuddy")
        .join("plugins")
}

/// Install the plugin the way an install script would — copy the tree, then make
/// the backend executable — and report the path it created so cleanup removes
/// exactly that.
fn mount_install(state: &MountState) -> Result<std::path::PathBuf, String> {
    let id = mount_plugin_id(&state.src).ok_or_else(|| {
        format!("no id readable in {:?}", state.src.join("plugin.json"))
    })?;
    *state.id.borrow_mut() = Some(id.clone());
    let root = mount_target_root();
    std::fs::create_dir_all(&root).map_err(|error| format!("mkdir {root:?}: {error}"))?;
    let target = root.join(&id);
    if target.exists() {
        return Err(format!("{target:?} is already installed; this leg needs it absent"));
    }
    copy_tree(&state.src, &target)?;
    if let Ok(entries) = std::fs::read_dir(target.join("bin")) {
        for entry in entries.flatten() {
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                let _ = std::fs::set_permissions(entry.path(), std::fs::Permissions::from_mode(0o755));
            }
        }
    }
    Ok(target)
}

/// A recursive copy: the harness is the only caller that installs a directory at
/// runtime, so it lives beside the leg that needs it.
fn copy_tree(from: &std::path::Path, to: &std::path::Path) -> Result<(), String> {
    let meta = std::fs::symlink_metadata(from).map_err(|error| format!("stat {from:?}: {error}"))?;
    if meta.file_type().is_symlink() {
        #[cfg(unix)]
        {
            let link = std::fs::read_link(from).map_err(|error| format!("readlink {from:?}: {error}"))?;
            std::os::unix::fs::symlink(&link, to)
                .map_err(|error| format!("symlink {to:?}: {error}"))?;
        }
        return Ok(());
    }
    if meta.is_dir() {
        std::fs::create_dir_all(to).map_err(|error| format!("mkdir {to:?}: {error}"))?;
        for entry in std::fs::read_dir(from).map_err(|error| format!("ls {from:?}: {error}"))? {
            let entry = entry.map_err(|error| format!("ls {from:?}: {error}"))?;
            copy_tree(&entry.path(), &to.join(entry.file_name()))?;
        }
        return Ok(());
    }
    std::fs::copy(from, to).map_err(|error| format!("copy {from:?}: {error}"))?;
    Ok(())
}

/// A mount-leg failure. Reported through the same counter as the nine-step flow, so
/// `EB_ASSERT=1` turns it into an exit status rather than a line of output.
fn mount_fail(message: &str) {
    eprintln!("mount: ASSERT {message}");
    PLUGIN_FAILURES.fetch_add(1, Ordering::SeqCst);
}

/// Fetch the document a workbench pane loads, from the plugin web server, the way
/// the WebView fetches it. A pane can mount and look right while its capability URL
/// 404s, because the URL is derived per plugin (§3), so this is the only leg that
/// notices. Returns `(status, body)`; `Err` is the failure reason.
///
/// Harness-only by construction: this is a private helper of `selftest`, and the
/// blocking connect with its 5s read timeout is priced for a leg that runs when
/// `EB_PLUGIN_MOUNT` is set. Nothing outside the assertion legs may reach it, and a
/// production page read must go through the async bridge instead of a UI thread.
fn fetch_workbench_page(plugin_id: &str) -> Result<(u16, String), String> {
    let url = crate::plugin_web_server::workbench_url(plugin_id).ok_or("no workbench URL")?;
    let (authority, path) = url
        .strip_prefix("http://")
        .and_then(|rest| rest.split_once('/'))
        .ok_or("URL has no path")?;
    let mut stream = std::net::TcpStream::connect(authority)
        .map_err(|error| format!("connect {authority}: {error}"))?;
    let _ = stream.set_read_timeout(Some(std::time::Duration::from_secs(5)));
    std::io::Write::write_all(
        &mut stream,
        format!("GET /{path} HTTP/1.1\r\nHost: {authority}\r\nConnection: close\r\n\r\n").as_bytes(),
    )
    .map_err(|error| format!("write: {error}"))?;
    let mut buf = Vec::new();
    std::io::Read::read_to_end(&mut stream, &mut buf)
        .map_err(|error| format!("read: {error}"))?;
    let text = String::from_utf8_lossy(&buf).into_owned();
    let status = text
        .split_whitespace()
        .nth(1)
        .and_then(|code| code.parse::<u16>().ok())
        .ok_or("no status line")?;
    Ok((status, text))
}

/// Read the shell back and hold it to what the step promised. The row index is the
/// part worth watching: a remount on a different index means some other row's click
/// would now open the wrong page.
fn observe_mount(views: &Views, state: &MountState, expect: MountExpect) -> String {
    let id = state.id.borrow().clone();
    let row = id.as_deref().and_then(|id| views.plugin_nav_index(id));
    let visible = row
        .and_then(|row| views.sidebar.nav.borrow().get(row).cloned())
        .map(|button| button.is_visible())
        .unwrap_or(false);
    let surface = id.as_deref().is_some_and(|id| views.has_surface(id));
    let pane_shown = id.as_deref().is_some_and(|id| views.surface_shown(id));
    let (pane_w, surface_w, drawer_w, drawer_shown) = id
        .as_deref()
        .and_then(|id| views.pane_geometry(id))
        .unwrap_or((-1, -1, -1, false));
    let mut page_note = String::new();
    let installed = state.install.borrow().is_some();
    let on_disk = id
        .as_deref()
        .is_some_and(|id| mount_target_root().join(id).join("plugin.json").is_file());
    match expect {
        MountExpect::OnDiskOnly => {
            if surface {
                mount_fail(&format!("'{id:?}' surfaced without a rescan"));
            }
        }
        MountExpect::Mounted => {
            if !installed {
                mount_fail("the install step never produced a directory");
            } else if row.is_none() || !visible || !surface {
                mount_fail(&format!(
                    "a rescan left no live row and surface (row={row:?} visible={visible})"
                ));
            }
            if state.index.borrow().is_none() {
                *state.index.borrow_mut() = row;
            }
        }
        MountExpect::Workbench => {
            let shown = views.stack.visible_child_name().map(|name| name.to_string());
            let want = id.as_ref().map(|id| format!("workbench:{id}"));
            if shown != want {
                mount_fail(&format!("the plugin row opened {shown:?}, not {want:?}"));
            }
            // The stack child being named is not the page being on screen. A pane
            // mounted after the window's `show_all` can be the visible child with
            // every widget inside it still unshown, and a root-window grab is the
            // only other thing that would notice.
            if !pane_shown {
                mount_fail("the workbench pane is the visible child but its interior is unshown");
            }
            // The pane mounting is not the same as the page loading: the document
            // URL carries a token derived from this plugin's id, so a derivation
            // regression shows up here and nowhere else in this leg.
            match id.as_deref().map(fetch_workbench_page) {
                Some(Ok((status, body))) => {
                    page_note = format!(" page={status}/{}B", body.len());
                    if status != 200 || !body.to_ascii_lowercase().contains("<html") {
                        mount_fail(&format!(
                            "the workbench document came back {status} with {} bytes",
                            body.len()
                        ));
                    }
                }
                Some(Err(error)) => {
                    page_note = format!(" page=unfetchable({error})");
                    mount_fail(&format!("the workbench document is unfetchable: {error}"));
                }
                None => mount_fail("no plugin id, so no page to fetch"),
            }
            if surface_w <= 0 {
                mount_fail(&format!("the visible workbench surface was allocated {surface_w}px"));
            }
        }
        // The drawer is the one part of a workbench pane whose width the
        // conversation decides unless the host caps it, and an uncapped drawer
        // leaves the plugin a strip while every other column still reads green.
        MountExpect::DrawerOn => {
            if !drawer_shown || drawer_w <= 0 {
                mount_fail(&format!(
                    "the chat drawer was opened but is shown={drawer_shown} at {drawer_w}px"
                ));
            }
            if surface_w < drawer_w {
                mount_fail(&format!(
                    "the chat drawer took {drawer_w}px and left the workbench surface {surface_w}px"
                ));
            }
        }
        MountExpect::DrawerOff => {
            // A hidden widget keeps its last allocation, so closing is judged on
            // visibility; the width column still reports that stale value.
            if drawer_shown {
                mount_fail(&format!(
                    "the chat drawer is still shown after closing ({drawer_w}px)"
                ));
            }
        }
        MountExpect::Unmounted => {
            if surface || visible {
                mount_fail(&format!(
                    "'{id:?}' kept a surface or a visible row after unload (surface={surface} visible={visible})"
                ));
            }
        }
        MountExpect::Remounted => {
            if !surface || !visible {
                mount_fail(&format!("rescan-back did not restore '{id:?}' (visible={visible} surface={surface})"));
            }
            if row != *state.index.borrow() {
                mount_fail(&format!(
                    "the remounted row moved from {:?} to {row:?}",
                    state.index.borrow()
                ));
            }
        }
        MountExpect::DiskClear => {
            if on_disk {
                mount_fail(&format!("{:?} was left installed", mount_target_root()));
            }
        }
    }
    let shown = views
        .stack
        .visible_child_name()
        .map(|name| name.to_string())
        .unwrap_or_else(|| "<none>".into());
    let children = host_children();
    let helper = children
        .iter()
        .filter(|line| line.contains("eb-preview-helper"))
        .count();
    let backends = plugin_backends(&children);
    let id = id.unwrap_or_default();
    format!(
        "id={id:?} row={row:?} visible={visible} surface={surface} pane_shown={pane_shown} stack={shown} on_disk={on_disk} \
         pane_w={pane_w} surface_w={surface_w} drawer_w={drawer_w} drawer_shown={drawer_shown} \
         helper_children={helper} backend_children={} backend_cmds={backends:?}{page_note}",
        backends.len(),
    )
}

/// Which of the host's children are plugin backends — deliberately not by binary
/// name. The reference example's name reported 0 for every other plugin, which is
/// indistinguishable from a backend that never started. The loader guarantees a
/// manifest's `backend.command` canonicalizes inside its own install root, so
/// containment there is the rule, and returning the command lines lets a reader
/// check it instead of trusting the count.
fn plugin_backends(children: &[String]) -> Vec<&String> {
    // Compare canonical paths, not the strings the loader happens to hold: it keeps
    // the install root as it was handed over while the backend it spawns is
    // canonicalized, so on macOS a plugin under `/tmp` (a symlink to `/private/tmp`)
    // matched nothing and the column read as "no backend is running".
    let roots: Vec<std::path::PathBuf> = eb_plugin_ext_loader::list()
        .into_iter()
        .map(|entry| {
            entry
                .root
                .canonicalize()
                .unwrap_or_else(|_| entry.root.clone())
        })
        .collect();
    children
        .iter()
        .filter(|line| {
            let Some(program) = line.split_whitespace().next() else {
                return false;
            };
            let path = std::path::Path::new(program);
            let path = path.canonicalize().unwrap_or_else(|_| path.to_path_buf());
            roots.iter().any(|root| path.starts_with(root))
        })
        .collect()
}

/// Take the installed copy away, so a mount leg leaves nothing behind.
fn mount_cleanup(state: &MountState) {
    if let Some(path) = state.install.borrow_mut().take() {
        let _ = std::fs::remove_dir_all(&path);
    }
}

// ------------------------------------------------------- the plugin page flow
//
// `EB_PLUGIN_FLOW=<dir>` walks Settings → Plugins the way the M1.8 gate asks it
// to: open it, start the plugin, switch it off, rescan, switch it back on, unload.
// The host is never restarted, so a step that only works on paper shows up here
// as a row that will not move. Each step photographs the window and prints what
// the loader, the sidebar and `ps` agree on; `ps` is the only one of the three
// that can see a child process the loader has forgotten about. The last step
// leaves the management page and opens the plugin's own workbench, because the
// management page lives in the Settings window, not in the main stack, and its
// route name says nothing about the web host. With `EB_ASSERT=1` a workbench route
// that does not move is an exit status, not a line of output.

struct PluginFlow {
    label: &'static str,
    /// How long to wait after acting before reading the page back. Starting and
    /// reaping a child are both asynchronous.
    settle: u64,
    act: Rc<dyn Fn(&Views)>,
    observe: Rc<dyn Fn(&Views) -> String>,
}

fn start_plugin_flow(views: &Rc<Views>, application: &gtk::Application, dir: std::path::PathBuf) {
    views.window.present();
    let steps: Vec<PluginFlow> = vec![
        PluginFlow {
            label: "1-open",
            settle: 400,
            act: Rc::new(|_| {
                if open_plugin_settings().is_none() {
                    eprintln!("plugin: could not open Settings → Plugins");
                }
            }),
            observe: Rc::new(observe_plugins),
        },
        PluginFlow {
            label: "2-warm",
            settle: 3000,
            act: Rc::new(|_| {
                if let Some(entry) = plugin_with_backend() {
                    eb_plugin_ext_loader::warm(&entry.id);
                }
            }),
            observe: Rc::new(observe_plugins),
        },
        PluginFlow {
            label: "3-switch-off",
            settle: 3000,
            act: Rc::new(|views| {
                if let Some(switch) = switches(views).into_iter().next() {
                    click_owning(&switch.upcast());
                } else {
                    eprintln!("plugin: no switch on the page");
                }
            }),
            observe: Rc::new(observe_plugins),
        },
        PluginFlow {
            label: "4-rescan",
            settle: 600,
            act: Rc::new(|views| {
                if let Some(button) = button(views, "重新扫描") {
                    click_owning(&button);
                }
            }),
            observe: Rc::new(observe_plugins),
        },
        PluginFlow {
            label: "5-switch-on",
            settle: 1500,
            act: Rc::new(|views| {
                if let Some(switch) = switches(views).into_iter().next() {
                    click_owning(&switch.upcast());
                }
            }),
            observe: Rc::new(observe_plugins),
        },
        PluginFlow {
            label: "6-warm-again",
            settle: 3000,
            act: Rc::new(|_| {
                if let Some(entry) = plugin_with_backend() {
                    eb_plugin_ext_loader::warm(&entry.id);
                }
            }),
            observe: Rc::new(observe_plugins),
        },
        PluginFlow {
            label: "7-unload",
            settle: 3000,
            act: Rc::new(|views| {
                if let Some(button) = button(views, "卸载") {
                    click_owning(&button);
                } else {
                    eprintln!("plugin: no 卸载 button on the page");
                }
            }),
            observe: Rc::new(observe_plugins),
        },
        // The notice promised a rescan would re-register it, so check that the
        // way back in is the same button rather than a restart.
        PluginFlow {
            label: "8-rescan-back",
            settle: 800,
            act: Rc::new(|views| {
                if let Some(rescan) = button(views, "重新扫描") {
                    click_owning(&rescan);
                }
            }),
            observe: Rc::new(observe_plugins),
        },
        // The step before this one never opens the page it manages: Plugins lives in
        // the Settings window, not in the main stack, so the route name proves nothing
        // about the web host. Click the plugin's own row and read back the shell's answer.
        PluginFlow {
            label: "9-workbench",
            settle: 2500,
            act: Rc::new(|views| match plugin_nav_button(views) {
                Some((button, _)) => click(&button.upcast(), &views.window),
                None => eprintln!("plugin: no plugin nav row is showing"),
            }),
            observe: Rc::new(observe_workbench),
        },
    ];
    drive_plugin_flow(
        views.clone(),
        Rc::new(steps),
        Rc::new(Cell::new(0)),
        application.clone(),
        dir,
    );
}

fn drive_plugin_flow(
    views: Rc<Views>,
    steps: Rc<Vec<PluginFlow>>,
    index: Rc<Cell<usize>>,
    application: gtk::Application,
    dir: std::path::PathBuf,
) {
    let position = index.get();
    if position >= steps.len() {
        println!("plugin: --- end ---");
        let failures = PLUGIN_FAILURES.load(Ordering::SeqCst);
        if assert_requested() {
            if failures == 0 {
                println!("plugin: assertions passed ({} steps)", steps.len());
            } else {
                eprintln!("plugin: {failures} assertion(s) failed");
                application.quit();
                std::process::exit(1);
            }
        }
        application.quit();
        return;
    }
    let step = &steps[position];
    (step.act)(&views);
    let label = step.label;
    let observe = step.observe.clone();
    let views_after = views.clone();
    let steps_after = steps.clone();
    let index_after = index.clone();
    let dir_after = dir.clone();
    gtk::glib::timeout_add_local_once(
        std::time::Duration::from_millis(step.settle),
        move || {
            let observed = observe(&views_after);
            println!("plugin: {label:<12} {observed}");
            let path = dir_after.join(format!("{label}.png"));
            snapshot(&views_after, &path.to_string_lossy());
            index_after.set(position + 1);
            drive_plugin_flow(views_after, steps_after, index_after, application, dir_after);
        },
    );
}

/// The sidebar row belonging to an enabled out-of-process plugin, with its id.
/// The row list keeps the nav index, so a disabled row is skipped: only a visible
/// row can be clicked into a route.
fn plugin_nav_button(views: &Views) -> Option<(gtk::Button, String)> {
    let row = views
        .sidebar
        .plugin_rows
        .borrow()
        .iter()
        .find(|(_, id)| eb_plugin_ext_loader::is_enabled(id))
        .cloned();
    row.and_then(|(index, id)| {
        views
            .sidebar
            .nav
            .borrow()
            .get(index)
            .map(|button| (button.clone(), id))
    })
}

/// Whether the shell should have handed a Linux workbench pane a real web host.
/// Off Linux the host is in-process, so the answer is always yes.
fn workbench_host_expected() -> bool {
    #[cfg(target_os = "linux")]
    {
        crate::shell::preview_defaults_to_webview() && crate::preview_linux::x11_display()
    }
    #[cfg(not(target_os = "linux"))]
    {
        true
    }
}

/// The workbench route plus the host signal: the stack child name, and whether an
/// XEmbed helper process is a child of this host. Only the route is asserted; a
/// desktop without WebKitGTK legitimately has no helper, so the two columns after it
/// are for whoever reads the log.
fn observe_workbench(views: &Views) -> String {
    let shown = views
        .stack
        .visible_child_name()
        .map(|name| name.to_string())
        .unwrap_or_else(|| "<none>".into());
    let helpers = host_children()
        .into_iter()
        .filter(|line| line.contains("eb-preview-helper"))
        .count();
    let host = workbench_host_expected();
    if eb_plugin_ext_loader::list().is_empty() {
        // A host with no plugin registered has nothing to open. That is the clean
        // install leg, not a broken workbench route, so report and move on.
        return format!("route={shown} want=<none> plugin_absent=true host_expected={host} helper_children={helpers}");
    }
    match plugin_nav_button(views) {
        Some((_, id)) => {
            let want = format!("workbench:{id}");
            if shown != want {
                eprintln!("plugin: ASSERT open '{id}' shows stack child '{shown}', want '{want}'");
                PLUGIN_FAILURES.fetch_add(1, Ordering::SeqCst);
            }
            // Same reason as the mount leg: an unmounted-then-remounted pane is in
            // the table and on the route while its widgets stay invisible.
            let interior = views.surface_shown(&id);
            if shown == want && !interior {
                eprintln!("plugin: ASSERT the '{id}' pane is the visible child but its interior is unshown");
                PLUGIN_FAILURES.fetch_add(1, Ordering::SeqCst);
            }
            format!("route={shown} want={want} pane_shown={interior} host_expected={host} helper_children={helpers}")
        }
        None => {
            // Registered, enabled, no row: the sidebar and the loader disagree.
            eprintln!("plugin: ASSERT no enabled plugin row to open the workbench from");
            PLUGIN_FAILURES.fetch_add(1, Ordering::SeqCst);
            format!("route={shown} want=<none> host_expected={host} helper_children={helpers}")
        }
    }
}

/// Everything the page and the runtime should agree on after a management step.
fn observe_plugins(views: &Views) -> String {
    let entries: Vec<String> = eb_plugin_ext_loader::list()
        .into_iter()
        .map(|entry| {
            format!(
                "{}:v{}={}={:?}",
                entry.id, entry.version, entry.enabled, entry.phase
            )
        })
        .collect();
    let page_widgets = settings_widgets();
    let rows = page_widgets
        .iter()
        .filter(|widget| widget.style_context().has_class("eb-plugin-row"))
        .count();
    let notes: Vec<String> = page_widgets
        .iter()
        .filter_map(|widget| widget.clone().downcast::<gtk::Label>().ok())
        .filter(|label| label.style_context().has_class("eb-plugin-note"))
        .map(|label| label.text().to_string())
        .collect();
    let plugin_rows = views.sidebar.plugin_rows.borrow().clone();
    let buttons = views.sidebar.nav.borrow().clone();
    let nav: Vec<String> = plugin_rows
        .iter()
        .filter_map(|(index, id)| {
            buttons
                .get(*index)
                .map(|button| format!("{id}={}", button.is_visible()))
        })
        .collect();
    let children = host_children();
    let shown = switches(views)
        .first()
        .map(|switch| switch.is_active())
        .unwrap_or(false);
    // Both columns: `children` is every direct child, `backends` is the subset the
    // install-root rule claims, so a rule matching nothing reads as an empty list
    // here instead of as "no backend is running".
    let backends = plugin_backends(&children);
    format!(
        "route={} rows={rows} switch={shown} entries=[{}] pluginNav=[{}] notes={notes:?} children={children:?} backends={backends:?}",
        views
            .stack
            .visible_child_name()
            .map(|name| name.to_string())
            .unwrap_or_else(|| "<none>".into()),
        entries.join(", "),
        nav.join(", "),
    )
}

fn plugin_with_backend() -> Option<eb_plugin_ext_loader::PluginEntry> {
    eb_plugin_ext_loader::list()
        .into_iter()
        .find(|entry| entry.has_backend)
}

fn switches(views: &Views) -> Vec<gtk::Switch> {
    let _ = views;
    settings_widgets()
        .into_iter()
        .filter_map(|widget| widget.downcast::<gtk::Switch>().ok())
        .filter(|switch| switch.is_visible())
        .collect()
}

fn button(views: &Views, label: &str) -> Option<gtk::Widget> {
    let _ = views;
    settings_widgets().into_iter().find(|widget| {
        widget
            .downcast_ref::<gtk::Button>()
            .map(|button| button.label().map(|text| text.as_str() == label).unwrap_or(false))
            .unwrap_or(false)
    })
}

/// The Settings window, when it is open.
fn settings_window() -> Option<gtk::Window> {
    gtk::Window::list_toplevels().into_iter().find_map(|widget| {
        let window = widget.downcast::<gtk::Window>().ok()?;
        (window.title().as_deref() == Some("Settings") && window.is_visible()).then_some(window)
    })
}

fn settings_widgets() -> Vec<gtk::Widget> {
    let Some(window) = settings_window() else {
        return Vec::new();
    };
    let mut found = Vec::new();
    walk(window.upcast_ref(), &mut found);
    found
}

/// Open Settings on its Plugins page. The external-plugin manager lives there
/// now instead of on a sidebar row; returns the window it occupies.
fn open_plugin_settings() -> Option<gtk::Window> {
    if settings_window().is_none() {
        crate::settings::open();
    }
    let window = settings_window()?;
    let page = settings_widgets().into_iter().find_map(|widget| {
        let button = widget.downcast::<gtk::Button>().ok()?;
        (button.label().as_deref() == Some("Plugins")).then_some(button)
    });
    match page {
        Some(button) => button.clicked(),
        None => eprintln!("plugin: no Plugins page in Settings"),
    }
    Some(window)
}

/// Activate a widget in whichever toplevel owns it.
fn click_owning(widget: &gtk::Widget) {
    match widget.toplevel() {
        Some(toplevel) => click(widget, &toplevel),
        None => eprintln!("click: the widget has no toplevel"),
    }
}
/// Direct children of the host, read off the process table. A leaked plugin
/// child shows up here even when the loader's own registry has forgotten it.
fn host_children() -> Vec<String> {
    // `-ww` because a plugin's canonical backend path easily exceeds one default
    // terminal width, and a truncated line is indistinguishable from a child that
    // does not belong to the plugin.
    let Ok(output) = std::process::Command::new("ps")
        .args(["-axww", "-o", "pid=,ppid=,command="])
        .output()
    else {
        return Vec::new();
    };
    let me = std::process::id();
    String::from_utf8_lossy(&output.stdout)
        .lines()
        .filter_map(|line| {
            let mut fields = line.split_whitespace();
            let _pid = fields.next()?;
            (fields.next()?.parse::<u32>().ok()? == me)
                .then(|| fields.collect::<Vec<_>>().join(" "))
                .filter(|command| !command.starts_with("ps "))
        })
        .collect()
}

fn widgets(views: &Views) -> Vec<gtk::Widget> {
    let mut found = Vec::new();
    walk(&views.window.clone().upcast(), &mut found);
    found
}

fn walk(root: &gtk::Widget, found: &mut Vec<gtk::Widget>) {
    found.push(root.clone());
    if let Ok(container) = root.clone().downcast::<gtk::Container>() {
        for child in container.children() {
            walk(&child, found);
        }
    }
}

fn by_class(views: &Views, class_name: &str) -> Option<gtk::Widget> {
    widgets(views)
        .into_iter()
        .find(|widget| widget.style_context().has_class(class_name))
}

fn nth_class(views: &Views, class_name: &str, index: usize) -> Option<gtk::Widget> {
    widgets(views)
        .into_iter()
        .filter(|widget| widget.style_context().has_class(class_name))
        .nth(index)
}

fn by_tooltip(views: &Views, tooltip: &str) -> Option<gtk::Widget> {
    widgets(views).into_iter().find(|widget| {
        widget
            .tooltip_text()
            .map(|text| text == tooltip)
            .unwrap_or(false)
    })
}

/// Activate a widget the way a mouse would.
///
/// Both halves of the click are delivered to the widget itself. GTK's own
/// dispatch already picked the widget out of the hierarchy before it called the
/// handler, and `gtk_propagate_event` on a widget runs the same handlers in the
/// same order for every ancestor — so this reaches the same code a real press
/// does, sensitivity check included.
///
/// The event still needs a *viewable* window, because `gtk_widget_event` drops
/// any event whose window is missing or unmapped — see `send_return`.
fn click(widget: &gtk::Widget, toplevel: &impl IsA<gtk::Widget>) {
    if signal_only() {
        if let Ok(button) = widget.clone().downcast::<gtk::Button>() {
            button.clicked();
        }
        return;
    }
    let Some(window) = toplevel.window() else {
        eprintln!("click: the toplevel has no window, cannot synthesise a click");
        return;
    };
    // `gtk_widget_event` refuses an event for an unrealized widget, and a widget
    // that became visible this frame is only realized when the frame clock next
    // lays the window out. A real click can never arrive that early; a
    // synthesised one can, so realize first — exactly what that frame would do.
    if !widget.is_realized() {
        widget.realize();
    }
    let device = gtk::gdk::Display::default()
        .and_then(|display| display.default_seat())
        .and_then(|seat| seat.pointer());
    // A box that added its own `BUTTON_PRESS_MASK` — the artifact tab, for one
    // — owns an *input-only* window, and `gtk_widget_event` checks the event's
    // window against that, not against the toplevel. Buttons are left on the
    // toplevel window, which is what GTK's own dispatch reports for them here.
    let target = match widget.window() {
        Some(window) if window.window_type() == gtk::gdk::WindowType::Temp => window,
        _ => window.clone(),
    };

    for kind in [
        gtk::gdk::EventType::ButtonPress,
        gtk::gdk::EventType::ButtonRelease,
    ] {
        let mut event = gtk::gdk::Event::new(kind);
        unsafe {
            let ptr: *mut gtk::gdk::ffi::GdkEvent = event.to_glib_none_mut().0;
            (*ptr).button.window = target.to_glib_none().0;
            // `gdk_event_free` releases the event's reference to the window.
            gtk::glib::gobject_ffi::g_object_ref((*ptr).button.window as *mut _);
            (*ptr).button.time = gtk::gdk::ffi::GDK_CURRENT_TIME as u32;
            (*ptr).button.send_event = 1;
            (*ptr).button.x = 1.0;
            (*ptr).button.y = 1.0;
            (*ptr).button.button = 1;
            (*ptr).button.state = 0;
            (*ptr).button.device = device
                .as_ref()
                .map(|device| device.to_glib_none().0)
                .unwrap_or(std::ptr::null_mut());
        }
        gtk::propagate_event(widget, &mut event);
    }
}

/// Synthesise one wheel/trackpad event over `widget`, in the shape GDK reports
/// on macOS: `GDK_SCROLL_SMOOTH` with a `delta_y` in pixels. Discrete
/// `GDK_SCROLL_UP`/`DOWN` events are what a Linux wheel makes; the smooth form is
/// what both a macOS mouse and a trackpad make, and it is the one whose maths
/// `GtkScrolledWindow` does not do through the range's `step_increment`.
pub fn scroll_wheel(widget: &impl IsA<gtk::Widget>, delta_y: f64) {
    let Some(toplevel) = widget.toplevel().and_then(|top| top.window()) else {
        eprintln!("scroll: the toplevel has no window, cannot synthesise a wheel event");
        return;
    };
    if !widget.is_realized() {
        widget.realize();
    }
    // Same rule as `click`: the event's window has to be the window GTK reports
    // for that position, or `event_window_is_still_viewable` drops it.
    let target = widget.window().unwrap_or(toplevel);
    let device = gtk::gdk::Display::default()
        .and_then(|display| display.default_seat())
        .and_then(|seat| seat.pointer());
    let mut event = gtk::gdk::Event::new(gtk::gdk::EventType::Scroll);
    unsafe {
        let ptr: *mut gtk::gdk::ffi::GdkEvent = event.to_glib_none_mut().0;
        (*ptr).scroll.window = target.to_glib_none().0;
        gtk::glib::gobject_ffi::g_object_ref((*ptr).scroll.window as *mut _);
        (*ptr).scroll.time = gtk::gdk::ffi::GDK_CURRENT_TIME as u32;
        (*ptr).scroll.send_event = 1;
        (*ptr).scroll.x = 1.0;
        (*ptr).scroll.y = 1.0;
        (*ptr).scroll.device = device
            .as_ref()
            .map(|device| device.to_glib_none().0)
            .unwrap_or(std::ptr::null_mut());
        (*ptr).scroll.state = 0;
        (*ptr).scroll.is_stop = 0;
        (*ptr).scroll.direction = gtk::gdk::ffi::GDK_SCROLL_SMOOTH;
        (*ptr).scroll.delta_x = 0.0;
        (*ptr).scroll.delta_y = delta_y;
    }
    gtk::propagate_event(widget, &mut event);
}

/// Drive Enter-to-send end to end.
///
/// Run with `EB_ENTER=1`. Two things have to happen before a synthesised Return
/// means anything:
///
/// * the composer has to stop showing its hint, which it does on focus-in — and
///   GTK only delivers focus-in to a widget whose toplevel is *active*
///   (`window_update_has_focus` gates on `is_active`). A run under `cargo run`
///   has no window manager to activate the window, so
///   `gtk_widget_send_focus_change` is called directly, exactly as
///   `gtk_window_real_set_focus` would.
/// * the key has to arrive at the editor as a real `GdkEventKey` whose window is
///   mapped — see `send_return` for why neither `gtk_test_widget_send_key` nor a
///   bare event works.
///
/// A route change proves the whole chain: the key reached the composer's
/// handler, the input-method filter it now delegates to declined the key, and
/// `submit()` ran. It cannot test the *composing* case — a real IME has to be
/// driving the composition for the input method to claim the key (ui-spec §10).
fn enter_test(views: &Views) -> Option<gtk::TextView> {
    let editor = find_editor(&views.welcome.root.clone().upcast())?;
    focus_editor(&editor);
    if let Some(buffer) = editor.buffer() {
        buffer.set_text("EB_ENTER probe");
    }
    println!(
        "enter: before={} hint-cleared={}",
        views
            .stack
            .visible_child_name()
            .map(|name| name.to_string())
            .unwrap_or_else(|| "<none>".into()),
        !editor.style_context().has_class("eb-placeholder"),
    );
    send_return(&editor, &views.window);
    Some(editor)
}

/// Hand a Return key press to the editor.
///
/// Built by hand rather than with `gtk::test_widget_send_key`, which resolves
/// the keymap through `gtk_widget_get_window` — and a text view is a windowless
/// widget, so sending to it bails out with `gdk_window_get_display: assertion
/// 'GDK_IS_WINDOW (window)' failed` and nothing is delivered.
///
/// The event still has to carry a *viewable* window: `gtk_widget_event` drops
/// key events whose window is missing or unmapped
/// (`event_window_is_still_viewable`), silently — the handler never runs. The
/// toplevel's window is used for that, while the event itself is delivered to
/// the editor, which is where the composer's handler lives.
fn send_return(editor: &gtk::TextView, toplevel: &impl IsA<gtk::Widget>) -> bool {
    let Some(window) = toplevel.window() else {
        eprintln!("enter: the toplevel has no window, cannot synthesise a key");
        return false;
    };
    let mut event = gtk::gdk::Event::new(gtk::gdk::EventType::KeyPress);
    unsafe {
        let ptr: *mut gtk::gdk::ffi::GdkEvent = event.to_glib_none_mut().0;
        (*ptr).key.window = window.to_glib_none().0;
        // `gdk_event_free` releases the event's reference to the window.
        gtk::glib::gobject_ffi::g_object_ref((*ptr).key.window as *mut _);
        (*ptr).key.keyval = (*gtk::gdk::keys::constants::Return) as u32;
        (*ptr).key.state = 0;
        (*ptr).key.time = gtk::gdk::ffi::GDK_CURRENT_TIME as u32;
    }
    gtk::propagate_event(editor, &mut event);
    true
}

/// Put focus on a widget the way a user's click does.
///
/// GTK only delivers focus-in to a widget of an *active* toplevel
/// (`window_update_has_focus` gates on it) and a bare `cargo run` has no window
/// manager to activate the window, so `gtk_widget_send_focus_change` stands in
/// for what `gtk_window_real_set_focus` would send.
fn focus_editor(editor: &gtk::TextView) {
    editor.grab_focus();
    unsafe {
        let widget: gtk::Widget = editor.clone().upcast();
        let event = gtk::gdk::ffi::gdk_event_new(gtk::gdk::ffi::GDK_FOCUS_CHANGE);
        (*event).focus_change.in_ = 1;
        gtk::ffi::gtk_widget_send_focus_change(widget.to_glib_none().0, event);
        gtk::gdk::ffi::gdk_event_free(event);
    }
}

fn text_of(view: &gtk::TextView) -> String {
    view.buffer()
        .and_then(|buffer| {
            buffer
                .text(&buffer.start_iter(), &buffer.end_iter(), false)
                .map(|text| text.to_string())
        })
        .unwrap_or_default()
}

/// Depth-first search for the composer's editor, which is the text view the
/// input method is attached to.
fn find_editor(root: &gtk::Widget) -> Option<gtk::TextView> {
    if let Ok(view) = root.clone().downcast::<gtk::TextView>() {
        return view.style_context().has_class("eb-editor").then_some(view);
    }
    let container = root.clone().downcast::<gtk::Container>().ok()?;
    container
        .children()
        .into_iter()
        .find_map(|child| find_editor(&child))
}

fn check(ok: bool, message: String, failures: &mut usize) {
    if ok {
        return;
    }
    eprintln!("selftest: ASSERT FAILED: {message}");
    *failures += 1;
}

/// Turn the printed report into an exit-code check with `EB_ASSERT=1`.
///
/// The fixed blocks are measured values, so they are asserted on every screen
/// that has room for them. A window clamped to a small CI workarea is expected
/// (the OS is right); only the screen-independent invariants are asserted there.
fn assert_geometry(
    window: &gtk::ApplicationWindow,
    views: &Views,
    probes: &[(String, gtk::Widget)],
) {
    if !assert_requested() {
        return;
    }

    let mut failures = 0usize;
    let allocation = window.allocation();
    let roomy = allocation.width() >= spec::WINDOW_WIDTH;
    let small_screen = gtk::gdk::Screen::default()
        .and_then(|screen| screen.root_window())
        .map(|screen| {
            screen.width() < spec::WINDOW_WIDTH || screen.height() < spec::WINDOW_HEIGHT + 32
        })
        .unwrap_or(false);

    // A window manager may clamp the requested default even when the root
    // window reports a larger screen (macOS menu bar/dock, for example).
    // Accept a smaller allocation as clamped; only an oversize window is a
    // real layout regression.
    let clamped =
        allocation.width() < spec::WINDOW_WIDTH || allocation.height() < spec::WINDOW_HEIGHT;
    check(
        !small_screen
            || clamped
            || (allocation.width() == spec::WINDOW_WIDTH
                && allocation.height() == spec::WINDOW_HEIGHT),
        format!(
            "window is {}x{}, want {}x{} on a screen with room",
            allocation.width(),
            allocation.height(),
            spec::WINDOW_WIDTH,
            spec::WINDOW_HEIGHT
        ),
        &mut failures,
    );
    check(
        views.inner.position() == spec::SIDEBAR_WIDTH,
        format!(
            "sash sidebar x={}, want {}",
            views.inner.position(),
            spec::SIDEBAR_WIDTH
        ),
        &mut failures,
    );

    // Welcome-only fixed blocks: asserted whenever they are visible.
    for (name, want_width, want_height) in [
        (
            "eb-composer-card",
            spec::WELCOME_CARD_WIDTH,
            spec::WELCOME_CARD_HEIGHT,
        ),
        ("eb-chips", spec::CHIPS_WIDTH, spec::CHIPS_HEIGHT),
    ] {
        let Some((_, widget)) = probes.iter().find(|(probe, _)| probe == name) else {
            check(false, format!("probe {name} is missing"), &mut failures);
            continue;
        };
        if !widget.is_visible() {
            continue;
        }
        let actual = widget.allocation();
        check(
            actual.width() == want_width && actual.height() == want_height,
            format!(
                "{name} is {}x{}, want {want_width}x{want_height}",
                actual.width(),
                actual.height()
            ),
            &mut failures,
        );
    }

    // Conversation-only blocks: the three-pane layout does not fit when the
    // window is clamped to a small screen, so only assert with room.
    if roomy {
        let detail = probes.iter().find(|(probe, _)| probe == "eb-detail");
        let detail_open = detail
            .map(|(_, widget)| widget.is_visible())
            .unwrap_or(false);
        let width_of = |name: &str| {
            probes
                .iter()
                .find(|(probe, _)| probe == name)
                .map(|(_, widget)| widget.allocation().width())
        };
        if detail_open {
            // With the panel open the widths are derived, not captured: the
            // panel is capped at its share of the window and the conversation
            // keeps its dialog floor, so what is asserted is the rule and not
            // one window's numbers. The floor is allowed to degrade only once
            // the panel has been squeezed to its own content minimum, where its
            // header buttons stop being reachable (§10-31).
            let panel_floor = detail
                .map(|(_, widget)| widget.preferred_width().0)
                .unwrap_or(0);
            let cap = allocation.width() * crate::shell::OPEN_PANEL_SHARE_PERCENT / 100;
            match (
                width_of("eb-detail"),
                width_of("eb-messages"),
                width_of("eb-input-area"),
                width_of("eb-chat-card"),
            ) {
                (Some(panel), Some(messages), Some(input), Some(card)) => {
                    check(
                        panel <= cap + 1,
                        format!("the panel took {panel}px, over its {cap}px share of the window"),
                        &mut failures,
                    );
                    check(
                        messages >= crate::shell::OPEN_DIALOG_COLUMN || panel <= panel_floor + 1,
                        format!(
                            "the dialog column is {messages}px, under the {}px floor, while the \
                             panel still has room ({panel}px over a {panel_floor}px minimum)",
                            crate::shell::OPEN_DIALOG_COLUMN
                        ),
                        &mut failures,
                    );
                    check(
                        messages <= input && card <= input && card >= messages,
                        format!(
                            "the dialog column ({messages}px) and its input card ({card}px) do \
                             not fit the {input}px pane"
                        ),
                        &mut failures,
                    );
                    if let Some((_, widget)) = detail {
                        check(
                            widget.allocation().height() == allocation.height(),
                            format!(
                                "eb-detail is {} tall, want the window's {}",
                                widget.allocation().height(),
                                allocation.height()
                            ),
                            &mut failures,
                        );
                    }
                    // Only the widths are derived while the panel is open; the
                    // card's height is still the captured number.
                    if let Some((_, widget)) =
                        probes.iter().find(|(probe, _)| probe == "eb-chat-card")
                    {
                        check(
                            widget.allocation().height() == spec::CHAT_CARD_HEIGHT,
                            format!(
                                "eb-chat-card is {} tall, want {}",
                                widget.allocation().height(),
                                spec::CHAT_CARD_HEIGHT
                            ),
                            &mut failures,
                        );
                    }
                }
                _ => check(
                    false,
                    "a conversation probe is missing".to_string(),
                    &mut failures,
                ),
            }
        } else {
            // Panel closed: the captured column and card are still exact.
            if let Some((_, widget)) = probes.iter().find(|(probe, _)| probe == "eb-messages") {
                if widget.is_visible() {
                    check(
                        widget.allocation().width() == spec::MESSAGE_WIDTH_CLOSED,
                        format!(
                            "eb-messages is {} wide, want {} with the panel closed",
                            widget.allocation().width(),
                            spec::MESSAGE_WIDTH_CLOSED
                        ),
                        &mut failures,
                    );
                }
            }
            if let Some((_, widget)) = probes.iter().find(|(probe, _)| probe == "eb-chat-card") {
                if widget.is_visible() {
                    let actual = widget.allocation();
                    check(
                        actual.width() == spec::CHAT_CARD_WIDTH_CLOSED
                            && actual.height() == spec::CHAT_CARD_HEIGHT,
                        format!(
                            "eb-chat-card is {}x{}, want {}x{}",
                            actual.width(),
                            actual.height(),
                            spec::CHAT_CARD_WIDTH_CLOSED,
                            spec::CHAT_CARD_HEIGHT
                        ),
                        &mut failures,
                    );
                }
            }
        }
    }

    let context = window.style_context();
    for name in COLOURS {
        check(
            context.lookup_color(name).is_some(),
            format!("@{name} did not resolve (malformed/incomplete stylesheet?)"),
            &mut failures,
        );
    }

    if failures > 0 {
        eprintln!("selftest: {failures} assertion(s) failed");
        std::process::exit(1);
    }
    println!("selftest: assertions passed");
}

/// Print the resolved palette and the geometry of every probed widget.
fn report(window: &gtk::ApplicationWindow, views: &Views, probes: &[(String, gtk::Widget)]) {
    let allocation = window.allocation();
    println!(
        "selftest: window {}x{} (want {}x{})",
        allocation.width(),
        allocation.height(),
        spec::WINDOW_WIDTH,
        spec::WINDOW_HEIGHT
    );
    println!(
        "selftest: sash sidebar x={} (want {})",
        views.inner.position(),
        spec::SIDEBAR_WIDTH
    );
    println!("selftest: sash artifact x={}", views.outer.position());

    let context = window.style_context();
    for name in COLOURS {
        match context.lookup_color(name) {
            Some(colour) => println!(
                "selftest: @{name} = ({:.3}, {:.3}, {:.3}, {:.3})",
                colour.red(),
                colour.green(),
                colour.blue(),
                colour.alpha()
            ),
            None => println!("selftest: @{name} = <MISSING>"),
        }
    }

    if std::env::var_os("EB_DEBUG").is_some() {
        println!(
            "selftest: stack child = {:?}",
            views.stack.visible_child_name().map(|n| n.to_string())
        );
        for (name, widget) in [
            ("outer", views.outer.clone().upcast::<gtk::Widget>()),
            ("inner", views.inner.clone().upcast::<gtk::Widget>()),
            ("stack", views.stack.clone().upcast::<gtk::Widget>()),
            (
                "sidebar",
                views.sidebar.root.clone().upcast::<gtk::Widget>(),
            ),
            (
                "welcome",
                views.welcome.root.clone().upcast::<gtk::Widget>(),
            ),
            (
                "conversation",
                views.conversation.root.clone().upcast::<gtk::Widget>(),
            ),
            ("detail", views.detail.root.clone().upcast::<gtk::Widget>()),
        ] {
            println!(
                "selftest:   {name:<13} visible={} mapped={} drawable={} alloc={}x{}",
                widget.is_visible(),
                widget.is_mapped(),
                widget.is_drawable(),
                widget.allocation().width(),
                widget.allocation().height()
            );
        }
    }

    println!("selftest: --- layout, absolute x,y and size ---");
    for (name, widget) in probes {
        if !widget.is_visible() {
            println!("selftest: {name:<22} <hidden>");
            continue;
        }
        let allocation = widget.allocation();
        let position = widget
            .translate_coordinates(window, 0, 0)
            .map(|(x, y)| format!("{x:>5},{y:>4}"))
            .unwrap_or_else(|| "    ?,   ?".to_string());
        println!(
            "selftest: {name:<22} {position}  {}x{}",
            allocation.width(),
            allocation.height()
        );
    }

    assert_geometry(window, views, probes);
}

/// Render the widget tree into a PNG with Cairo.
///
/// GTK has no DOM-snapshot equivalent, but `gtk_widget_draw` onto an offscreen
/// surface is close enough for a visual diff against the capture.
///
/// `EB_SHOT_PANED=1` draws the paned instead of the toplevel, and `EB_DEBUG=1`
/// fills the surface with magenta first. Both exist to tell "nothing was drawn"
/// apart from "the wrong thing was drawn" when a capture comes back empty.
///
/// `pub(crate)` so the switch harness can capture the window after its last
/// task switch: `EB_SHOT` is in [`requested`], and a run with it set never
/// loads the saved state, so the heavy-fixture switches cannot be shot with it.
pub(crate) fn snapshot(views: &Views, path: &str) {
    let window = &views.window;

    // A repaint that adds widgets (`detail::fill` does) leaves widgets flagged as
    // "allocation pending". `gtk_widget_draw` refuses to draw such a widget — it
    // draws *nothing at all*, which reads like an empty window — and GTK only
    // clears the flag from its own layout pass, which may never run because the
    // window's size never changes. Re-running allocation with the size the
    // widget already has clears the flag for the whole tree. GTK's own paint
    // path never calls `gtk_widget_draw`, so this is a capture concern only.
    window.size_allocate(&window.allocation());

    let allocation = window.allocation();
    let (width, height) = (allocation.width(), allocation.height());
    if width <= 0 || height <= 0 {
        eprintln!("shot: window has no size yet, skipping");
        return;
    }

    let surface = match gtk::cairo::ImageSurface::create(gtk::cairo::Format::ARgb32, width, height)
    {
        Ok(surface) => surface,
        Err(error) => {
            eprintln!("shot: cannot create surface: {error}");
            return;
        }
    };
    let context = match gtk::cairo::Context::new(&surface) {
        Ok(context) => context,
        Err(error) => {
            eprintln!("shot: cannot create cairo context: {error}");
            return;
        }
    };

    let debug = std::env::var_os("EB_DEBUG").is_some();
    if debug {
        context.set_source_rgb(0.8, 0.2, 0.8);
        let _ = context.paint();
    }

    let target: gtk::Widget = window.clone().upcast();
    if debug {
        println!(
            "shot: target={} visible={} mapped={} drawable={} alloc={}x{}",
            target.type_().name(),
            target.is_visible(),
            target.is_mapped(),
            target.is_drawable(),
            target.allocation().width(),
            target.allocation().height()
        );
    }
    target.draw(&context);
    if debug {
        println!("shot: cairo status = {:?}", context.status());
    }

    let mut file = match std::fs::File::create(path) {
        Ok(file) => file,
        Err(error) => {
            eprintln!("shot: cannot create {path}: {error}");
            return;
        }
    };
    match surface.write_to_png(&mut file) {
        Ok(()) => println!("shot: wrote {path} ({width}x{height})"),
        Err(error) => eprintln!("shot: write failed: {error}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The assertion map is keyed by label; a new step without an expectation
    /// would silently pass the audit. This keeps the two lists in sync.
    #[test]
    fn every_click_step_has_an_expectation() {
        let steps = build_steps();
        assert_eq!(steps.len(), 33, "the audit's step count changed");
        for step in &steps {
            assert!(
                !expected_click(&step.label).is_empty(),
                "no assertion for step {:?}",
                step.label
            );
        }
    }
}

#[cfg(test)]
mod assertion_tests {
    use super::*;

    #[test]
    fn click_assertion_detects_a_missing_observation() {
        std::env::set_var("EB_CLICK_ASSERT", "1");
        let before = CLICK_FAILURES.load(Ordering::SeqCst);
        assert_click_observation("chip[0]", "composer=\"definitely not the chip text\"");
        assert_eq!(CLICK_FAILURES.load(Ordering::SeqCst), before + 1);
        std::env::remove_var("EB_CLICK_ASSERT");
    }

    #[test]
    fn webview_host_observation_keeps_the_panel_needles() {
        let observed = detail_observation(true, 12, 2, None, None, true);
        assert!(observed.contains("host=webview"));
        assert!(!observed.contains("file="));
        assert!(!native_editor_needle_applies(&observed, "file=\"demo.py\""));
        assert!(!native_editor_needle_applies(
            &observed,
            "code scroll 1 of 2 wide"
        ));
        assert!(native_editor_needle_applies(
            &observed,
            "detail visible=true"
        ));
        assert!(native_editor_needle_applies(&observed, "tabs=2"));

        let native = detail_observation(
            true,
            12,
            2,
            Some("demo.py"),
            Some("code scroll 10 of 20 wide"),
            false,
        );
        assert!(native.contains("file=\"demo.py\""));
        assert!(native.contains("code scroll 10 of 20 wide"));
        assert!(!native.contains("host=webview"));
        assert!(native_editor_needle_applies(&native, "file=\"demo.py\""));

        // The host flag does not hide a file label that is still on screen.
        let still_native = detail_observation(
            true,
            0,
            1,
            Some("notes.md"),
            Some("code scroll 1 of 2 wide"),
            true,
        );
        assert!(still_native.contains("file=\"notes.md\""));
        assert!(!still_native.contains("host=webview"));
    }
}
