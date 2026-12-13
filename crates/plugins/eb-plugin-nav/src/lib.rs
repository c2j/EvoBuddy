//! The sidebar's navigation rows.
//!
//! Measured: four 255x32 buttons, the first one active. The rows are a plugin's
//! declaration, not the host's: a build that adds a screen contributes a row
//! and the sidebar grows, with no host change.
//!
//! Deviation from the capture: the "Assistant" row is omitted. It had no
//! screen behind it and only ever showed "This screen is not built yet", so
//! the row was removed rather than left as a dead end.

use eb_api::contrib::{self, NavRow};
use eb_api::{EbPlugin, Ui};

pub struct NavPlugin;

/// The capture's rows minus the unbuilt Assistant entry, in capture order,
/// plus the Plugins row this build ships. `unbuilt_route` is the name the UI
/// shows for a row whose screen has not been built (the host derives its
/// "not in this build" behaviour from the route, not from the row).
const ROWS: [NavRow; 5] = [
    NavRow { glyph: "+", label: "New Task", badge: "", unbuilt_route: "" },
    NavRow {
        glyph: "▦",
        label: "Experts · Skills · Connectors",
        badge: "",
        unbuilt_route: "Experts · Skills · Connectors",
    },
    NavRow { glyph: "◻", label: "Scheduled", badge: "", unbuilt_route: "Scheduled" },
    NavRow { glyph: "▤", label: "Library", badge: "", unbuilt_route: "Library" },
    // The out-of-process plugin page: enable/disable, rescan, unload (spec §2.7).
    NavRow { glyph: "▧", label: "插件", badge: "", unbuilt_route: "Plugins" },
];

impl EbPlugin for NavPlugin {
    fn id(&self) -> &'static str {
        "nav"
    }

    fn mount(&self, ui: &Ui) -> Result<(), eb_api::CordisError> {
        for row in ROWS {
            contrib::nav_row(ui, row);
        }
        Ok(())
    }
}
