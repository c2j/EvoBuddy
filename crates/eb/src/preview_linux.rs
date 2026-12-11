//! Opt-in XEmbed host for `EB_PREVIEW=webview` on Linux.
//!
//! The helper is compiled into this binary and extracted on first use. It
//! dlopens the system WebKitGTK and accepts only 2.28. This process does not
//! link libwebkit and does not set `GDK_BACKEND`.
//!
//! One `Host` slot per `SurfaceKey`: the artifact preview plus one slot per
//! workbench plugin. Only `ArtifactPreview` has a native fallback; a
//! workbench embed failure is reported to stderr and the slot stays dead.

use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::io::{BufRead, BufReader, Write};
use std::path::PathBuf;
use std::process::{Child, ChildStdin, Command, Stdio};
use std::rc::Rc;

use gtk::prelude::*;

use crate::preview_host::SurfaceKey;
use crate::preview_optin::{forward_helper_env, helper_im_module, refuse_reason};

struct Host {
    socket: gtk::Socket,
    stdin: Option<ChildStdin>,
    pid: Option<u32>,
    plug_id: Option<i32>,
    adopted: bool,
    failed: bool,
    started: bool,
    visible: bool,
    plugged: bool,
}

thread_local! {
    static HOST: RefCell<HashMap<SurfaceKey, Host>> = RefCell::new(HashMap::new());
    static FALLBACK: RefCell<Option<String>> = const { RefCell::new(None) };
    static LATE: RefCell<Option<Rc<dyn Fn()>>> = const { RefCell::new(None) };
    static TIMEOUT_ARMED: RefCell<HashSet<SurfaceKey>> = const { RefCell::new(HashSet::new()) };
}

const HELPER_BYTES: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/eb-preview-helper"));

pub fn set_late_fallback(handler: Rc<dyn Fn()>) {
    LATE.with(|slot| *slot.borrow_mut() = Some(handler));
}

pub fn take_fallback() -> Option<String> {
    FALLBACK.with(|slot| slot.borrow_mut().take())
}

pub fn attach(key: SurfaceKey, socket: gtk::Socket) {
    let added_key = key.clone();
    socket.connect_plug_added(move |_| {
        HOST.with(|slot| {
            if let Some(host) = slot.borrow_mut().get_mut(&added_key) {
                host.adopted = true;
            }
        });
    });
    let removed_key = key.clone();
    socket.connect_plug_removed(move |_| {
        fail(&removed_key, "preview plug was removed. Showing the native view");
        true
    });
    // Quitting destroys the socket. Stop the helper without treating that as
    // an embed failure, or the exit path prints a fallback line.
    let destroy_key = key.clone();
    socket.connect_destroy(move |_| stop_helper(&destroy_key));
    HOST.with(|slot| {
        slot.borrow_mut().insert(
            key,
            Host {
                socket,
                stdin: None,
                pid: None,
                plug_id: None,
                adopted: false,
                failed: false,
                started: false,
                visible: false,
                plugged: false,
            },
        );
    });
}

pub fn present(key: &SurfaceKey) {
    let attached = HOST.with(|slot| slot.borrow().contains_key(key));
    if !attached {
        return;
    }
    HOST.with(|slot| {
        if let Some(host) = slot.borrow_mut().get_mut(key) {
            host.visible = true;
        }
    });
    if failed(key) || adopted(key) {
        return;
    }
    if started(key) {
        adopt_pending(key);
        return;
    }
    if !display_is_x11() {
        fail(
            key,
            "Linux CodeMirror verification needs an X11 display (GDK_BACKEND=x11 EB_PREVIEW=webview). Showing the native view",
        );
        return;
    }
    let Some(url) = crate::preview_host::surface_url(key) else {
        fail(key, "preview server did not start. Showing the native view");
        return;
    };
    if url.contains('\n') || url.contains('\r') {
        fail(key, "preview url was rejected. Showing the native view");
        return;
    }
    match spawn_helper(key, &url) {
        Ok(()) => arm_timeout(key.clone()),
        Err(error) => fail(
            key,
            &format!("preview helper did not start ({error}). Showing the native view"),
        ),
    }
}

pub fn dismiss(key: &SurfaceKey) {
    HOST.with(|slot| {
        if let Some(host) = slot.borrow_mut().get_mut(key) {
            host.visible = false;
        }
    });
}

pub fn wake(key: &SurfaceKey) {
    HOST.with(|slot| {
        let mut hosts = slot.borrow_mut();
        let Some(host) = hosts.get_mut(key) else {
            return;
        };
        if !host.adopted || !host.visible {
            return;
        }
        if let Some(stdin) = host.stdin.as_mut() {
            let _ = stdin.write_all(b"WAKE\n");
            let _ = stdin.flush();
        }
    });
}

pub fn retry_present(key: &SurfaceKey) {
    if !visible(key) || failed(key) || adopted(key) {
        return;
    }
    adopt_pending(key);
}

fn visible(key: &SurfaceKey) -> bool {
    HOST.with(|slot| {
        slot.borrow()
            .get(key)
            .is_some_and(|host| host.visible)
    })
}

fn failed(key: &SurfaceKey) -> bool {
    HOST.with(|slot| {
        slot.borrow()
            .get(key)
            .is_some_and(|host| host.failed)
    })
}

fn adopted(key: &SurfaceKey) -> bool {
    HOST.with(|slot| {
        slot.borrow()
            .get(key)
            .is_some_and(|host| host.adopted)
    })
}

fn started(key: &SurfaceKey) -> bool {
    HOST.with(|slot| {
        slot.borrow()
            .get(key)
            .is_some_and(|host| host.started)
    })
}

fn display_is_x11() -> bool {
    gtk::gdk::Display::default()
        .map(|display| display.type_().name() == "GdkX11Display")
        .unwrap_or(false)
}

/// Whether the XEmbed path can work at all: the host must itself be on an
/// X11 display (native X11 or XWayland). A pure-Wayland host cannot parent
/// an X11 `gtk::Socket`, so callers should show the honest notice instead
/// of packing a socket that can never adopt a plug (§4.4 strategy L1/L2).
pub fn x11_display() -> bool {
    display_is_x11()
}

fn arm_timeout(key: SurfaceKey) {
    let fresh = TIMEOUT_ARMED.with(|cell| cell.borrow_mut().insert(key.clone()));
    if !fresh {
        return;
    }
    gtk::glib::timeout_add_local_once(std::time::Duration::from_secs(8), move || {
        if started(&key) && !adopted(&key) && !failed(&key) {
            fail(
                &key,
                "preview helper did not embed within 8s. Showing the native view",
            );
        }
    });
}

fn spawn_helper(key: &SurfaceKey, url: &str) -> std::io::Result<()> {
    let path = helper_path()?;
    let mut child = Command::new(&path)
        .env_clear()
        .envs(helper_env())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit())
        .spawn()?;
    let pid = child.id();
    let Some(mut stdin) = child.stdin.take() else {
        let _ = child.kill();
        return Err(std::io::Error::other("helper stdin was missing"));
    };
    let Some(stdout) = child.stdout.take() else {
        let _ = child.kill();
        return Err(std::io::Error::other("helper stdout was missing"));
    };
    if stdin
        .write_all(format!("PLUG_URL {url}\n").as_bytes())
        .and_then(|()| stdin.flush())
        .is_err()
    {
        let _ = child.kill();
        return Err(std::io::Error::other(
            "helper did not accept the preview url",
        ));
    }
    let key = key.clone();
    HOST.with(|slot| {
        if let Some(host) = slot.borrow_mut().get_mut(&key) {
            host.stdin = Some(stdin);
            host.pid = Some(pid);
            host.started = true;
        }
    });
    std::thread::spawn(move || read_helper(key, stdout, child));
    Ok(())
}

fn helper_env() -> Vec<(String, String)> {
    let mut env: Vec<(String, String)> = std::env::vars()
        .filter(|(key, _)| forward_helper_env(key))
        .collect();
    env.push(("GDK_BACKEND".to_string(), "x11".to_string()));
    if let Some(module) = helper_im_module(std::env::var("GTK_IM_MODULE").ok().as_deref()) {
        env.push(("GTK_IM_MODULE".to_string(), module.to_string()));
    }
    env
}

fn helper_path() -> std::io::Result<PathBuf> {
    let uid = unsafe { libc::geteuid() };
    let dir = std::env::temp_dir().join(format!("evobuddy-preview-{uid}"));
    std::fs::create_dir_all(&dir)?;
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700))?;
    let path = dir.join("eb-preview-helper");
    if std::fs::read(&path).unwrap_or_default().as_slice() != HELPER_BYTES {
        let tmp = dir.join("eb-preview-helper.tmp");
        std::fs::write(&tmp, HELPER_BYTES)?;
        std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o700))?;
        std::fs::rename(&tmp, &path)?;
    }
    Ok(path)
}

fn read_helper(key: SurfaceKey, stdout: std::process::ChildStdout, mut child: Child) {
    let reader = BufReader::new(stdout);
    for line in reader.lines() {
        let Ok(line) = line else {
            break;
        };
        let line = line.trim().to_string();
        if line.is_empty() {
            continue;
        }
        let line_key = key.clone();
        gtk::glib::idle_add_once(move || on_helper_line(&line_key, &line));
    }
    let status = child.wait();
    gtk::glib::idle_add_once(move || on_helper_exit(&key, status));
}

fn on_helper_line(key: &SurfaceKey, line: &str) {
    if let Some(id) = line.strip_prefix("PLUG ") {
        match id.trim().parse::<i32>() {
            Ok(id) if id > 0 => {
                HOST.with(|slot| {
                    if let Some(host) = slot.borrow_mut().get_mut(key) {
                        host.plug_id = Some(id);
                    }
                });
                adopt_pending(key);
            }
            _ => fail(
                key,
                "preview helper reported a plug id of 0. Showing the native view",
            ),
        }
        return;
    }
    if line.starts_with("REFUSE") {
        fail(key, &refuse_reason(line));
        return;
    }
    if line == "CRASHED" {
        fail(key, "preview web process crashed. Showing the native view");
    }
}

fn on_helper_exit(key: &SurfaceKey, status: std::io::Result<std::process::ExitStatus>) {
    if failed(key) {
        return;
    }
    if adopted(key) {
        let code = status.ok().and_then(|status| status.code());
        if code == Some(0) {
            return;
        }
        fail(key, "preview helper exited. Showing the native view");
        return;
    }
    fail(key, "preview helper exited before it embedded. Showing the native view");
}

fn adopt_pending(key: &SurfaceKey) {
    if failed(key) || adopted(key) {
        return;
    }
    let (socket, id) = HOST.with(|slot| {
        let host = slot.borrow();
        let Some(host) = host.get(key) else {
            return (None, None);
        };
        (Some(host.socket.clone()), host.plug_id)
    });
    let (Some(socket), Some(id)) = (socket, id) else {
        return;
    };
    if socket.window().is_none() {
        socket.realize();
    }
    if socket.window().is_none() {
        return;
    }
    let plugged = HOST.with(|slot| {
        slot.borrow()
            .get(key)
            .is_some_and(|host| host.plugged)
    });
    if !plugged {
        gtk::gdk::error_trap_push();
        socket.add_id(id as gtk::xlib::Window);
        gtk::gdk::flush();
        let trap = gtk::gdk::error_trap_pop();
        HOST.with(|slot| {
            if let Some(host) = slot.borrow_mut().get_mut(key) {
                host.plugged = true;
            }
        });
        if trap != 0 {
            fail(key, "preview socket rejected the plug. Showing the native view");
            return;
        }
    }
    if socket.plug_window().is_some() {
        HOST.with(|slot| {
            if let Some(host) = slot.borrow_mut().get_mut(key) {
                host.adopted = true;
            }
        });
    }
}

fn stop_helper(key: &SurfaceKey) {
    let _ = mark_failed_and_kill(key);
}

fn mark_failed_and_kill(key: &SurfaceKey) -> bool {
    HOST.with(|slot| {
        let mut hosts = slot.borrow_mut();
        let Some(host) = hosts.get_mut(key) else {
            return true;
        };
        if host.failed {
            return false;
        }
        host.failed = true;
        if let Some(pid) = host.pid.take() {
            let _ = unsafe { libc::kill(pid as i32, libc::SIGTERM) };
        }
        true
    })
}

/// Artifact failures go through the native fallback path; workbench failures
/// only kill the helper and log.
fn fail(key: &SurfaceKey, message: &str) {
    if mark_failed_and_kill(key) && *key == SurfaceKey::ArtifactPreview {
        FALLBACK.with(|slot| {
            if slot.borrow().is_none() {
                *slot.borrow_mut() = Some(message.to_string());
            }
        });
        gtk::glib::idle_add_once(|| {
            LATE.with(|slot| {
                if let Some(handler) = slot.borrow().as_ref().cloned() {
                    handler();
                }
            });
        });
    } else if *key != SurfaceKey::ArtifactPreview {
        eprintln!("[evobuddy] {message}");
    }
}
