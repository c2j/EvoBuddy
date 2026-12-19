//! Account identity mount point: the single resolver for the sidebar's
//! placeholder / unverified-plugin-profile / conflict states.
//!
//! Trust layers (`docs/design/identity-mount-decision.md` §1):
//!   * **P (placeholder)** — `"E"` + `"EvoBuddy User"`.
//!   * **U (unverified plugin profile)** — a plugin's `identity.json` claim,
//!     shown only after the user confirms that exact declaration fingerprint.
//!   * **C (conflict)** — two or more enabled plugins have valid declarations;
//!     no automatic winner exists, only an explicit user action (adopt one, or
//!     disable/unload the others).
//!   * **V (host-verified)** — reserved in the state enum; this phase has no
//!     producer (sign-in lives in a later wave).
//!
//! All state transitions happen under one mutex in `Resolver`. A resolution
//! samples the enabled/registered set, reads each enabled plugin's declaration
//! (bounded to 4 KiB, no symlink following), compares confirmations, updates
//! revocation/generation state, and produces the view — in one critical
//! section. Rendered views carry the generation they were produced at; a
//! widget never paints a view whose generation is stale.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, OnceLock};

use serde::de::{IgnoredAny, MapAccess, SeqAccess, Visitor};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::identity_unicode::{
    first_grapheme, grapheme_count, is_nfc, nfc, strip_format_controls,
    uppercase_first_grapheme,
};

#[allow(dead_code)]
pub const IDENTITY_FILE: &str = "identity.json";
pub const MAX_DECLARATION_BYTES: u64 = 4096;
pub const MAX_PROVIDER_CHARS: usize = 32;
pub const MAX_DISPLAY_NAME_GRAPHEMES: usize = 64;
pub const MAX_LOGIN_CHARS: usize = 128;
const STATE_FILE: &str = "identity-state.json";
const SCHEMA_VERSION: u64 = 1;
const MAX_AUDIT_RECORDS: usize = 512;

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct Claim {
    pub provider: String,
    pub display_name: String,
    pub login: String,
}

/// Canonical declaration fingerprint: SHA-256 over compact UTF-8 JSON with
/// alphabetically ordered keys (`display_name`, `login`, `provider`) and
/// NFC-normalized values. Lowercase hex.
pub fn fingerprint(claim: &Claim) -> String {
    #[derive(Serialize)]
    struct Canonical<'a> {
        display_name: &'a str,
        login: &'a str,
        provider: &'a str,
    }
    let display_name = nfc(&claim.display_name);
    let login = nfc(&claim.login);
    let provider = nfc(&claim.provider);
    let encoded = serde_json::to_string(&Canonical {
        display_name: &display_name,
        login: &login,
        provider: &provider,
    })
    .unwrap_or_default();
    let digest = Sha256::digest(encoded.as_bytes());
    let mut hex = String::with_capacity(64);
    for byte in digest {
        use fmt::Write as _;
        let _ = write!(&mut hex, "{byte:02x}");
    }
    hex
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RejectReason {
    Missing,
    Symlink,
    NotRegularFile,
    TooLarge,
    InvalidUtf8,
    Empty,
    InvalidJson,
    InvalidField(&'static str),
    ProviderLength,
    ProviderCharset,
    DisplayNameEmpty,
    DisplayNameTooLong,
    DisplayNameControl,
    DisplayNameNotNfc,
    LoginEmpty,
    LoginTooLong,
    LoginControl,
    LoginNotNfc,
    InvalidPluginId,
    Io(i32),
}

impl RejectReason {
    pub fn code(&self) -> &'static str {
        match self {
            RejectReason::Missing => "missing",
            RejectReason::Symlink => "symlink",
            RejectReason::NotRegularFile => "not-regular-file",
            RejectReason::TooLarge => "too-large",
            RejectReason::InvalidUtf8 => "invalid-utf8",
            RejectReason::Empty => "empty",
            RejectReason::InvalidJson => "invalid-json",
            RejectReason::InvalidField(_) => "invalid-field",
            RejectReason::ProviderLength => "provider-too-long",
            RejectReason::ProviderCharset => "provider-charset",
            RejectReason::DisplayNameEmpty => "display-name-empty",
            RejectReason::DisplayNameTooLong => "display-name-too-long",
            RejectReason::DisplayNameControl => "display-name-control",
            RejectReason::DisplayNameNotNfc => "display-name-not-nfc",
            RejectReason::LoginEmpty => "login-empty",
            RejectReason::LoginTooLong => "login-too-long",
            RejectReason::LoginControl => "login-control",
            RejectReason::LoginNotNfc => "login-not-nfc",
            RejectReason::InvalidPluginId => "invalid-plugin-id",
            RejectReason::Io(_) => "io-error",
        }
    }

    pub fn describe(&self) -> String {
        match self {
            RejectReason::Missing => "identity.json is missing".to_string(),
            RejectReason::Symlink => "identity.json is a symlink or escapes through one".to_string(),
            RejectReason::NotRegularFile => "identity.json is not a regular file".to_string(),
            RejectReason::TooLarge => format!("identity.json exceeds {MAX_DECLARATION_BYTES} bytes"),
            RejectReason::InvalidUtf8 => "identity.json is not valid UTF-8".to_string(),
            RejectReason::Empty => "identity.json is empty".to_string(),
            RejectReason::InvalidJson => "identity.json is not valid JSON".to_string(),
            RejectReason::InvalidField(what) => format!("identity.json has {what}"),
            RejectReason::ProviderLength => {
                format!("provider must be 1..={MAX_PROVIDER_CHARS} characters")
            }
            RejectReason::ProviderCharset => {
                "provider must match [A-Za-z0-9_.-]".to_string()
            }
            RejectReason::DisplayNameEmpty => "display_name must not be empty".to_string(),
            RejectReason::DisplayNameTooLong => {
                format!("display_name exceeds {MAX_DISPLAY_NAME_GRAPHEMES} grapheme clusters")
            }
            RejectReason::DisplayNameControl => {
                "display_name contains a control character".to_string()
            }
            RejectReason::DisplayNameNotNfc => "display_name is not NFC".to_string(),
            RejectReason::LoginEmpty => "login must not be empty".to_string(),
            RejectReason::LoginTooLong => {
                format!("login exceeds {MAX_LOGIN_CHARS} characters")
            }
            RejectReason::LoginControl => "login contains a control character".to_string(),
            RejectReason::LoginNotNfc => "login is not NFC".to_string(),
            RejectReason::InvalidPluginId => "plugin id is not a valid identity key".to_string(),
            RejectReason::Io(errno) => format!("identity.json could not be opened (errno {errno})"),
        }
    }
}

impl fmt::Display for RejectReason {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.describe())
    }
}

/// Declarations are strict: `provider`, `display_name` and `login` are
/// required strings; avatar-like keys are recognised and ignored without
/// interpreting their values; any other key is rejected.
struct RawDeclaration {
    provider: String,
    display_name: String,
    login: String,
}

/// Structured result of the declaration's custom `Deserialize`. Syntax errors
/// still surface through `serde_json::Error` (mapped to `InvalidJson`), while
/// every field-level rejection is classified by our own code and carried as a
/// `RejectReason` instead of matching serde's error message text (#84).
enum DeclarationParse {
    RootNotObject,
    Classified(Result<RawDeclaration, RejectReason>),
}

impl<'de> Deserialize<'de> for DeclarationParse {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        deserializer.deserialize_any(DeclarationVisitor)
    }
}

struct DeclarationVisitor;

impl<'de> Visitor<'de> for DeclarationVisitor {
    type Value = DeclarationParse;

    fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("a JSON object")
    }

    fn visit_bool<E>(self, _value: bool) -> Result<Self::Value, E> {
        Ok(DeclarationParse::RootNotObject)
    }

    fn visit_i64<E>(self, _value: i64) -> Result<Self::Value, E> {
        Ok(DeclarationParse::RootNotObject)
    }

    fn visit_u64<E>(self, _value: u64) -> Result<Self::Value, E> {
        Ok(DeclarationParse::RootNotObject)
    }

    fn visit_f64<E>(self, _value: f64) -> Result<Self::Value, E> {
        Ok(DeclarationParse::RootNotObject)
    }

    fn visit_str<E>(self, _value: &str) -> Result<Self::Value, E>
    where
        E: serde::de::Error,
    {
        Ok(DeclarationParse::RootNotObject)
    }

    fn visit_string<E>(self, _value: String) -> Result<Self::Value, E>
    where
        E: serde::de::Error,
    {
        Ok(DeclarationParse::RootNotObject)
    }

    fn visit_unit<E>(self) -> Result<Self::Value, E> {
        Ok(DeclarationParse::RootNotObject)
    }

    fn visit_none<E>(self) -> Result<Self::Value, E> {
        Ok(DeclarationParse::RootNotObject)
    }

    fn visit_seq<A>(self, mut seq: A) -> Result<Self::Value, A::Error>
    where
        A: SeqAccess<'de>,
    {
        while seq.next_element::<IgnoredAny>()?.is_some() {}
        Ok(DeclarationParse::RootNotObject)
    }

    fn visit_map<A>(self, mut map: A) -> Result<Self::Value, A::Error>
    where
        A: MapAccess<'de>,
    {
        let mut entries = Vec::new();
        while let Some(key) = map.next_key::<String>()? {
            let value = map.next_value::<serde_json::Value>()?;
            entries.push((key, value));
        }
        Ok(DeclarationParse::Classified(classify_declaration(entries)))
    }
}

fn classify_declaration(
    entries: Vec<(String, serde_json::Value)>,
) -> Result<RawDeclaration, RejectReason> {
    let mut provider = None;
    let mut display_name = None;
    let mut login = None;
    let mut ignored = [false; 4];
    for (key, value) in entries {
        match key.as_str() {
            "provider" => assign_string(&mut provider, value)?,
            "display_name" => assign_string(&mut display_name, value)?,
            "login" => assign_string(&mut login, value)?,
            "avatar" => mark_ignored(&mut ignored[0])?,
            "avatar_url" => mark_ignored(&mut ignored[1])?,
            "avatarUrl" => mark_ignored(&mut ignored[2])?,
            "image" => mark_ignored(&mut ignored[3])?,
            _ => return Err(RejectReason::InvalidField("an unknown field")),
        }
    }
    Ok(RawDeclaration {
        provider: provider.ok_or(RejectReason::InvalidField("a missing required field"))?,
        display_name: display_name
            .ok_or(RejectReason::InvalidField("a missing required field"))?,
        login: login.ok_or(RejectReason::InvalidField("a missing required field"))?,
    })
}

fn assign_string(
    slot: &mut Option<String>,
    value: serde_json::Value,
) -> Result<(), RejectReason> {
    if slot.is_some() {
        return Err(RejectReason::InvalidField("a duplicate field"));
    }
    match value {
        serde_json::Value::String(text) => {
            *slot = Some(text);
            Ok(())
        }
        _ => Err(RejectReason::InvalidField("a field with the wrong type")),
    }
}

fn mark_ignored(seen: &mut bool) -> Result<(), RejectReason> {
    if *seen {
        Err(RejectReason::InvalidField("a duplicate field"))
    } else {
        *seen = true;
        Ok(())
    }
}

pub fn parse_declaration(bytes: &[u8]) -> Result<Claim, RejectReason> {
    if bytes.is_empty() {
        return Err(RejectReason::Empty);
    }
    let text = std::str::from_utf8(bytes).map_err(|_| RejectReason::InvalidUtf8)?;
    let parsed: DeclarationParse =
        serde_json::from_str(text).map_err(|_| RejectReason::InvalidJson)?;
    let raw = match parsed {
        DeclarationParse::RootNotObject => {
            return Err(RejectReason::InvalidField("a field with the wrong type"));
        }
        DeclarationParse::Classified(result) => result?,
    };
    let provider = raw.provider;
    if provider.is_empty() || provider.chars().count() > MAX_PROVIDER_CHARS {
        return Err(RejectReason::ProviderLength);
    }
    if !provider
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '.' | '-'))
    {
        return Err(RejectReason::ProviderCharset);
    }
    let display_name = raw.display_name;
    if display_name.trim().is_empty() {
        return Err(RejectReason::DisplayNameEmpty);
    }
    if display_name.chars().any(char::is_control) {
        return Err(RejectReason::DisplayNameControl);
    }
    if !is_nfc(&display_name) {
        return Err(RejectReason::DisplayNameNotNfc);
    }
    if grapheme_count(&display_name) > MAX_DISPLAY_NAME_GRAPHEMES {
        return Err(RejectReason::DisplayNameTooLong);
    }
    let login = raw.login;
    if login.is_empty() {
        return Err(RejectReason::LoginEmpty);
    }
    if login.chars().any(char::is_control) {
        return Err(RejectReason::LoginControl);
    }
    if !is_nfc(&login) {
        return Err(RejectReason::LoginNotNfc);
    }
    if login.chars().count() > MAX_LOGIN_CHARS {
        return Err(RejectReason::LoginTooLong);
    }
    Ok(Claim {
        provider,
        display_name,
        login,
    })
}

fn valid_plugin_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 64
        && id
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
        && id.chars().next().is_some_and(|c| c.is_ascii_alphanumeric())
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Declarer {
    pub plugin_id: String,
    pub claim: Claim,
    pub fingerprint: String,
    pub confirmed: bool,
    pub adopted: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PlaceholderReason {
    NoDeclaration,
    PendingConfirmation { plugin_id: String },
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum IdentityState {
    Placeholder(PlaceholderReason),
    Unverified {
        plugin_id: String,
        claim: Claim,
        fingerprint: String,
        /// True when the user explicitly adopted this declaration over other
        /// valid declarations (a resolved conflict).
        adopted_conflict: bool,
    },
    Conflict {
        declarers: Vec<Declarer>,
    },
    /// Reserved for the host-verified layer; no producer exists in this phase.
    #[allow(dead_code)]
    Verified { provider: String, display_name: String },
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct IdentityView {
    pub generation: u64,
    pub state: IdentityState,
    /// Every valid declaration among enabled, registered plugins, for the
    /// Settings → Identity list. The four-state `state` is what the account
    /// row renders; this list is never rendered as an account identity.
    pub declarations: Vec<Declarer>,
}

impl IdentityView {
    #[allow(dead_code)]
    pub fn is_placeholder(&self) -> bool {
        matches!(self.state, IdentityState::Placeholder(_))
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AccountDisplay {
    pub avatar: String,
    pub display_name: String,
    pub tooltip: String,
}

/// Rendering-layer sanitization for claim text: strip Unicode Cf format
/// controls (bidi overrides/isolates, zero-width marks, BOM, ...) and then
/// NFC-normalize, since removing a control between a base and a combining
/// mark can leave a non-NFC sequence. Claims, stored state, and fingerprints
/// keep the original bytes (#84).
pub fn render_text(input: &str) -> String {
    nfc(&strip_format_controls(input))
}

/// Render-layer display name: sanitized like [`render_text`], falling back to
/// the placeholder name when nothing visible remains.
pub fn render_display_name(input: &str) -> String {
    let cleaned = render_text(input);
    if cleaned.trim().is_empty() {
        "EvoBuddy User".to_string()
    } else {
        cleaned
    }
}

/// Text the sidebar actually paints: first grapheme (Unicode uppercase) for
/// the avatar, the display name or placeholder text for the label, and the
/// source/conflict note for the tooltip.
pub fn account_display(view: &IdentityView) -> AccountDisplay {
    match &view.state {
        IdentityState::Placeholder(reason) => {
            let tooltip = match reason {
                PlaceholderReason::NoDeclaration => String::new(),
                PlaceholderReason::PendingConfirmation { plugin_id } => {
                    format!("身份声明待确认（由插件 {plugin_id} 提供）")
                }
            };
            AccountDisplay {
                avatar: "E".to_string(),
                display_name: "EvoBuddy User".to_string(),
                tooltip,
            }
        }
        IdentityState::Unverified {
            plugin_id,
            claim,
            adopted_conflict,
            ..
        } => {
            let mut tooltip = format!("由插件 {plugin_id} 提供，未验证");
            if *adopted_conflict {
                tooltip.push_str("（存在多个身份声明，已采用此声明）");
            }
            AccountDisplay {
                avatar: avatar_for(&claim.display_name),
                display_name: render_display_name(&claim.display_name),
                tooltip,
            }
        }
        IdentityState::Conflict { declarers } => {
            let listed = declarers
                .iter()
                .map(|declarer| {
                    format!(
                        "{}（{}）",
                        declarer.plugin_id,
                        render_display_name(&declarer.claim.display_name)
                    )
                })
                .collect::<Vec<_>>()
                .join("、");
            AccountDisplay {
                avatar: "E".to_string(),
                display_name: "EvoBuddy User".to_string(),
                tooltip: format!("存在 {} 个身份声明：{}", declarers.len(), listed),
            }
        }
        // No producer in this phase; still format deterministically so a
        // future V layer cannot accidentally reuse the U tooltip.
        IdentityState::Verified { display_name, .. } => AccountDisplay {
            avatar: avatar_for(display_name),
            display_name: render_display_name(display_name),
            tooltip: String::new(),
        },
    }
}

/// Headline and declarer list for the Settings → Identity conflict banner.
pub fn conflict_banner(declarers: &[Declarer]) -> (String, String) {
    let names = declarers
        .iter()
        .map(|d| {
            format!(
                "{}（{}）",
                d.plugin_id,
                render_display_name(&d.claim.display_name)
            )
        })
        .collect::<Vec<_>>()
        .join("、");
    (
        format!("存在 {} 个身份声明，请选择如何处理", declarers.len()),
        format!("声明者：{names}"),
    )
}

pub fn avatar_for(display_name: &str) -> String {
    let normalized = render_text(display_name);
    if normalized.chars().any(char::is_control) {
        return "E".to_string();
    }
    let Some(first) = first_grapheme(normalized.trim()) else {
        return "E".to_string();
    };
    let Some(first_char) = first.chars().next() else {
        return "E".to_string();
    };
    if first_char.is_control()
        || first_char.is_whitespace()
        || crate::identity_unicode::ccc(first_char) != 0
    {
        return "E".to_string();
    }
    uppercase_first_grapheme(first)
        .map(|cluster| {
            if cluster.trim().is_empty() {
                "E".to_string()
            } else {
                cluster
            }
        })
        .unwrap_or_else(|| "E".to_string())
}

/// Bounded read helper, independent of the filesystem, so tests can prove the
/// 4 KiB cap without allocating a file of the same size.
fn read_bounded_impl<R: Read>(mut reader: R, declared_len: u64) -> Result<Vec<u8>, RejectReason> {
    if declared_len > MAX_DECLARATION_BYTES {
        return Err(RejectReason::TooLarge);
    }
    let mut buffer = Vec::with_capacity((declared_len as usize).min(MAX_DECLARATION_BYTES as usize) + 1);
    let mut limited = reader.by_ref().take(MAX_DECLARATION_BYTES + 1);
    limited
        .read_to_end(&mut buffer)
        .map_err(|error| RejectReason::Io(error.raw_os_error().unwrap_or(-1)))?;
    if buffer.len() as u64 > MAX_DECLARATION_BYTES {
        return Err(RejectReason::TooLarge);
    }
    Ok(buffer)
}

#[cfg(unix)]
fn read_declaration_bytes(root: &Path, plugin_id: &str) -> Result<Vec<u8>, RejectReason> {
    use std::ffi::CString;
    use std::os::unix::ffi::OsStrExt;
    use std::os::unix::io::{AsRawFd, FromRawFd};

    let root_c = CString::new(root.as_os_str().as_bytes())
        .map_err(|_| RejectReason::NotRegularFile)?;
    let root_fd = unsafe {
        libc::open(
            root_c.as_ptr(),
            libc::O_RDONLY | libc::O_DIRECTORY | libc::O_CLOEXEC | libc::O_NOFOLLOW,
        )
    };
    if root_fd < 0 {
        let reason = map_errno();
        if matches!(reason, RejectReason::NotRegularFile)
            && std::fs::symlink_metadata(root)
                .map(|meta| meta.file_type().is_symlink())
                .unwrap_or(false)
        {
            return Err(RejectReason::Symlink);
        }
        return Err(reason);
    }
    let root_dir = unsafe { std::fs::File::from_raw_fd(root_fd) };

    let id_c = CString::new(plugin_id.as_bytes()).map_err(|_| RejectReason::InvalidPluginId)?;
    let id_fd = unsafe {
        libc::openat(
            root_dir.as_raw_fd(),
            id_c.as_ptr(),
            libc::O_RDONLY | libc::O_DIRECTORY | libc::O_CLOEXEC | libc::O_NOFOLLOW,
        )
    };
    if id_fd < 0 {
        let reason = map_errno();
        if matches!(reason, RejectReason::NotRegularFile) {
            // On some platforms O_DIRECTORY|O_NOFOLLOW reports a symlinked
            // plugin directory as ENOTDIR; classify it without following it.
            let mut status: libc::stat = unsafe { std::mem::zeroed() };
            let probe = unsafe {
                libc::fstatat(
                    root_dir.as_raw_fd(),
                    id_c.as_ptr(),
                    &mut status,
                    libc::AT_SYMLINK_NOFOLLOW,
                )
            };
            if probe == 0 && (status.st_mode & libc::S_IFMT) == libc::S_IFLNK {
                return Err(RejectReason::Symlink);
            }
        }
        return Err(reason);
    }
    let id_dir = unsafe { std::fs::File::from_raw_fd(id_fd) };

    let file_name = b"identity.json\0";
    let file_fd = unsafe {
        libc::openat(
            id_dir.as_raw_fd(),
            file_name.as_ptr() as *const libc::c_char,
            libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC,
        )
    };
    if file_fd < 0 {
        return Err(map_errno());
    }
    let file = unsafe { std::fs::File::from_raw_fd(file_fd) };
    let meta = file.metadata().map_err(|error| {
        RejectReason::Io(error.raw_os_error().unwrap_or(-1))
    })?;
    if !meta.file_type().is_file() {
        return Err(RejectReason::NotRegularFile);
    }
    read_bounded_impl(file, meta.len())
}

#[cfg(unix)]
fn map_errno() -> RejectReason {
    let errno = std::io::Error::last_os_error().raw_os_error().unwrap_or(0);
    match errno {
        libc::ENOENT => RejectReason::Missing,
        libc::ELOOP => RejectReason::Symlink,
        libc::ENOTDIR => RejectReason::NotRegularFile,
        other => RejectReason::Io(other),
    }
}

#[cfg(not(unix))]
fn read_declaration_bytes(root: &Path, plugin_id: &str) -> Result<Vec<u8>, RejectReason> {
    let plugin_dir = root.join(plugin_id);
    let path = plugin_dir.join(IDENTITY_FILE);
    for probe in [root, &plugin_dir, &path] {
        match std::fs::symlink_metadata(probe) {
            Ok(meta) if meta.file_type().is_symlink() => return Err(RejectReason::Symlink),
            Ok(_) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                return Err(RejectReason::Missing)
            }
            Err(error) => {
                return Err(RejectReason::Io(error.raw_os_error().unwrap_or(-1)))
            }
        }
    }
    let file = std::fs::File::open(&path)
        .map_err(|error| map_io_error(error))?;
    let meta = file
        .metadata()
        .map_err(|error| RejectReason::Io(error.raw_os_error().unwrap_or(-1)))?;
    if !meta.file_type().is_file() {
        return Err(RejectReason::NotRegularFile);
    }
    read_bounded_impl(file, meta.len())
}

#[cfg(not(unix))]
fn map_io_error(error: std::io::Error) -> RejectReason {
    match error.kind() {
        std::io::ErrorKind::NotFound => RejectReason::Missing,
        _ => RejectReason::Io(error.raw_os_error().unwrap_or(-1)),
    }
}

fn read_declaration(root: &Path, plugin_id: &str) -> Result<Claim, RejectReason> {
    if !valid_plugin_id(plugin_id) {
        return Err(RejectReason::InvalidPluginId);
    }
    let bytes = read_declaration_bytes(root, plugin_id)?;
    parse_declaration(&bytes)
}

// ------------------------------------------------------------ host state

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct Adoption {
    plugin_id: String,
    fingerprint: String,
    claimants: Vec<String>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
struct StoredState {
    #[serde(default)]
    schema_version: u64,
    #[serde(default)]
    confirmations: BTreeMap<String, String>,
    #[serde(default)]
    adopted: Option<Adoption>,
}

impl StoredState {
    fn valid(file: StoredState) -> Self {
        if file.schema_version != SCHEMA_VERSION {
            return StoredState {
                schema_version: SCHEMA_VERSION,
                ..StoredState::default()
            };
        }
        StoredState {
            schema_version: SCHEMA_VERSION,
            confirmations: file
                .confirmations
                .into_iter()
                .filter(|(id, _)| valid_plugin_id(id))
                .collect(),
            adopted: file.adopted.filter(|adoption| {
                valid_plugin_id(&adoption.plugin_id)
                    && !adoption.fingerprint.is_empty()
                    && adoption.claimants.iter().all(|id| valid_plugin_id(id))
            }),
        }
    }
}

fn load_state(path: &Path) -> StoredState {
    let raw = match std::fs::read_to_string(path) {
        Ok(raw) => raw,
        Err(_) => return StoredState { schema_version: SCHEMA_VERSION, ..StoredState::default() },
    };
    match serde_json::from_str::<StoredState>(&raw) {
        Ok(stored) => StoredState::valid(stored),
        Err(_) => StoredState { schema_version: SCHEMA_VERSION, ..StoredState::default() },
    }
}

static TMP_COUNTER: AtomicU64 = AtomicU64::new(0);

fn random_hex() -> String {
    let counter = TMP_COUNTER.fetch_add(1, Ordering::Relaxed);
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|elapsed| elapsed.as_nanos() as u64)
        .unwrap_or(0);
    let pid = std::process::id() as u64;
    let mut x = nanos ^ pid.rotate_left(17) ^ counter.wrapping_mul(0x9E37_79B9_7F4A_7C15);
    x ^= x >> 30;
    x = x.wrapping_mul(0xBF58_476D_1CE4_E5B9);
    x ^= x >> 27;
    format!("{x:016x}{counter:08x}")
}

fn persist_state(path: &Path, state: &StoredState) -> Result<(), String> {
    let parent = path
        .parent()
        .ok_or_else(|| format!("state path has no parent: {}", path.display()))?;
    std::fs::create_dir_all(parent)
        .map_err(|error| format!("prepare {}: {error}", parent.display()))?;
    let encoded = format!(
        "{}\n",
        serde_json::to_string_pretty(state).map_err(|error| error.to_string())?
    );

    // Private random directory (0700), file inside 0600, atomic rename, then
    // remove the directory — predictable temp paths are a symlink surface.
    let tmp_dir = parent.join(format!(".identity-state.tmp-{}", random_hex()));
    create_private_dir(&tmp_dir).map_err(|error| format!("create {}: {error}", tmp_dir.display()))?;
    let tmp_file = tmp_dir.join("state.json");
    let result = (|| -> Result<(), String> {
        let mut file = open_private_new(&tmp_file)
            .map_err(|error| format!("create {}: {error}", tmp_file.display()))?;
        file.write_all(encoded.as_bytes())
            .and_then(|()| file.sync_all())
            .map_err(|error| format!("write {}: {error}", tmp_file.display()))?;
        drop(file);
        std::fs::rename(&tmp_file, path)
            .map_err(|error| format!("replace {}: {error}", path.display()))?;
        Ok(())
    })();
    let _ = std::fs::remove_dir_all(&tmp_dir);
    result
}

fn create_private_dir(dir: &Path) -> std::io::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        std::fs::DirBuilder::new().mode(0o700).create(dir)
    }
    #[cfg(not(unix))]
    {
        std::fs::create_dir(dir)
    }
}

#[cfg(unix)]
fn open_private_new(path: &Path) -> std::io::Result<std::fs::File> {
    use std::os::unix::fs::OpenOptionsExt;
    std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(path)
}

#[cfg(not(unix))]
fn open_private_new(path: &Path) -> std::io::Result<std::fs::File> {
    std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(path)
}

// --------------------------------------------------------------- resolver

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct RegistrySnapshot {
    pub registered: BTreeSet<String>,
    pub enabled: BTreeSet<String>,
}

impl RegistrySnapshot {
    #[allow(dead_code)]
    pub fn new(registered: &[&str], enabled: &[&str]) -> Self {
        RegistrySnapshot {
            registered: registered.iter().map(|id| (*id).to_string()).collect(),
            enabled: enabled.iter().map(|id| (*id).to_string()).collect(),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AuditRecord {
    pub time: u64,
    pub plugin_id: String,
    pub event: &'static str,
    pub detail: String,
}

struct Inner {
    registered: BTreeSet<String>,
    enabled: BTreeSet<String>,
    last_outcome: BTreeMap<String, String>,
    last_claims: BTreeMap<String, (Claim, String)>,
    confirmations: BTreeMap<String, String>,
    adopted: Option<Adoption>,
    generation: u64,
    signature: String,
    initialized: bool,
    last_conflict: bool,
    last_conflict_ids: Vec<String>,
    audit: Vec<AuditRecord>,
}

impl Inner {
    fn new() -> Self {
        Inner {
            registered: BTreeSet::new(),
            enabled: BTreeSet::new(),
            last_outcome: BTreeMap::new(),
            last_claims: BTreeMap::new(),
            confirmations: BTreeMap::new(),
            adopted: None,
            generation: 0,
            signature: String::new(),
            initialized: false,
            last_conflict: false,
            last_conflict_ids: Vec::new(),
            audit: Vec::new(),
        }
    }

    fn record(&mut self, plugin_id: &str, event: &'static str, detail: impl Into<String>) {
        let time = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|elapsed| elapsed.as_secs())
            .unwrap_or(0);
        let detail = sanitize_log(&detail.into());
        let plugin_id = sanitize_log(plugin_id);
        eprintln!("[evobuddy] identity: plugin={plugin_id} event={event} {detail}");
        self.audit.push(AuditRecord {
            time,
            plugin_id,
            event,
            detail,
        });
        if self.audit.len() > MAX_AUDIT_RECORDS {
            let excess = self.audit.len() - MAX_AUDIT_RECORDS;
            self.audit.drain(0..excess);
        }
    }
}

fn sanitize_log(text: &str) -> String {
    let cleaned: String = text
        .chars()
        .map(|ch| if ch.is_control() { '?' } else { ch })
        .take(240)
        .collect();
    cleaned
}

fn adoption_refers_to(adoption: &Option<Adoption>, plugin_id: &str) -> bool {
    adoption
        .as_ref()
        .is_some_and(|adoption| adoption.plugin_id == plugin_id)
}

pub struct Resolver {
    root: PathBuf,
    state_path: PathBuf,
    inner: Mutex<Inner>,
}

impl Resolver {
    pub fn new(root: PathBuf, state_path: PathBuf) -> Self {
        let stored = load_state(&state_path);
        let mut inner = Inner::new();
        inner.confirmations = stored.confirmations;
        inner.adopted = stored.adopted;
        Resolver {
            root,
            state_path,
            inner: Mutex::new(inner),
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Inner> {
        self.inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn persist_locked(&self, inner: &mut Inner) -> Result<(), String> {
        let stored = StoredState {
            schema_version: SCHEMA_VERSION,
            confirmations: inner.confirmations.clone(),
            adopted: inner.adopted.clone(),
        };
        let result = persist_state(&self.state_path, &stored);
        if let Err(reason) = &result {
            inner.record("", "state_persist_failed", reason.clone());
        }
        result
    }

    /// Resolve from an explicit registry snapshot. Production uses
    /// [`resolve_identity`] which samples the loader inside the same lock.
    #[allow(dead_code)]
    pub fn resolve_with(&self, snapshot: &RegistrySnapshot) -> IdentityView {
        let mut inner = self.lock();
        self.resolve_locked(&mut inner, snapshot)
    }

    /// The production entry point: take the enabled/registered sets and read
    /// every enabled declaration inside the resolver's single lock.
    pub fn resolve_registry(&self) -> IdentityView {
        let mut inner = self.lock();
        let snapshot = registry_snapshot();
        self.resolve_locked(&mut inner, &snapshot)
    }

    #[allow(dead_code)]
    pub fn confirm_with(
        &self,
        snapshot: &RegistrySnapshot,
        plugin_id: &str,
    ) -> Result<IdentityView, String> {
        let mut inner = self.lock();
        self.confirm_locked(&mut inner, snapshot, plugin_id)
    }

    pub fn confirm_registry(&self, plugin_id: &str) -> Result<IdentityView, String> {
        let mut inner = self.lock();
        let snapshot = registry_snapshot();
        self.confirm_locked(&mut inner, &snapshot, plugin_id)
    }

    fn confirm_locked(
        &self,
        inner: &mut Inner,
        snapshot: &RegistrySnapshot,
        plugin_id: &str,
    ) -> Result<IdentityView, String> {
        let _ = self.resolve_locked(inner, snapshot);
        let fingerprint = inner
            .last_claims
            .get(plugin_id)
            .map(|(_, fingerprint)| fingerprint.clone())
            .ok_or_else(|| format!("no valid declaration for plugin '{plugin_id}'"))?;
        if inner.confirmations.get(plugin_id) == Some(&fingerprint) {
            return Ok(view_from_inner(inner));
        }
        let before_confirmations = inner.confirmations.clone();
        let before_adopted = inner.adopted.clone();
        inner
            .confirmations
            .insert(plugin_id.to_string(), fingerprint.clone());
        if let Err(error) = self.persist_locked(inner) {
            inner.confirmations = before_confirmations;
            inner.adopted = before_adopted;
            return Err(error);
        }
        inner.record(
            plugin_id,
            "confirmed",
            format!("fingerprint={fingerprint}"),
        );
        Ok(self.resolve_locked(inner, snapshot))
    }

    #[allow(dead_code)]
    pub fn adopt_with(
        &self,
        snapshot: &RegistrySnapshot,
        plugin_id: &str,
    ) -> Result<IdentityView, String> {
        let mut inner = self.lock();
        self.adopt_locked(&mut inner, snapshot, plugin_id)
    }

    pub fn adopt_registry(&self, plugin_id: &str) -> Result<IdentityView, String> {
        let mut inner = self.lock();
        let snapshot = registry_snapshot();
        self.adopt_locked(&mut inner, &snapshot, plugin_id)
    }

    fn adopt_locked(
        &self,
        inner: &mut Inner,
        snapshot: &RegistrySnapshot,
        plugin_id: &str,
    ) -> Result<IdentityView, String> {
        let _ = self.resolve_locked(inner, snapshot);
        let fingerprint = inner
            .last_claims
            .get(plugin_id)
            .map(|(_, fingerprint)| fingerprint.clone())
            .ok_or_else(|| format!("no valid declaration for plugin '{plugin_id}'"))?;
        let claimants: Vec<String> = inner.last_claims.keys().cloned().collect();
        let before_confirmations = inner.confirmations.clone();
        let before_adopted = inner.adopted.clone();
        inner
            .confirmations
            .insert(plugin_id.to_string(), fingerprint.clone());
        if claimants.len() >= 2 {
            inner.adopted = Some(Adoption {
                plugin_id: plugin_id.to_string(),
                fingerprint: fingerprint.clone(),
                claimants,
            });
        } else {
            inner.adopted = None;
        }
        if let Err(error) = self.persist_locked(inner) {
            inner.confirmations = before_confirmations;
            inner.adopted = before_adopted;
            return Err(error);
        }
        if inner.adopted.is_some() {
            inner.record(
                plugin_id,
                "adopted",
                format!("fingerprint={fingerprint}"),
            );
        } else {
            inner.record(
                plugin_id,
                "confirmed",
                format!("fingerprint={fingerprint}"),
            );
        }
        Ok(self.resolve_locked(inner, snapshot))
    }

    #[allow(dead_code)]
    pub fn revoke_with(
        &self,
        snapshot: &RegistrySnapshot,
        plugin_id: &str,
    ) -> Result<IdentityView, String> {
        let mut inner = self.lock();
        self.revoke_locked(&mut inner, snapshot, plugin_id)
    }

    pub fn revoke_registry(&self, plugin_id: &str) -> Result<IdentityView, String> {
        let mut inner = self.lock();
        let snapshot = registry_snapshot();
        self.revoke_locked(&mut inner, &snapshot, plugin_id)
    }

    fn revoke_locked(
        &self,
        inner: &mut Inner,
        snapshot: &RegistrySnapshot,
        plugin_id: &str,
    ) -> Result<IdentityView, String> {
        let _ = self.resolve_locked(inner, snapshot);
        let mut changed = false;
        if inner.confirmations.remove(plugin_id).is_some() {
            changed = true;
        }
        if adoption_refers_to(&inner.adopted, plugin_id) {
            inner.adopted = None;
            changed = true;
        }
        if changed {
            inner.record(plugin_id, "confirmation_revoked", "user revoked display");
            self.persist_locked(inner)?;
        }
        Ok(self.resolve_locked(inner, snapshot))
    }

    pub fn plugin_disabled(&self, plugin_id: &str) {
        self.direct_revoke(plugin_id, "plugin disabled");
    }

    pub fn plugin_unloaded(&self, plugin_id: &str) {
        self.direct_revoke(plugin_id, "plugin unloaded");
    }

    fn direct_revoke(&self, plugin_id: &str, reason: &str) {
        let mut inner = self.lock();
        let removed = inner.confirmations.remove(plugin_id).is_some();
        let cleared = adoption_refers_to(&inner.adopted, plugin_id);
        if cleared {
            inner.adopted = None;
        }
        if removed || cleared {
            inner.record(plugin_id, "confirmation_revoked", reason);
            let _ = self.persist_locked(&mut inner);
        }
        // A lifecycle event must invalidate every already-produced view, even
        // when no confirmation record existed.
        inner.generation = inner.generation.wrapping_add(1);
    }

    #[allow(dead_code)]
    pub fn view_is_current(&self, view: &IdentityView) -> bool {
        self.lock().generation == view.generation
    }

    #[allow(dead_code)]
    pub fn audit_records(&self) -> Vec<AuditRecord> {
        self.lock().audit.clone()
    }

    /// Run `render` with a view resolved in the same critical section that
    /// produced it, so state cannot change between verification and use.
    pub fn render_current<R>(&self, render: impl FnMut(&IdentityView) -> R) -> R {
        let mut inner = self.lock();
        let snapshot = registry_snapshot();
        self.render_locked(&mut inner, &snapshot, render)
    }

    #[cfg(test)]
    fn render_with<R>(
        &self,
        snapshot: &RegistrySnapshot,
        render: impl FnMut(&IdentityView) -> R,
    ) -> R {
        let mut inner = self.lock();
        self.render_locked(&mut inner, snapshot, render)
    }

    fn render_locked<R>(
        &self,
        inner: &mut Inner,
        snapshot: &RegistrySnapshot,
        mut render: impl FnMut(&IdentityView) -> R,
    ) -> R {
        let view = self.resolve_locked(inner, snapshot);
        render(&view)
    }

    fn resolve_locked(&self, inner: &mut Inner, snapshot: &RegistrySnapshot) -> IdentityView {
        let before_confirmations = inner.confirmations.clone();
        let before_adopted = inner.adopted.clone();
        let previous_enabled = inner.enabled.clone();
        let previous_registered = inner.registered.clone();

        let mut new_registered = BTreeSet::new();
        for id in &snapshot.registered {
            if valid_plugin_id(id) {
                new_registered.insert(id.clone());
            }
        }
        let mut new_enabled = BTreeSet::new();
        let mut outcomes: BTreeMap<String, String> = BTreeMap::new();
        for id in &snapshot.enabled {
            if !valid_plugin_id(id) {
                let signature = "err:invalid-plugin-id".to_string();
                outcomes.insert(id.clone(), signature.clone());
                if inner.last_outcome.get(id) != Some(&signature) {
                    inner.record(
                        id,
                        "declaration_ignored",
                        RejectReason::InvalidPluginId.describe(),
                    );
                }
                continue;
            }
            // Only registered + enabled plugins are sampled: a disabled or
            // unregistered plugin's declaration is never even read.
            if new_registered.contains(id) {
                new_enabled.insert(id.clone());
            }
        }

        if inner.initialized {
            for id in previous_enabled.difference(&new_enabled) {
                if new_registered.contains(id) {
                    inner.record(id, "plugin_disabled", "declaration no longer sampled");
                } else {
                    inner.record(id, "plugin_unloaded", "plugin left the registry");
                }
            }
            for id in previous_registered.difference(&new_registered) {
                if !previous_enabled.contains(id) {
                    inner.record(id, "plugin_unloaded", "plugin left the registry");
                }
            }
        }

        // Membership-based revocation covers disable, unload and stale records
        // left behind by a crash. A stale confirmation can never revive a
        // re-registered plugin.
        let confirmed_ids: Vec<String> = inner.confirmations.keys().cloned().collect();
        for id in confirmed_ids {
            if !new_registered.contains(&id) {
                inner.confirmations.remove(&id);
                if adoption_refers_to(&inner.adopted, &id) {
                    inner.adopted = None;
                }
                inner.record(&id, "confirmation_revoked", "plugin unloaded");
            } else if !new_enabled.contains(&id) {
                inner.confirmations.remove(&id);
                if adoption_refers_to(&inner.adopted, &id) {
                    inner.adopted = None;
                }
                inner.record(&id, "confirmation_revoked", "plugin disabled");
            }
        }
        if let Some(adoption) = inner.adopted.clone() {
            if !new_enabled.contains(&adoption.plugin_id) {
                inner.adopted = None;
            }
        }

        let mut claims: BTreeMap<String, (Claim, String)> = BTreeMap::new();
        for id in &new_enabled {
            match read_declaration(&self.root, id) {
                Ok(claim) => {
                    let fp = fingerprint(&claim);
                    outcomes.insert(id.clone(), format!("ok:{fp}"));
                    if let Some(existing) = inner.confirmations.get(id).cloned() {
                        if existing != fp {
                            inner.confirmations.remove(id);
                            if adoption_refers_to(&inner.adopted, id) {
                                inner.adopted = None;
                                inner.record(
                                    id,
                                    "adoption_cleared",
                                    "adopted declaration changed",
                                );
                            }
                            inner.record(
                                id,
                                "confirmation_revoked",
                                "declaration fingerprint changed",
                            );
                        }
                    }
                    if let Some(adoption) = inner.adopted.clone() {
                        if adoption.plugin_id == *id && adoption.fingerprint != fp {
                            inner.adopted = None;
                            inner.record(id, "adoption_cleared", "adopted declaration changed");
                        }
                    }
                    claims.insert(id.clone(), (claim, fp));
                }
                Err(reason) => {
                    let signature = format!("err:{}", reason.code());
                    outcomes.insert(id.clone(), signature.clone());
                    if inner.last_outcome.get(id) != Some(&signature) {
                        inner.record(id, "declaration_ignored", reason.describe());
                    }
                    if inner.confirmations.remove(id).is_some() {
                        if adoption_refers_to(&inner.adopted, id) {
                            inner.adopted = None;
                        }
                        inner.record(
                            id,
                            "confirmation_revoked",
                            format!("declaration invalid: {}", reason.code()),
                        );
                    } else if adoption_refers_to(&inner.adopted, id) {
                        inner.adopted = None;
                    }
                }
            }
        }
        inner
            .last_outcome
            .retain(|id, _| new_enabled.contains(id) || snapshot.enabled.contains(id));
        for (id, outcome) in &outcomes {
            inner.last_outcome.insert(id.clone(), outcome.clone());
        }

        if let Some(adoption) = inner.adopted.clone() {
            let claimants: Vec<String> = claims.keys().cloned().collect();
            let still_valid = adoption.claimants == claimants
                && claims
                    .get(&adoption.plugin_id)
                    .is_some_and(|(_, fp)| *fp == adoption.fingerprint)
                && inner.confirmations.get(&adoption.plugin_id) == Some(&adoption.fingerprint);
            if !still_valid {
                inner.adopted = None;
                inner.record(
                    &adoption.plugin_id,
                    "adoption_cleared",
                    "claimant set or fingerprint changed",
                );
            }
        }

        let state = compute_state(&claims, &inner.confirmations, inner.adopted.as_ref());
        let declarations =
            build_declarers(&claims, &inner.confirmations, inner.adopted.as_ref());
        let is_conflict = matches!(state, IdentityState::Conflict { .. });
        let conflict_ids: Vec<String> = if is_conflict {
            claims.keys().cloned().collect()
        } else {
            Vec::new()
        };
        if is_conflict != inner.last_conflict {
            if is_conflict {
                inner.record(
                    "",
                    "conflict_enter",
                    format!("claimants={}", conflict_ids.join(",")),
                );
            } else {
                inner.record("", "conflict_exit", "no conflict rendering");
            }
            inner.last_conflict = is_conflict;
            inner.last_conflict_ids = conflict_ids;
        } else if is_conflict && inner.last_conflict_ids != conflict_ids {
            inner.record(
                "",
                "conflict_changed",
                format!("claimants={}", conflict_ids.join(",")),
            );
            inner.last_conflict_ids = conflict_ids;
        }

        let signature = build_signature(
            &new_registered,
            &new_enabled,
            &outcomes,
            &inner.confirmations,
            inner.adopted.as_ref(),
        );
        if !inner.initialized || inner.signature != signature {
            inner.generation = inner.generation.wrapping_add(1);
            inner.signature = signature;
        }
        inner.initialized = true;
        inner.registered = new_registered;
        inner.enabled = new_enabled;
        inner.last_claims = claims;

        if inner.confirmations != before_confirmations || inner.adopted != before_adopted {
            let _ = self.persist_locked(inner);
        }

        IdentityView {
            generation: inner.generation,
            state,
            declarations,
        }
    }
}

fn compute_state(
    claims: &BTreeMap<String, (Claim, String)>,
    confirmations: &BTreeMap<String, String>,
    adopted: Option<&Adoption>,
) -> IdentityState {
    if claims.is_empty() {
        return IdentityState::Placeholder(PlaceholderReason::NoDeclaration);
    }
    if claims.len() == 1 {
        if let Some((plugin_id, (claim, fingerprint))) = claims.iter().next() {
            if confirmations.get(plugin_id) == Some(fingerprint) {
                return IdentityState::Unverified {
                    plugin_id: plugin_id.clone(),
                    claim: claim.clone(),
                    fingerprint: fingerprint.clone(),
                    adopted_conflict: false,
                };
            }
            return IdentityState::Placeholder(PlaceholderReason::PendingConfirmation {
                plugin_id: plugin_id.clone(),
            });
        }
    }
    if let Some(adoption) = adopted {
        if let Some((claim, fingerprint)) = claims.get(&adoption.plugin_id) {
            if adoption.fingerprint == *fingerprint
                && confirmations.get(&adoption.plugin_id) == Some(fingerprint)
            {
                return IdentityState::Unverified {
                    plugin_id: adoption.plugin_id.clone(),
                    claim: claim.clone(),
                    fingerprint: fingerprint.clone(),
                    adopted_conflict: true,
                };
            }
        }
    }
    let declarers = build_declarers(claims, confirmations, adopted);
    IdentityState::Conflict { declarers }
}

fn build_declarers(
    claims: &BTreeMap<String, (Claim, String)>,
    confirmations: &BTreeMap<String, String>,
    adopted: Option<&Adoption>,
) -> Vec<Declarer> {
    claims
        .iter()
        .map(|(plugin_id, (claim, fingerprint))| Declarer {
            plugin_id: plugin_id.clone(),
            claim: claim.clone(),
            fingerprint: fingerprint.clone(),
            confirmed: confirmations.get(plugin_id) == Some(fingerprint),
            adopted: adopted.is_some_and(|adoption| {
                adoption.plugin_id == *plugin_id && adoption.fingerprint == *fingerprint
            }),
        })
        .collect()
}

fn view_from_inner(inner: &Inner) -> IdentityView {
    let state = compute_state(
        &inner.last_claims,
        &inner.confirmations,
        inner.adopted.as_ref(),
    );
    let declarations = build_declarers(
        &inner.last_claims,
        &inner.confirmations,
        inner.adopted.as_ref(),
    );
    IdentityView {
        generation: inner.generation,
        state,
        declarations,
    }
}

fn build_signature(
    registered: &BTreeSet<String>,
    enabled: &BTreeSet<String>,
    outcomes: &BTreeMap<String, String>,
    confirmations: &BTreeMap<String, String>,
    adopted: Option<&Adoption>,
) -> String {
    let mut out = String::new();
    out.push_str("reg=");
    for id in registered {
        out.push_str(id);
        out.push(',');
    }
    out.push_str(";en=");
    for id in enabled {
        out.push_str(id);
        out.push(',');
    }
    out.push_str(";out=");
    for (id, outcome) in outcomes {
        out.push_str(id);
        out.push(':');
        out.push_str(outcome);
        out.push(',');
    }
    out.push_str(";conf=");
    for (id, fingerprint) in confirmations {
        out.push_str(id);
        out.push(':');
        out.push_str(fingerprint);
        out.push(',');
    }
    out.push_str(";adopt=");
    if let Some(adoption) = adopted {
        out.push_str(&adoption.plugin_id);
        out.push(':');
        out.push_str(&adoption.fingerprint);
        out.push(':');
        for id in &adoption.claimants {
            out.push_str(id);
            out.push(',');
        }
    }
    out
}

// ------------------------------------------------------------- production

fn home() -> PathBuf {
    std::env::var_os("HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("."))
}

fn default_root() -> PathBuf {
    home().join(".evobuddy").join("plugin-data")
}

fn default_state_path() -> PathBuf {
    home().join(".evobuddy").join(STATE_FILE)
}

fn registry_snapshot() -> RegistrySnapshot {
    let entries = eb_plugin_ext_loader::list();
    let mut registered = BTreeSet::new();
    let mut enabled = BTreeSet::new();
    for entry in entries {
        if entry.enabled {
            enabled.insert(entry.id.clone());
        }
        registered.insert(entry.id);
    }
    RegistrySnapshot {
        registered,
        enabled,
    }
}

static GLOBAL: OnceLock<Resolver> = OnceLock::new();

fn global() -> &'static Resolver {
    GLOBAL.get_or_init(|| Resolver::new(default_root(), default_state_path()))
}

/// The single production resolver entry point.
pub fn resolve_identity() -> IdentityView {
    global().resolve_registry()
}

/// Resolve and render inside one lock: the widget update cannot observe a
/// state different from the view it was handed.
pub fn render_current<R>(render: impl FnMut(&IdentityView) -> R) -> R {
    global().render_current(render)
}

pub fn confirm(plugin_id: &str) -> Result<IdentityView, String> {
    global().confirm_registry(plugin_id)
}

pub fn adopt(plugin_id: &str) -> Result<IdentityView, String> {
    global().adopt_registry(plugin_id)
}

pub fn revoke(plugin_id: &str) -> Result<IdentityView, String> {
    global().revoke_registry(plugin_id)
}

pub fn plugin_disabled(plugin_id: &str) {
    global().plugin_disabled(plugin_id);
}

pub fn plugin_unloaded(plugin_id: &str) {
    global().plugin_unloaded(plugin_id);
}

/// Whether a view is still the resolver's current generation.
#[allow(dead_code)]
pub fn view_is_current(view: &IdentityView) -> bool {
    global().view_is_current(view)
}

#[allow(dead_code)]
pub fn audit_records() -> Vec<AuditRecord> {
    global().audit_records()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64 as TestAtomicU64, Ordering as TestOrdering};
    use std::sync::{Arc, Barrier};

    static TEST_COUNTER: TestAtomicU64 = TestAtomicU64::new(0);

    struct TestDir {
        path: PathBuf,
    }

    impl TestDir {
        fn new(tag: &str) -> Self {
            let counter = TEST_COUNTER.fetch_add(1, TestOrdering::Relaxed);
            let path = std::env::temp_dir().join(format!(
                "evobuddy-identity-{}-{}-{tag}",
                std::process::id(),
                counter
            ));
            let _ = std::fs::remove_dir_all(&path);
            std::fs::create_dir_all(&path).expect("create test dir");
            TestDir { path }
        }

        fn root(&self) -> PathBuf {
            self.path.join("plugin-data")
        }

        fn state(&self) -> PathBuf {
            self.path.join("identity-state.json")
        }
    }

    impl Drop for TestDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.path);
        }
    }

    fn resolver(dir: &TestDir) -> Resolver {
        Resolver::new(dir.root(), dir.state())
    }

    fn write_raw(root: &Path, id: &str, bytes: &[u8]) {
        let dir = root.join(id);
        std::fs::create_dir_all(&dir).expect("create plugin data dir");
        std::fs::write(dir.join(IDENTITY_FILE), bytes).expect("write identity.json");
    }

    fn decl_json(provider: &str, display_name: &str, login: &str) -> String {
        serde_json::json!({
            "provider": provider,
            "display_name": display_name,
            "login": login,
        })
        .to_string()
    }

    fn write_decl(root: &Path, id: &str, provider: &str, display_name: &str, login: &str) {
        write_raw(root, id, decl_json(provider, display_name, login).as_bytes());
    }

    fn snap(enabled: &[&str]) -> RegistrySnapshot {
        RegistrySnapshot::new(enabled, enabled)
    }

    fn snap_parts(registered: &[&str], enabled: &[&str]) -> RegistrySnapshot {
        RegistrySnapshot {
            registered: registered.iter().map(|id| (*id).to_string()).collect(),
            enabled: enabled.iter().map(|id| (*id).to_string()).collect(),
        }
    }

    fn events(res: &Resolver, plugin_id: &str, event: &str) -> usize {
        res.audit_records()
            .iter()
            .filter(|record| record.plugin_id == plugin_id && record.event == event)
            .count()
    }

    #[test]
    fn states_render_placeholder_unverified_conflict_and_reserved_verified() {
        let dir = TestDir::new("states");
        let res = resolver(&dir);
        let root = dir.root();
        let s = snap(&["alpha"]);

        let view = res.resolve_with(&s);
        assert!(matches!(
            view.state,
            IdentityState::Placeholder(PlaceholderReason::NoDeclaration)
        ));
        let display = account_display(&view);
        assert_eq!(display.avatar, "E");
        assert_eq!(display.display_name, "EvoBuddy User");
        assert!(display.tooltip.is_empty());

        write_decl(&root, "alpha", "acme", "élan", "elan@example.test");
        let view = res.resolve_with(&s);
        assert!(matches!(
            view.state,
            IdentityState::Placeholder(PlaceholderReason::PendingConfirmation { .. })
        ));
        let display = account_display(&view);
        assert_eq!(display.avatar, "E");
        assert_eq!(display.display_name, "EvoBuddy User");
        assert!(display.tooltip.contains("alpha"));

        let view = res.confirm_with(&s, "alpha").expect("confirm alpha");
        match &view.state {
            IdentityState::Unverified {
                plugin_id,
                claim,
                adopted_conflict,
                ..
            } => {
                assert_eq!(plugin_id, "alpha");
                assert_eq!(claim.display_name, "élan");
                assert!(!adopted_conflict);
            }
            other => panic!("expected unverified state, got {other:?}"),
        }
        let display = account_display(&view);
        assert_eq!(display.avatar, "É");
        assert_eq!(display.display_name, "élan");
        assert!(display.tooltip.contains("由插件 alpha 提供，未验证"));

        write_decl(&root, "beta", "other", "Beta User", "beta@example.test");
        let both = snap(&["alpha", "beta"]);
        let view = res.resolve_with(&both);
        match &view.state {
            IdentityState::Conflict { declarers } => {
                let ids: Vec<&str> = declarers.iter().map(|d| d.plugin_id.as_str()).collect();
                assert_eq!(ids, vec!["alpha", "beta"]);
            }
            other => panic!("expected conflict, got {other:?}"),
        }
        let display = account_display(&view);
        assert_eq!(display.avatar, "E");
        assert_eq!(display.display_name, "EvoBuddy User");
        assert!(display.tooltip.contains("alpha"));
        assert!(display.tooltip.contains("beta"));

        let view = res.adopt_with(&both, "alpha").expect("adopt alpha");
        match &view.state {
            IdentityState::Unverified {
                plugin_id,
                adopted_conflict,
                fingerprint,
                ..
            } => {
                assert_eq!(plugin_id, "alpha");
                assert!(*adopted_conflict);
                assert_eq!(fingerprint.len(), 64);
            }
            other => panic!("expected adopted unverified state, got {other:?}"),
        }
        let display = account_display(&view);
        assert_eq!(display.avatar, "É");
        assert!(display.tooltip.contains("由插件 alpha 提供，未验证"));

        let verified = IdentityView {
            generation: 0,
            state: IdentityState::Verified {
                provider: "acme".to_string(),
                display_name: "élan".to_string(),
            },
            declarations: Vec::new(),
        };
        let display = account_display(&verified);
        assert_eq!(display.avatar, "É");
        assert_eq!(display.display_name, "élan");
        assert!(display.tooltip.is_empty());
    }

    #[test]
    fn fingerprint_is_canonical_and_changes_with_any_field() {
        let base = Claim {
            provider: "acme".to_string(),
            display_name: "élan".to_string(),
            login: "elan@example.test".to_string(),
        };
        let decomposed = Claim {
            provider: "acme".to_string(),
            display_name: "e\u{0301}lan".to_string(),
            login: "elan@example.test".to_string(),
        };
        assert_eq!(fingerprint(&base), fingerprint(&decomposed));
        assert_eq!(fingerprint(&base).len(), 64);
        assert!(fingerprint(&base)
            .chars()
            .all(|ch| ch.is_ascii_hexdigit() && !ch.is_ascii_uppercase()));

        let provider = Claim {
            provider: "acme2".to_string(),
            ..base.clone()
        };
        let display = Claim {
            display_name: "Elan".to_string(),
            ..base.clone()
        };
        let login = Claim {
            login: "elan2@example.test".to_string(),
            ..base.clone()
        };
        assert_ne!(fingerprint(&base), fingerprint(&provider));
        assert_ne!(fingerprint(&base), fingerprint(&display));
        assert_ne!(fingerprint(&base), fingerprint(&login));
    }

    #[test]
    fn declaration_validation_rejects_all_bad_branches() {
        let valid = parse_declaration(decl_json("acme", "Elan", "elan").as_bytes()).unwrap();
        assert_eq!(valid.provider, "acme");

        assert_eq!(parse_declaration(b""), Err(RejectReason::Empty));
        assert_eq!(
            parse_declaration(&[0xff, 0xfe]),
            Err(RejectReason::InvalidUtf8)
        );
        assert_eq!(
            parse_declaration(b"{not json"),
            Err(RejectReason::InvalidJson)
        );
        assert_eq!(
            parse_declaration(b"   "),
            Err(RejectReason::InvalidJson)
        );
        for bad in [
            "[]",
            "null",
            "\"text\"",
            "42",
            r#"{"provider":"p","display_name":"n"}"#,
            r#"{"provider":"p","display_name":"n","login":"l","email":"x"}"#,
            r#"{"provider":"p","provider":"q","display_name":"n","login":"l"}"#,
            r#"{"provider":1,"display_name":"n","login":"l"}"#,
            r#"{"provider":"p","display_name":null,"login":"l"}"#,
            r#"{"provider":"p","display_name":"n","login":false}"#,
        ] {
            match parse_declaration(bad.as_bytes()) {
                Err(RejectReason::InvalidField(_)) | Err(RejectReason::InvalidJson) => {}
                other => panic!("expected rejection for {bad}, got {other:?}"),
            }
        }

        let cases = [
            (
                serde_json::json!({"provider":"","display_name":"n","login":"l"}).to_string(),
                RejectReason::ProviderLength,
            ),
            (
                serde_json::json!({"provider":"a".repeat(33),"display_name":"n","login":"l"})
                    .to_string(),
                RejectReason::ProviderLength,
            ),
            (
                serde_json::json!({"provider":"a b","display_name":"n","login":"l"}).to_string(),
                RejectReason::ProviderCharset,
            ),
            (
                serde_json::json!({"provider":"acme/é","display_name":"n","login":"l"}).to_string(),
                RejectReason::ProviderCharset,
            ),
            (
                serde_json::json!({"provider":"acme","display_name":"","login":"l"}).to_string(),
                RejectReason::DisplayNameEmpty,
            ),
            (
                serde_json::json!({"provider":"acme","display_name":" \t ","login":"l"})
                    .to_string(),
                RejectReason::DisplayNameEmpty,
            ),
            (
                serde_json::json!({"provider":"acme","display_name":"a\nb","login":"l"})
                    .to_string(),
                RejectReason::DisplayNameControl,
            ),
            (
                serde_json::json!({"provider":"acme","display_name":"e\u{0301}","login":"l"})
                    .to_string(),
                RejectReason::DisplayNameNotNfc,
            ),
            (
                serde_json::json!({"provider":"acme","display_name":"é".repeat(65),"login":"l"})
                    .to_string(),
                RejectReason::DisplayNameTooLong,
            ),
            (
                serde_json::json!({"provider":"acme","display_name":"n","login":""}).to_string(),
                RejectReason::LoginEmpty,
            ),
            (
                serde_json::json!({"provider":"acme","display_name":"n","login":"l\r"})
                    .to_string(),
                RejectReason::LoginControl,
            ),
            (
                serde_json::json!({"provider":"acme","display_name":"n","login":"e\u{0301}"})
                    .to_string(),
                RejectReason::LoginNotNfc,
            ),
            (
                serde_json::json!({"provider":"acme","display_name":"n","login":"l".repeat(129)})
                    .to_string(),
                RejectReason::LoginTooLong,
            ),
        ];
        for (body, expected) in cases {
            assert_eq!(
                parse_declaration(body.as_bytes()),
                Err(expected.clone()),
                "body: {body}"
            );
        }

        let max = serde_json::json!({
            "provider": "a".repeat(32),
            "display_name": "é".repeat(64),
            "login": "l".repeat(128),
        })
        .to_string();
        assert!(parse_declaration(max.as_bytes()).is_ok());

        let emoji_name = "👨‍👩‍👧‍👦".repeat(64);
        let ok = serde_json::json!({
            "provider": "acme",
            "display_name": emoji_name,
            "login": "l",
        })
        .to_string();
        assert!(parse_declaration(ok.as_bytes()).is_ok());
    }

    #[test]
    fn avatar_like_fields_are_ignored_without_interpretation() {
        let body = r#"{
            "provider": "acme",
            "display_name": "Elan",
            "login": "elan",
            "avatar": "http://127.0.0.1:9/t/SECRET-TOKEN/avatar.png",
            "avatar_url": {"nested": ["http://127.0.0.1:9/x"]},
            "avatarUrl": 7,
            "image": null
        }"#;
        let claim = parse_declaration(body.as_bytes()).expect("avatar fields are ignored");
        assert_eq!(claim.display_name, "Elan");
        assert_eq!(claim.provider, "acme");
        assert_eq!(claim.login, "elan");
    }

    #[test]
    fn fingerprint_change_revokes_confirmation_and_persists() {
        let dir = TestDir::new("fp-change");
        let res = resolver(&dir);
        let root = dir.root();
        let s = snap(&["alpha"]);
        write_decl(&root, "alpha", "acme", "Elan", "elan");

        let view = res.confirm_with(&s, "alpha").unwrap();
        assert!(matches!(view.state, IdentityState::Unverified { .. }));

        write_decl(&root, "alpha", "acme", "Elan Renamed", "elan");
        let view = res.resolve_with(&s);
        assert!(matches!(
            view.state,
            IdentityState::Placeholder(PlaceholderReason::PendingConfirmation { .. })
        ));
        assert_eq!(
            events(&res, "alpha", "confirmation_revoked"),
            1
        );
        let reloaded = Resolver::new(dir.root(), dir.state());
        let view = reloaded.resolve_with(&s);
        assert!(matches!(
            view.state,
            IdentityState::Placeholder(PlaceholderReason::PendingConfirmation { .. })
        ));

        let view = reloaded.confirm_with(&s, "alpha").unwrap();
        assert!(matches!(view.state, IdentityState::Unverified { .. }));
        let again = Resolver::new(dir.root(), dir.state());
        assert!(matches!(
            again.resolve_with(&s).state,
            IdentityState::Unverified { .. }
        ));
    }

    #[test]
    fn confirmation_is_fresh_under_lock_not_from_a_stale_view() {
        let dir = TestDir::new("fresh-confirm");
        let res = resolver(&dir);
        let root = dir.root();
        let s = snap(&["alpha"]);
        write_decl(&root, "alpha", "acme", "Old Name", "old");

        let pending = res.resolve_with(&s);
        assert!(pending.is_placeholder());

        write_decl(&root, "alpha", "acme", "New Name", "new");
        let confirmed = res.confirm_with(&s, "alpha").expect("confirm uses current bytes");
        match confirmed.state {
            IdentityState::Unverified { claim, .. } => assert_eq!(claim.display_name, "New Name"),
            other => panic!("expected unverified, got {other:?}"),
        }
        assert!(!res.view_is_current(&pending));

        write_decl(&root, "alpha", "acme", "Newer Name", "newer");
        let confirmed = res.confirm_with(&s, "alpha").expect("reconfirm binds newer bytes");
        match confirmed.state {
            IdentityState::Unverified { claim, .. } => assert_eq!(claim.display_name, "Newer Name"),
            other => panic!("expected unverified, got {other:?}"),
        }
    }

    #[test]
    fn confirm_requires_a_valid_current_declaration() {
        let dir = TestDir::new("confirm-invalid");
        let res = resolver(&dir);
        let root = dir.root();
        let s = snap(&["alpha"]);
        assert!(res.confirm_with(&s, "alpha").is_err());
        assert!(res.adopt_with(&s, "alpha").is_err());

        write_raw(&root, "alpha", b"{broken");
        assert!(res.confirm_with(&s, "alpha").is_err());
        let view = res.resolve_with(&s);
        assert!(matches!(
            view.state,
            IdentityState::Placeholder(PlaceholderReason::NoDeclaration)
        ));
    }

    #[test]
    fn disable_falls_back_in_same_resolution_and_requires_reconfirm() {
        let dir = TestDir::new("disable");
        let res = resolver(&dir);
        let root = dir.root();
        write_decl(&root, "alpha", "acme", "Elan", "elan");
        let enabled = snap(&["alpha"]);

        let confirmed = res.confirm_with(&enabled, "alpha").unwrap();
        assert!(matches!(confirmed.state, IdentityState::Unverified { .. }));

        let disabled = snap_parts(&["alpha"], &[]);
        let view = res.resolve_with(&disabled);
        assert!(matches!(
            view.state,
            IdentityState::Placeholder(PlaceholderReason::NoDeclaration)
        ));
        assert!(!res.view_is_current(&confirmed));
        assert_eq!(events(&res, "alpha", "confirmation_revoked"), 1);

        let reloaded = Resolver::new(dir.root(), dir.state());
        assert!(matches!(
            reloaded.resolve_with(&enabled).state,
            IdentityState::Placeholder(PlaceholderReason::PendingConfirmation { .. })
        ));
        assert_eq!(reloaded.audit_records().iter().filter(|r| r.event == "confirmation_revoked").count(), 0);

        let view = reloaded.confirm_with(&enabled, "alpha").unwrap();
        assert!(matches!(view.state, IdentityState::Unverified { .. }));
    }

    #[test]
    fn unload_revokes_confirmation_and_reinstall_does_not_resurrect_it() {
        let dir = TestDir::new("unload");
        let res = resolver(&dir);
        let root = dir.root();
        write_decl(&root, "alpha", "acme", "Elan", "elan");
        let enabled = snap(&["alpha"]);
        let confirmed = res.confirm_with(&enabled, "alpha").unwrap();
        assert!(matches!(confirmed.state, IdentityState::Unverified { .. }));

        res.plugin_unloaded("alpha");
        assert!(!res.view_is_current(&confirmed));
        assert_eq!(events(&res, "alpha", "confirmation_revoked"), 1);

        let view = res.resolve_with(&enabled);
        assert!(
            matches!(
                view.state,
                IdentityState::Placeholder(PlaceholderReason::PendingConfirmation { .. })
            ),
            "reinstall must require confirmation, got {:?}",
            view.state
        );

        let reloaded = Resolver::new(dir.root(), dir.state());
        let view = reloaded.resolve_with(&enabled);
        assert!(
            matches!(
                view.state,
                IdentityState::Placeholder(PlaceholderReason::PendingConfirmation { .. })
            ),
            "persisted unload revocation must survive restart, got {:?}",
            view.state
        );
    }

    #[test]
    fn resolver_membership_unload_and_disable_revoke_stale_records() {
        let dir = TestDir::new("membership");
        let res = resolver(&dir);
        let root = dir.root();
        write_decl(&root, "alpha", "acme", "Elan", "elan");
        write_decl(&root, "beta", "other", "Beta", "beta");
        let both = snap(&["alpha", "beta"]);

        res.confirm_with(&both, "alpha").unwrap();
        res.confirm_with(&both, "beta").unwrap();

        // beta disappears from the registry while alpha stays enabled.
        let only_alpha = snap_parts(&["alpha"], &["alpha"]);
        let view = res.resolve_with(&only_alpha);
        assert!(matches!(view.state, IdentityState::Unverified { .. }));
        assert_eq!(events(&res, "beta", "confirmation_revoked"), 1);

        let view = res.resolve_with(&both);
        let declarers = match &view.state {
            IdentityState::Conflict { declarers } => declarers,
            other => panic!("expected conflict, got {other:?}"),
        };
        assert!(declarers.iter().find(|d| d.plugin_id == "alpha").unwrap().confirmed);
        assert!(
            !declarers.iter().find(|d| d.plugin_id == "beta").unwrap().confirmed,
            "removed plugin's confirmation must not survive re-registration"
        );

        let reloaded = Resolver::new(dir.root(), dir.state());
        let view = reloaded.resolve_with(&both);
        let declarers = match &view.state {
            IdentityState::Conflict { declarers } => declarers,
            other => panic!("expected conflict, got {other:?}"),
        };
        assert!(declarers.iter().find(|d| d.plugin_id == "alpha").unwrap().confirmed);
        assert!(
            !declarers.iter().find(|d| d.plugin_id == "beta").unwrap().confirmed,
            "membership revocation must be persisted before restart"
        );

        // A stale persisted record for an unregistered plugin is revoked on
        // the very next resolve and never comes back.
        let none = snap(&[]);
        let view = reloaded.resolve_with(&none);
        assert!(matches!(
            view.state,
            IdentityState::Placeholder(PlaceholderReason::NoDeclaration)
        ));
        assert_eq!(events(&reloaded, "alpha", "confirmation_revoked"), 1);
        let view = reloaded.resolve_with(&both);
        let declarers = match &view.state {
            IdentityState::Conflict { declarers } => declarers,
            other => panic!("expected conflict, got {other:?}"),
        };
        assert!(declarers.iter().all(|d| !d.confirmed));
        let reloaded = Resolver::new(dir.root(), dir.state());
        let view = reloaded.resolve_with(&both);
        assert!(matches!(view.state, IdentityState::Conflict { .. }));
        assert!(view.declarations.iter().all(|d| !d.confirmed));
    }

    #[test]
    fn disabled_or_unregistered_plugins_are_never_sampled() {
        let dir = TestDir::new("not-sampled");
        let res = resolver(&dir);
        let root = dir.root();
        write_raw(&root, "alpha", b"{broken");
        write_decl(&root, "beta", "acme", "Beta", "beta");

        let disabled = snap_parts(&["alpha", "beta"], &[]);
        let view = res.resolve_with(&disabled);
        assert!(matches!(
            view.state,
            IdentityState::Placeholder(PlaceholderReason::NoDeclaration)
        ));
        assert_eq!(events(&res, "alpha", "declaration_ignored"), 0);

        let unregistered = snap_parts(&[], &["beta"]);
        let view = res.resolve_with(&unregistered);
        assert!(matches!(
            view.state,
            IdentityState::Placeholder(PlaceholderReason::NoDeclaration)
        ));
        assert_eq!(events(&res, "alpha", "declaration_ignored"), 0);
        assert_eq!(events(&res, "beta", "declaration_ignored"), 0);
        assert!(res.audit_records().iter().all(|record| record.event != "confirmed"));
    }

    #[test]
    fn conflict_enter_exit_adopt_disable_and_invalid_declaration_paths() {
        let dir = TestDir::new("conflict");
        let res = resolver(&dir);
        let root = dir.root();
        write_decl(&root, "alpha", "acme", "Elan", "elan");
        write_decl(&root, "beta", "other", "Beta", "beta");
        let both = snap(&["alpha", "beta"]);

        let view = res.resolve_with(&both);
        assert!(matches!(view.state, IdentityState::Conflict { .. }));
        let _ = res.resolve_with(&both);
        assert_eq!(events(&res, "", "conflict_enter"), 1);

        let view = res.adopt_with(&both, "alpha").unwrap();
        assert!(matches!(
            view.state,
            IdentityState::Unverified {
                adopted_conflict: true,
                ..
            }
        ));
        assert_eq!(events(&res, "", "conflict_exit"), 1);

        // Disabling the other claimant resolves the conflict and clears the
        // adoption because the claimant set changed.
        let only_alpha = snap_parts(&["alpha", "beta"], &["alpha"]);
        let view = res.resolve_with(&only_alpha);
        assert!(matches!(
            view.state,
            IdentityState::Unverified {
                adopted_conflict: false,
                ..
            }
        ));
        assert!(events(&res, "alpha", "adoption_cleared") >= 1);

        // A conflict can also exit when one declaration becomes invalid.
        let dir2 = TestDir::new("conflict-invalid");
        let res2 = resolver(&dir2);
        let root2 = dir2.root();
        write_decl(&root2, "alpha", "acme", "Elan", "elan");
        write_decl(&root2, "beta", "other", "Beta", "beta");
        assert!(matches!(
            res2.resolve_with(&both).state,
            IdentityState::Conflict { .. }
        ));
        write_raw(&root2, "beta", b"{\"provider\":\"other\"}");
        let view = res2.resolve_with(&both);
        assert!(matches!(
            view.state,
            IdentityState::Placeholder(PlaceholderReason::PendingConfirmation { .. })
        ));
        assert_eq!(events(&res2, "", "conflict_exit"), 1);
        assert_eq!(events(&res2, "beta", "declaration_ignored"), 1);
    }

    #[test]
    fn conflicting_identical_declarations_are_still_a_conflict_by_plugin_id() {
        let dir = TestDir::new("identical-conflict");
        let res = resolver(&dir);
        let root = dir.root();
        write_decl(&root, "alpha", "acme", "Same Name", "same");
        write_decl(&root, "beta", "acme", "Same Name", "same");
        let both = snap(&["alpha", "beta"]);

        let view = res.resolve_with(&both);
        match &view.state {
            IdentityState::Conflict { declarers } => {
                assert_eq!(declarers.len(), 2);
                assert_eq!(declarers[0].fingerprint, declarers[1].fingerprint);
            }
            other => panic!("expected conflict, got {other:?}"),
        }
        let banner = conflict_banner(&view.declarations);
        assert!(banner.0.contains("2"));
        assert!(banner.1.contains("alpha"));
        assert!(banner.1.contains("beta"));

        let view = res.adopt_with(&both, "beta").unwrap();
        match &view.state {
            IdentityState::Unverified {
                plugin_id,
                adopted_conflict,
                ..
            } => {
                assert_eq!(plugin_id, "beta");
                assert!(*adopted_conflict);
            }
            other => panic!("expected adopted state, got {other:?}"),
        }
        let display = account_display(&view);
        assert_eq!(display.avatar, "S");
        assert!(display.tooltip.contains("由插件 beta 提供，未验证"));
        assert!(display.tooltip.contains("存在多个身份声明"));
    }

    #[test]
    fn adoption_is_cleared_when_claimants_or_fingerprint_change() {
        let dir = TestDir::new("adoption-clear");
        let res = resolver(&dir);
        let root = dir.root();
        write_decl(&root, "alpha", "acme", "Elan", "elan");
        write_decl(&root, "beta", "other", "Beta", "beta");
        let both = snap(&["alpha", "beta"]);
        res.adopt_with(&both, "alpha").unwrap();

        write_decl(&root, "alpha", "acme", "Elan Changed", "elan");
        let view = res.resolve_with(&both);
        assert!(matches!(view.state, IdentityState::Conflict { .. }));
        assert!(events(&res, "alpha", "adoption_cleared") >= 1);
        assert!(events(&res, "alpha", "confirmation_revoked") >= 1);

        let view = res.adopt_with(&both, "alpha").unwrap();
        assert!(matches!(
            view.state,
            IdentityState::Unverified {
                adopted_conflict: true,
                ..
            }
        ));
        write_decl(&root, "gamma", "third", "Gamma", "gamma");
        let three = snap(&["alpha", "beta", "gamma"]);
        let view = res.resolve_with(&three);
        assert!(matches!(view.state, IdentityState::Conflict { .. }));
        assert!(events(&res, "alpha", "adoption_cleared") >= 2);
    }

    #[test]
    fn generation_moves_only_on_visible_state_changes_and_rejects_stale_views() {
        let dir = TestDir::new("generation");
        let res = resolver(&dir);
        let root = dir.root();
        write_decl(&root, "alpha", "acme", "Elan", "elan");
        let s = snap(&["alpha"]);

        let first = res.resolve_with(&s);
        let second = res.resolve_with(&s);
        assert_eq!(first.generation, second.generation);
        assert!(res.view_is_current(&first));

        let confirmed = res.confirm_with(&s, "alpha").unwrap();
        assert_ne!(confirmed.generation, first.generation);
        assert!(!res.view_is_current(&first));
        assert!(res.view_is_current(&confirmed));

        write_decl(&root, "alpha", "acme", "Elan v2", "elan");
        let rendered = res.render_with(&s, |view| {
            assert!(matches!(
                view.state,
                IdentityState::Placeholder(PlaceholderReason::PendingConfirmation { .. })
            ));
            view.clone()
        });
        assert_ne!(rendered.generation, confirmed.generation);
        assert!(!res.view_is_current(&confirmed));

        res.plugin_disabled("alpha");
        assert!(!res.view_is_current(&rendered));
        let current = res.resolve_with(&s);
        assert_eq!(current.generation, rendered.generation.wrapping_add(1));
    }

    #[test]
    fn unicode_avatar_rules() {
        assert_eq!(avatar_for("élan"), "É");
        assert_eq!(avatar_for("ßeta"), "S");
        assert_eq!(avatar_for("中文"), "中");
        assert_eq!(avatar_for("👨‍👩‍👧‍👦 Family"), "👨‍👩‍👧‍👦");
        assert_eq!(avatar_for("  spaced"), "S");
        assert_eq!(avatar_for("\u{0301}x"), "E");
        assert_eq!(avatar_for("a\u{0000}b"), "E");
        assert_eq!(avatar_for(""), "E");
        assert_eq!(avatar_for("   "), "E");
        assert_eq!(avatar_for("e\u{0301}lan"), "É");
    }

    #[test]
    fn bounded_read_caps_bytes_even_when_metadata_lies() {
        struct EndlessReader {
            remaining: usize,
            read: usize,
        }
        impl Read for EndlessReader {
            fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
                if self.remaining == 0 || buf.is_empty() {
                    return Ok(0);
                }
                let n = buf.len().min(self.remaining);
                buf[..n].fill(b'x');
                self.remaining -= n;
                self.read += n;
                Ok(n)
            }
        }

        let mut reader = EndlessReader {
            remaining: 64 * 1024 * 1024,
            read: 0,
        };
        assert_eq!(
            read_bounded_impl(&mut reader, 0),
            Err(RejectReason::TooLarge)
        );
        assert_eq!(reader.read, (MAX_DECLARATION_BYTES as usize) + 1);

        let mut reader = EndlessReader {
            remaining: 64 * 1024 * 1024,
            read: 0,
        };
        assert_eq!(
            read_bounded_impl(&mut reader, MAX_DECLARATION_BYTES + 1),
            Err(RejectReason::TooLarge)
        );
        assert_eq!(reader.read, 0);

        let mut reader = EndlessReader {
            remaining: 16,
            read: 0,
        };
        let bytes = read_bounded_impl(&mut reader, 16).unwrap();
        assert_eq!(bytes.len(), 16);
        assert_eq!(reader.read, 16);
    }

    #[test]
    fn oversized_declarations_are_rejected_on_disk() {
        let dir = TestDir::new("oversize");
        let root = dir.root();
        let base = decl_json("acme", "Elan", "elan");
        let mut at_cap = base.clone().into_bytes();
        at_cap.resize(MAX_DECLARATION_BYTES as usize, b' ');
        assert_eq!(at_cap.len(), MAX_DECLARATION_BYTES as usize);
        write_raw(&root, "atcap", &at_cap);
        assert!(read_declaration(&root, "atcap").is_ok());

        let mut over = base.into_bytes();
        over.resize(MAX_DECLARATION_BYTES as usize + 1, b' ');
        write_raw(&root, "over", &over);
        assert_eq!(
            read_declaration(&root, "over"),
            Err(RejectReason::TooLarge)
        );

        let sparse = root.join("sparse");
        std::fs::create_dir_all(&sparse).unwrap();
        let file = std::fs::File::create(sparse.join(IDENTITY_FILE)).unwrap();
        file.set_len(1 << 30).unwrap();
        drop(file);
        assert_eq!(
            read_declaration(&root, "sparse"),
            Err(RejectReason::TooLarge)
        );
    }

    #[test]
    fn invalid_plugin_ids_are_never_opened_and_logged_once() {
        let dir = TestDir::new("bad-ids");
        let res = resolver(&dir);
        let root = dir.root();
        std::fs::create_dir_all(&root).unwrap();
        for bad in ["", "..", "../escape", "a/b", ".hidden", "-dash", "a b"] {
            assert_eq!(
                read_declaration(&root, bad),
                Err(RejectReason::InvalidPluginId),
                "id: {bad:?}"
            );
            assert_eq!(
                read_declaration(&root, &"a".repeat(65)),
                Err(RejectReason::InvalidPluginId)
            );
        }
        let long = "a".repeat(65);
        let bads = ["../escape", ".hidden", "-dash", long.as_str()];
        let s = snap(&bads);
        let view = res.resolve_with(&s);
        assert!(matches!(
            view.state,
            IdentityState::Placeholder(PlaceholderReason::NoDeclaration)
        ));
        let _ = res.resolve_with(&s);
        for id in bads {
            assert_eq!(events(&res, id, "declaration_ignored"), 1, "id {id}");
        }
    }

    #[test]
    fn audit_records_cover_events_and_never_include_declaration_secrets() {
        let dir = TestDir::new("audit");
        let res = resolver(&dir);
        let root = dir.root();
        write_raw(&root, "alpha", b"{broken");
        let s = snap(&["alpha"]);
        let _ = res.resolve_with(&s);
        let _ = res.resolve_with(&s);
        assert_eq!(events(&res, "alpha", "declaration_ignored"), 1);

        write_decl(&root, "alpha", "acme", "Elan", "SECRET-LOGIN-VALUE");
        res.confirm_with(&s, "alpha").unwrap();
        res.revoke_with(&s, "alpha").unwrap();
        assert_eq!(events(&res, "alpha", "confirmed"), 1);
        assert_eq!(events(&res, "alpha", "confirmation_revoked"), 1);

        write_decl(&root, "beta", "acme", "Beta", "beta");
        let both = snap(&["alpha", "beta"]);
        res.resolve_with(&both);
        res.adopt_with(&both, "alpha").unwrap();
        assert_eq!(events(&res, "", "conflict_enter"), 1);
        assert_eq!(events(&res, "", "conflict_exit"), 1);
        assert_eq!(events(&res, "alpha", "adopted"), 1);

        let records = res.audit_records();
        assert!(records.iter().all(|record| !record.detail.contains("SECRET-LOGIN-VALUE")));
        assert!(records.iter().all(|record| {
            !record.detail.contains("password") && !record.detail.contains("token")
        }));
        assert!(records.iter().all(|record| record.time > 0 || record.time == 0));
    }

    #[cfg(unix)]
    #[test]
    fn symlink_directory_fifo_and_missing_cases_are_rejected() {
        use std::ffi::CString;
        use std::os::unix::ffi::OsStrExt;
        use std::os::unix::fs::symlink;

        let dir = TestDir::new("fs");
        let root = dir.root();
        std::fs::create_dir_all(&root).unwrap();

        // Outside target that must never be read through any link.
        let outside = dir.path.join("outside");
        std::fs::create_dir_all(&outside).unwrap();
        let valid = decl_json("acme", "Outside", "outside");
        std::fs::write(outside.join(IDENTITY_FILE), valid.as_bytes()).unwrap();

        assert_eq!(
            read_declaration(&root, "absent"),
            Err(RejectReason::Missing)
        );

        // Symlinked plugin directory.
        symlink(&outside, root.join("linked-dir")).unwrap();
        assert_eq!(
            read_declaration(&root, "linked-dir"),
            Err(RejectReason::Symlink)
        );

        // Symlinked identity.json.
        let real = root.join("real");
        std::fs::create_dir_all(&real).unwrap();
        std::fs::write(real.join("target.json"), valid.as_bytes()).unwrap();
        symlink(real.join("target.json"), real.join(IDENTITY_FILE)).unwrap();
        assert_eq!(
            read_declaration(&root, "real"),
            Err(RejectReason::Symlink)
        );

        // identity.json is a directory.
        let as_dir = root.join("as-dir");
        std::fs::create_dir_all(as_dir.join(IDENTITY_FILE)).unwrap();
        assert_eq!(
            read_declaration(&root, "as-dir"),
            Err(RejectReason::NotRegularFile)
        );

        // Plugin path is a regular file, not a directory.
        std::fs::write(root.join("as-file"), valid.as_bytes()).unwrap();
        assert_eq!(
            read_declaration(&root, "as-file"),
            Err(RejectReason::NotRegularFile)
        );

        // FIFO must not block and must be rejected as non-regular.
        let fifo = root.join("fifo");
        std::fs::create_dir_all(&fifo).unwrap();
        let fifo_path = fifo.join(IDENTITY_FILE);
        let c = CString::new(fifo_path.as_os_str().as_bytes()).unwrap();
        let rc = unsafe { libc::mkfifo(c.as_ptr(), 0o600) };
        assert_eq!(rc, 0);
        assert_eq!(
            read_declaration(&root, "fifo"),
            Err(RejectReason::NotRegularFile)
        );

        // Invalid UTF-8 on disk.
        write_raw(&root, "bad-utf8", &[0xff, 0xfe, 0x00]);
        assert_eq!(
            read_declaration(&root, "bad-utf8"),
            Err(RejectReason::InvalidUtf8)
        );

        // A symlinked root is refused before opening any plugin directory.
        let linked_root = dir.path.join("linked-root");
        symlink(&root, &linked_root).unwrap();
        assert_eq!(
            read_declaration(&linked_root, "as-file"),
            Err(RejectReason::Symlink)
        );
    }

    #[cfg(unix)]
    #[test]
    fn state_file_is_private_atomic_and_leaves_no_temp_dirs() {
        use std::os::unix::fs::PermissionsExt;

        let dir = TestDir::new("state-perms");
        let res = resolver(&dir);
        let root = dir.root();
        write_decl(&root, "alpha", "acme", "Elan", "elan");
        let s = snap(&["alpha"]);
        res.confirm_with(&s, "alpha").unwrap();

        let state_path = dir.state();
        let mode = std::fs::metadata(&state_path)
            .unwrap()
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(mode, 0o600);
        let stored = load_state(&state_path);
        assert_eq!(stored.confirmations.len(), 1);
        assert!(stored.confirmations.contains_key("alpha"));

        let leftovers: Vec<String> = std::fs::read_dir(&dir.path)
            .unwrap()
            .filter_map(|entry| entry.ok())
            .map(|entry| entry.file_name().to_string_lossy().into_owned())
            .filter(|name| name.starts_with(".identity-state.tmp-"))
            .collect();
        assert!(leftovers.is_empty(), "temp dirs left behind: {leftovers:?}");
    }

    #[test]
    fn corrupt_or_wrong_version_state_is_not_trusted() {
        let dir = TestDir::new("corrupt-state");
        let root = dir.root();
        write_decl(&root, "alpha", "acme", "Elan", "elan");
        let s = snap(&["alpha"]);
        let bad = format!(
            "{{\"schema_version\":99,\"confirmations\":{{\"alpha\":\"{}\"}}}}",
            fingerprint(&Claim {
                provider: "acme".to_string(),
                display_name: "Elan".to_string(),
                login: "elan".to_string(),
            })
        );
        std::fs::write(dir.state(), bad).unwrap();
        let res = resolver(&dir);
        assert!(matches!(
            res.resolve_with(&s).state,
            IdentityState::Placeholder(PlaceholderReason::PendingConfirmation { .. })
        ));

        std::fs::write(dir.state(), b"not json").unwrap();
        let res = resolver(&dir);
        assert!(matches!(
            res.resolve_with(&s).state,
            IdentityState::Placeholder(PlaceholderReason::PendingConfirmation { .. })
        ));
    }

    #[test]
    fn concurrent_double_confirm_only_records_one_confirmation() {
        let dir = TestDir::new("concurrent-confirm");
        let root = dir.root();
        write_decl(&root, "alpha", "acme", "Elan", "elan");
        let res = Arc::new(resolver(&dir));
        let s = snap(&["alpha"]);
        let barrier = Arc::new(Barrier::new(2));

        let mut handles = Vec::new();
        for _ in 0..2 {
            let res = res.clone();
            let s = s.clone();
            let barrier = barrier.clone();
            handles.push(std::thread::spawn(move || {
                barrier.wait();
                res.confirm_with(&s, "alpha").expect("confirm succeeds")
            }));
        }
        for handle in handles {
            let view = handle.join().expect("confirm thread");
            assert!(matches!(view.state, IdentityState::Unverified { .. }));
        }
        assert_eq!(events(&res, "alpha", "confirmed"), 1);
    }

    #[test]
    fn no_network_or_image_widgets_in_identity_surfaces() {
        let production = include_str!("identity.rs")
            .split("#[cfg(test)]")
            .next()
            .unwrap();
        for forbidden in ["TcpStream", "reqwest", "ureq", "hyper", "http://", "https://"] {
            assert!(!production.contains(forbidden), "identity.rs contains {forbidden}");
        }
        let ui = include_str!("identity_ui.rs");
        for forbidden in ["gtk::Image", "Image::from", "http://", "https://"] {
            assert!(!ui.contains(forbidden), "identity_ui.rs contains {forbidden}");
        }
        let sidebar = include_str!("sidebar.rs");
        let start = sidebar.find("pub fn apply_identity").unwrap();
        let tail = &sidebar[start..];
        let end = tail.find("\n}").unwrap();
        let body = &tail[..end];
        assert!(!body.contains("Image"));
        assert!(body.contains("set_text"));
        for forbidden in ["信任", "已登录", "验证通过"] {
            assert!(!ui.contains(forbidden), "identity_ui.rs contains {forbidden}");
        }
        assert!(ui.contains("确认并显示"));
        assert!(ui.contains("采用"));
        assert!(ui.contains("撤销显示"));
    }

    #[test]
    fn failed_state_persist_does_not_confirm_in_memory() {
        let dir = TestDir::new("persist-fail");
        let root = dir.root();
        write_decl(&root, "alpha", "acme", "Elan", "elan");
        let state_path = dir.path.join("state-is-a-directory");
        std::fs::create_dir_all(&state_path).unwrap();
        let res = Resolver::new(root, state_path);
        let s = snap(&["alpha"]);

        let result = res.confirm_with(&s, "alpha");
        assert!(result.is_err());
        let view = res.resolve_with(&s);
        assert!(
            matches!(
                view.state,
                IdentityState::Placeholder(PlaceholderReason::PendingConfirmation { .. })
            ),
            "failed persist must not leave an in-memory confirmation: {:?}",
            view.state
        );
    }

    #[test]
    fn concurrent_disable_and_rewrite_never_leaves_revoked_name_current() {
        let dir = TestDir::new("concurrent-race");
        let root = dir.root();
        write_decl(&root, "alpha", "acme", "Elan", "elan");
        let res = Arc::new(resolver(&dir));
        let s = snap(&["alpha"]);
        res.confirm_with(&s, "alpha").unwrap();
        let barrier = Arc::new(Barrier::new(3));

        let disable_handle = {
            let res = res.clone();
            let barrier = barrier.clone();
            std::thread::spawn(move || {
                barrier.wait();
                res.plugin_disabled("alpha");
            })
        };
        let rewrite_handle = {
            let res = res.clone();
            let root = root.clone();
            let barrier = barrier.clone();
            std::thread::spawn(move || {
                barrier.wait();
                write_decl(&root, "alpha", "acme", "Elan Rewritten", "elan");
                res.resolve_with(&snap(&["alpha"]))
            })
        };
        let resolve_handle = {
            let res = res.clone();
            let s = s.clone();
            let barrier = barrier.clone();
            std::thread::spawn(move || {
                barrier.wait();
                let mut views = Vec::new();
                for _ in 0..8 {
                    views.push(res.resolve_with(&s));
                }
                views
            })
        };

        disable_handle.join().expect("disable thread");
        let _ = rewrite_handle.join().expect("rewrite thread");
        let mut seen_views = resolve_handle.join().expect("resolve thread");
        let final_view = res.resolve_with(&s);
        assert!(matches!(
            final_view.state,
            IdentityState::Placeholder(PlaceholderReason::PendingConfirmation { .. })
        ));
        for view in seen_views {
            if res.view_is_current(&view) {
                assert!(matches!(
                    view.state,
                    IdentityState::Placeholder(PlaceholderReason::PendingConfirmation { .. })
                ));
            }
        }
    }

    #[test]
    fn format_controls_are_stripped_at_render_time_only() {
        assert_eq!(render_text("Evi\u{202E}l"), "Evil");
        assert_eq!(render_text("a\u{200B}b\u{FEFF}c"), "abc");
        assert_eq!(render_text("user\u{2066}@example.test"), "user@example.test");
        assert_eq!(render_display_name("\u{202E}"), "EvoBuddy User");
        assert_eq!(render_display_name("  "), "EvoBuddy User");
        assert_eq!(avatar_for("\u{202E}Evil"), "E");
        assert_eq!(avatar_for("a\u{202E}b"), "A");
        assert_eq!(avatar_for("\u{202E}"), "E");

        let raw_name = "Evi\u{202E}l";
        let raw_login = "u\u{200B}ser";
        let body = decl_json("acme", raw_name, raw_login);
        let claim = parse_declaration(body.as_bytes()).expect("Cf accepted by declaration parser");
        assert_eq!(claim.display_name, raw_name);
        assert_eq!(claim.login, raw_login);
        let raw_fp = fingerprint(&claim);
        let stripped = Claim {
            display_name: "Evil".to_string(),
            login: "user".to_string(),
            ..claim.clone()
        };
        assert_ne!(raw_fp, fingerprint(&stripped));

        let dir = TestDir::new("cf-render");
        let root = dir.root();
        let res = resolver(&dir);
        let s = snap(&["alpha"]);
        write_decl(&root, "alpha", "acme", raw_name, raw_login);
        let view = res.confirm_with(&s, "alpha").expect("confirm");
        assert_eq!(
            view.declarations
                .iter()
                .find(|declarer| declarer.plugin_id == "alpha")
                .unwrap()
                .fingerprint,
            raw_fp
        );
        match &view.state {
            IdentityState::Unverified { claim, .. } => {
                assert_eq!(claim.display_name, raw_name);
                assert_eq!(claim.login, raw_login);
            }
            other => panic!("expected unverified, got {other:?}"),
        }
        let display = account_display(&view);
        assert_eq!(display.avatar, "E");
        assert_eq!(display.display_name, "Evil");
        assert!(!display.display_name.contains('\u{202E}'));
        assert!(!display.tooltip.contains('\u{202E}'));
        assert!(display.tooltip.contains("由插件 alpha 提供，未验证"));
    }

    #[test]
    fn format_control_stripping_renormalizes_nfc_and_covers_cf_ranges() {
        let raw = "e\u{202E}\u{0301}lan";
        assert!(crate::identity_unicode::is_nfc(raw));
        assert!(parse_declaration(decl_json("acme", raw, "l").as_bytes()).is_ok());
        let rendered = render_text(raw);
        assert_eq!(rendered, "élan");
        assert!(crate::identity_unicode::is_nfc(&rendered));

        for ch in [
            '\u{00AD}', '\u{0600}', '\u{061C}', '\u{070F}', '\u{0890}', '\u{180E}',
            '\u{202A}', '\u{202E}', '\u{2066}', '\u{2069}', '\u{FEFF}', '\u{FFF9}',
            '\u{110BD}', '\u{13430}', '\u{1343F}', '\u{1BCA0}', '\u{1D173}',
            '\u{E0001}', '\u{E0020}', '\u{E007F}',
        ] {
            assert_eq!(
                render_text(&format!("a{ch}b")),
                "ab",
                "Cf U+{:04X} was not stripped",
                ch as u32
            );
        }
        assert_eq!(render_text("中文🔒"), "中文🔒");
        assert_eq!(render_text("A\u{0301}"), "Á");
        // Join controls stay so emoji sequences and script shaping render.
        assert_eq!(render_text("👨\u{200D}👩 Family"), "👨\u{200D}👩 Family");
        assert_eq!(render_text("a\u{200C}b"), "a\u{200C}b");
    }

    #[test]
    fn conflict_rendering_strips_format_controls_in_banner_and_tooltip() {
        let dir = TestDir::new("cf-conflict");
        let res = resolver(&dir);
        let root = dir.root();
        write_decl(&root, "alpha", "acme", "A\u{202E}lpha", "a");
        write_decl(&root, "beta", "other", "B\u{2066}eta", "b");
        let both = snap(&["alpha", "beta"]);
        let view = res.resolve_with(&both);
        let (title, names) = conflict_banner(&view.declarations);
        let display = account_display(&view);
        for text in [&title, &names, &display.display_name, &display.tooltip] {
            assert!(!text.contains('\u{202E}'), "{text:?}");
            assert!(!text.contains('\u{2066}'), "{text:?}");
        }
        assert_eq!(display.display_name, "EvoBuddy User");
        assert!(names.contains("Alpha") && names.contains("Beta"), "{names}");

        let ui = include_str!("identity_ui.rs");
        assert!(ui.contains("render_display_name(&declarer.claim.display_name)"));
        assert!(ui.contains("render_text(&declarer.claim.login)"));
    }

    #[test]
    fn declaration_json_errors_are_classified_structurally() {
        let cases = [
            (
                r#"{"provider":"p","display_name":"n","login":"l","email":"x"}"#,
                RejectReason::InvalidField("an unknown field"),
            ),
            (
                r#"{"provider":"p","display_name":"n"}"#,
                RejectReason::InvalidField("a missing required field"),
            ),
            (
                r#"{"provider":"p","display_name":"n","login":"l","login":"m"}"#,
                RejectReason::InvalidField("a duplicate field"),
            ),
            (
                r#"{"provider":"p","display_name":"n","login":"l","avatar":1,"avatar":2}"#,
                RejectReason::InvalidField("a duplicate field"),
            ),
            (
                r#"{"provider":1,"display_name":"n","login":"l"}"#,
                RejectReason::InvalidField("a field with the wrong type"),
            ),
            (
                r#"{"provider":"p","display_name":false,"login":"l"}"#,
                RejectReason::InvalidField("a field with the wrong type"),
            ),
            (
                "[]",
                RejectReason::InvalidField("a field with the wrong type"),
            ),
            (
                "[1,2]",
                RejectReason::InvalidField("a field with the wrong type"),
            ),
            (
                "null",
                RejectReason::InvalidField("a field with the wrong type"),
            ),
            (
                "\"text\"",
                RejectReason::InvalidField("a field with the wrong type"),
            ),
            (
                "42",
                RejectReason::InvalidField("a field with the wrong type"),
            ),
            (
                r#"{"provider":"p","display_name":"n","login":"l"} trailing"#,
                RejectReason::InvalidJson,
            ),
            (r#"{"provider":"p","#, RejectReason::InvalidJson),
            ("{not json", RejectReason::InvalidJson),
        ];
        for (body, expected) in cases {
            assert_eq!(
                parse_declaration(body.as_bytes()),
                Err(expected),
                "body: {body}"
            );
        }

        let ok = parse_declaration(
            br#"{"provider":"acme","display_name":"Elan","login":"elan","avatar":null,"avatar_url":[],"avatarUrl":{},"image":7}"#,
        )
        .expect("ignored avatar fields accept any value");
        assert_eq!(ok.provider, "acme");
        assert_eq!(ok.display_name, "Elan");
        assert_eq!(ok.login, "elan");
    }
}
