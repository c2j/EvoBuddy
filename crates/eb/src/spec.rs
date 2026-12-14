//! Every measured number and every string the shell is built from.
//!
//! Geometry comes from a live CDP capture of the product (see
//! `docs/ui-spec/ui-spec.md` §4.3 for the welcome screen and §4.4 for the
//! task/conversation screen). Keeping the numbers in one file means the layout
//! can be diffed against the capture instead of re-derived by eye.
//!
//! All values are CSS pixels. The capture is at DPR 2, so its device-pixel
//! `bounds` were halved; computed styles were already CSS px and were not
//! touched.
//!
//! Several literals below are recorded but not yet consumed — they document
//! measurements the build does not act on (a gradient size, a pane width that
//! is currently implied by its neighbours). Warning about that would train the
//! reader to ignore warnings.
#![allow(dead_code)]

// Generated metric tokens (spacing/radius/type). Colours live in the generated
// `@define-color` CSS; GTK3 has no numeric variables, so these constants are the
// equivalent for widget spacing, margins and generated CSS.
include!(concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/../../docs/ui-spec/gtk/tokens-metrics.rs"
));

/// Application id — the reverse-DNS name GTK uses for window grouping.
pub const APP_ID: &str = "com.evobuddy.app";
/// Product name. Nothing in the UI may say "WorkBuddy" (see ui-spec §9).
pub const APP_NAME: &str = "EvoBuddy";
/// Version shown in the sidebar, taken from the workspace version at
/// compile time so it can never drift from Cargo.toml again.
pub const APP_VERSION: &str = concat!("v", env!("CARGO_PKG_VERSION"));

// ------------------------------------------------------------ window shell

/// Measured: the client area is 1440x868 (the `office` window is 1440x900 minus
/// a 32px macOS title bar).
pub const WINDOW_WIDTH: i32 = 1440;
pub const WINDOW_HEIGHT: i32 = 868;

/// Measured: sidebar 280, conversation pane 580, artifact panel 579, with a 4px
/// sash on each side of the conversation pane.
pub const SIDEBAR_WIDTH: i32 = 280;
pub const CONVERSATION_WIDTH: i32 = 580;
pub const SASH: i32 = spacing::SPACING_2;

/// Measured: with no artifact open the content pane is 1160 wide and the
/// landing column inside it is 800.
pub const CONTENT_WIDTH: i32 = 1160;
pub const COLUMN_WIDTH: i32 = 800;

/// Fixed blocks the CI assertions pin down. The welcome card is the 800-wide
/// column; its 142px height is the implementation value (the product's 144 is
/// ui-spec §10-4). The conversation card's 531 is the measured 532 minus the
/// 1px sash compromise (ui-spec §10-13); the artifact pane stays at 579.
pub const WELCOME_CARD_WIDTH: i32 = COLUMN_WIDTH;
pub const WELCOME_CARD_HEIGHT: i32 = 144;
pub const CHIPS_WIDTH: i32 = COLUMN_WIDTH;
pub const CHIPS_HEIGHT: i32 = 32;
pub const CHAT_CARD_WIDTH: i32 = 531;
/// Product 784 with the artifact panel closed, minus the same 1px sash
/// compromise as the open card.
pub const CHAT_CARD_WIDTH_CLOSED: i32 = 783;
pub const CHAT_CARD_HEIGHT: i32 = 134;
pub const DETAIL_WIDTH: i32 = 579;

/// The artifact panel's share at the captured 1440 width (ui-spec §4.4):
/// 1440 − 280 sidebar − 580 conversation. The panel keeps this width when the
/// window grows; the conversation column absorbs the slack, because the
/// product's message column is centred and the panel is a fixed reading pane.
pub const ARTIFACT_PANEL_WIDTH: i32 = WINDOW_WIDTH - SIDEBAR_WIDTH - CONVERSATION_WIDTH;

/// Narrow-window floors (invented; ui-spec §10-31). The panel's close, tab,
/// expand and side/embed buttons live in its own header, so a panel squeezed to
/// a few pixels cannot be dismissed from inside: below the 1440 baseline the
/// panel keeps its live content minimum (measured from `detail.root`, 332px with
/// a two-file tab strip) and the conversation column gives way first. This is
/// where the conversation stops giving, and it is a guard rather than a state a
/// user reaches — GTK clamps the window itself to 1082px (280 sidebar + 470
/// conversation + 332 panel), which is above `CONVERSATION_MIN_WIDTH`.
pub const CONVERSATION_MIN_WIDTH: i32 = 240;

/// Measured: with the artifact panel open the conversation pane is 580 and its
/// message column 500 (40px gutters); with the panel closed the column grows to
/// 752 (M2.1, ui-spec §5.3). The artifact pane pads its body by 24px vertically.
pub const MESSAGE_WIDTH: i32 = 500;
pub const MESSAGE_WIDTH_CLOSED: i32 = 752;
pub const MESSAGE_GUTTER: i32 = spacing::SPACING_9;
/// Measured conversation input area (padding 24, card 784) with no artifact;
/// with the panel open the pane itself is 580 and the card 532/531.
pub const CHAT_INPUT_AREA_WIDTH_CLOSED: i32 = 832;

/// The workbench chat drawer's width band (§3.4). The two ends are not one band:
///
/// - `CHAT_DRAWER_WIDTH_MAX` is the cap a *mounted* drawer asks for, and
///   `chat_drawer_width` can return less than it (and less than the rest width)
///   when the pane is narrow, because the half-pane clamp wins.
/// - `CHAT_DRAWER_REST_WIDTH` is what the drawer asks for while it holds nothing,
///   i.e. before a plugin mounts and after the conversation goes back to the
///   stack. It is not a lower bound on the mounted width.
///
/// Both ends are measured on the compact composer (`Composer::set_compact`)
/// rather than invented: 395 is the narrowest the conversation column can be drawn
/// with every picker still visible, 557 is the width it asks for at the captured
/// 1440 window. The cap also keeps a plugin the majority of its own pane, which a
/// `size_request` alone cannot do because GTK3 reads a request as a minimum and has
/// no max-width — the mount leg asserts the allocation the drawer actually got
/// instead of trusting either end.
pub const CHAT_DRAWER_REST_WIDTH: i32 = 420;
pub const CHAT_DRAWER_WIDTH_MAX: i32 = 560;

// ------------------------------------------------------------- welcome page

/// Hero top at y=127, content body starting at y=64.
pub const HERO_TOP_GAP: i32 = 63;
/// Hero ends at 169, the segmented control starts at 185.
pub const HERO_TO_SEGMENTED: i32 = 16;
/// Segmented control ends at 221, the composer starts at 285.
pub const SEGMENTED_TO_COMPOSER: i32 = 64;
/// Measured `cr-input-editor-host`.
pub const WELCOME_EDITOR_HEIGHT: i32 = 76;
/// Measured `wb-home-composer__below-input`.
pub const BELOW_INPUT_HEIGHT: i32 = 236;

// -------------------------------------------------------- conversation page

/// Measured `wb-home-route__input` equivalent: the conversation composer's
/// editor is 64 tall inside a 134-tall card, and the AI notice below it is 34.
pub const CHAT_EDITOR_HEIGHT: i32 = 66;
pub const CHAT_INPUT_CARD_HEIGHT: i32 = 134;
pub const CHAT_NOTICE_HEIGHT: i32 = 34;
pub const CHAT_INPUT_AREA_HEIGHT: i32 = 168;
/// Measured `cr-frame` vertical padding around every message.
pub const MESSAGE_FRAME_PAD: i32 = spacing::SPACING_5;

// -------------------------------------------------------------------- copy
//
// The product's own strings are deliberately not reproduced. These stand in at
// roughly the right length so the layout stays verifiable, and are EvoBuddy's
// own wording. Content copy — dropdown menus, pill labels, editor hints, the
// scenario chips, the nav rows, the "not in this build" notices — is
// contributed by plugins (see crates/plugins); what remains here is the shell
// chrome the host renders directly.

pub const HERO: &str = APP_NAME;
pub const EMPTY_TITLE: &str = "No tasks yet";
pub const EMPTY_BODY: &str = "Start a new task and it will show up here.";
pub const NOTICE: &str = "AI-generated content may be inaccurate. Please verify.";
/// Measured: 12px at rgba(0,0,0,.3), centred, 8px padding, in the conversation.
pub const CHAT_NOTICE: &str = "Content generated by AI. Please verify important information.";
