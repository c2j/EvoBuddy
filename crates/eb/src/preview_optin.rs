//! Which processes try the web preview.
//!
//! A landed host (macOS, Windows, Linux) uses the web view unless
//! `EB_PREVIEW=native`. `EB_PREVIEW=webview` selects it explicitly. Any other
//! value follows the host. A Linux failure sticks to the text view until the
//! process exits; the next launch tries the web view again.

/// `true` when this process should try the web preview.
pub(crate) fn webview_default_for(host_landed: bool, eb_preview: Option<&str>) -> bool {
    match eb_preview {
        Some("native") => false,
        Some("webview") => true,
        _ => host_landed,
    }
}

/// Environment variables copied into the helper. The bundle loader path and
/// the bundle immodule cache stay behind: a child that inherits them loads
/// the packaged GTK and exits before `main`.
///
/// The `WEBKIT_` name is the opt-out for the helper's own default (see
/// `preview_helper_linux.c`): without it here, a host that sets
/// `WEBKIT_DISABLE_COMPOSITING_MODE=0` could never get accelerated
/// compositing back, because the helper starts with a cleared environment.
pub(crate) fn forward_helper_env(key: &str) -> bool {
    matches!(
        key,
        "DISPLAY"
            | "XAUTHORITY"
            | "HOME"
            | "USER"
            | "LOGNAME"
            | "LANG"
            | "LC_ALL"
            | "LC_CTYPE"
            | "LC_MESSAGES"
            | "DBUS_SESSION_BUS_ADDRESS"
            | "XMODIFIERS"
            | "XDG_RUNTIME_DIR"
            | "GTK_MODULES"
            | "GDK_SCALE"
            | "GDK_DPI_SCALE"
            | "WEBKIT_DISABLE_COMPOSITING_MODE"
    )
}


/// fcitx and ibus stay on the system XIM server. Anything else is left unset
/// so the helper does not load an immodule out of the bundle.
pub(crate) fn helper_im_module(gtk_im: Option<&str>) -> Option<&'static str> {
    match gtk_im {
        Some("fcitx" | "fcitx5" | "ibus" | "xim") => Some("xim"),
        _ => None,
    }
}

/// The web preview accepts the target desktop's WebKitGTK floor, 2.28, and
/// anything newer. The helper enforces this in C; 2.26 and below stay refused.
/// The function stays for the policy tests.
#[cfg_attr(not(test), allow(dead_code))]
pub(crate) fn webkit_version_ok(major: u32, minor: u32, _micro: u32) -> bool {
    major > 2 || (major == 2 && minor >= 28)
}

/// Map a helper `REFUSE` line to the stderr reason. The line never carries
/// the preview token.
pub(crate) fn refuse_reason(line: &str) -> String {
    if let Some(version) = line.strip_prefix("REFUSE webkit ") {
        let version = version.trim();
        format!(
            "system WebKitGTK is {version}; Linux CodeMirror preview needs WebKitGTK 2.28 or newer. Showing the native view"
        )
    } else if line.starts_with("REFUSE webkit-missing") {
        "system WebKitGTK was not found. Showing the native view".to_string()
    } else if line.starts_with("REFUSE gtk_init") {
        "preview helper could not open an X11 display. Showing the native view".to_string()
    } else if line.starts_with("REFUSE plug-id") {
        "preview helper did not create a plug window. Showing the native view".to_string()
    } else {
        "preview helper refused to start. Showing the native view".to_string()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn webview_follows_the_landed_host_unless_the_env_overrides_it() {
        assert!(webview_default_for(false, Some("webview")));
        assert!(!webview_default_for(false, None));
        assert!(!webview_default_for(false, Some("native")));
        assert!(!webview_default_for(false, Some("1")));
        assert!(!webview_default_for(true, Some("native")));
        assert!(webview_default_for(true, None));
    }

    #[test]
    fn the_helper_does_not_inherit_the_bundle_loader_path() {
        assert!(!forward_helper_env("LD_LIBRARY_PATH"));
        assert!(!forward_helper_env("GTK_IM_MODULE_FILE"));
        assert!(!forward_helper_env("GTK_EXE_PREFIX"));
        assert!(!forward_helper_env("GDK_PIXBUF_MODULE_FILE"));
        assert!(!forward_helper_env("FONTCONFIG_FILE"));
        assert!(forward_helper_env("DISPLAY"));
        assert!(forward_helper_env("XMODIFIERS"));
        assert!(forward_helper_env("DBUS_SESSION_BUS_ADDRESS"));
        assert!(forward_helper_env("GDK_SCALE"));
        assert!(forward_helper_env("GDK_DPI_SCALE"));
        assert!(forward_helper_env("WEBKIT_DISABLE_COMPOSITING_MODE"));
        assert!(!forward_helper_env("WEBKIT_DISABLE_DMABUF_RENDERER"));

        assert!(!forward_helper_env("GSETTINGS_SCHEMA_DIR"));
        assert!(!forward_helper_env("GTK_PATH"));
        assert!(!forward_helper_env("GTK_DATA_PREFIX"));
        assert!(!forward_helper_env("GIO_MODULE_DIR"));
    }

    #[test]
    fn fcitx_and_ibus_use_system_xim() {
        assert_eq!(helper_im_module(Some("fcitx")), Some("xim"));
        assert_eq!(helper_im_module(Some("fcitx5")), Some("xim"));
        assert_eq!(helper_im_module(Some("ibus")), Some("xim"));
        assert_eq!(helper_im_module(Some("xim")), Some("xim"));
        assert_eq!(helper_im_module(None), None);
        assert_eq!(helper_im_module(Some("cedilla")), None);
    }

    #[test]
    fn webkit_228_is_the_floor_and_newer_is_accepted() {
        assert!(webkit_version_ok(2, 28, 1));
        assert!(webkit_version_ok(2, 28, 0));
        assert!(webkit_version_ok(2, 38, 6));
        assert!(webkit_version_ok(2, 40, 0));
        assert!(webkit_version_ok(3, 0, 0));
        assert!(!webkit_version_ok(2, 26, 4));
        assert!(!webkit_version_ok(1, 28, 1));
    }

    #[test]
    fn refuse_lines_do_not_need_the_token() {
        let reason = refuse_reason("REFUSE webkit 2.38.6");
        assert!(reason.contains("2.38.6"));
        assert!(reason.contains("2.28"));
        assert!(refuse_reason("REFUSE webkit-missing").contains("not found"));
        assert!(refuse_reason("REFUSE gtk_init").contains("X11"));
    }
}
