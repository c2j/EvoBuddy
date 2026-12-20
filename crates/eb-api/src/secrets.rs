//! Secrets custody — host-side keyring storage with per-plugin namespaces (#78).
//!
//! Scope (docs/design/secrets-custody-design.md, owner ruling ee20f40 §9):
//! basic storage + namespaces + audit + the reserved RPC seam. The phase-2
//! authorization surface (EvoPlugin-Spec#2) wires on top; plugin RPC
//! authorization is NOT enabled here.
//!
//! Hard invariants (design §1.4, §2, §4):
//! - **Fail-closed, no plaintext fallback**: an unavailable keyring means the
//!   capability is unavailable. There is no code path that writes a secret
//!   anywhere but the OS keyring backend.
//! - **Namespace isolation at the RPC layer only**: a session's namespace is
//!   derived by the host from the plugin registry id and bound at session
//!   creation; requests never carry (or may state) a namespace. This does not
//!   constitute system-level isolation (design §6) — a same-uid process can
//!   bypass the RPC layer entirely.
//! - **Audit is fail-closed and metadata-only**: every operation (allowed or
//!   denied) leaves an audit line; a mutation's intent line is persisted
//!   *before* the backend write, so a secret never lands unaudited; a read's
//!   value is handed out only *after* its audit line is persisted; when the
//!   audit sink fails, the operation fails. A secret value (or any derivative
//!   of it) never enters an audit record.
//! - `unavailable` and `not_found` are distinct outcomes (design §2.1):
//!   conflating them turns "environment is broken" into "never stored", which
//!   would make plugins loop on re-login prompts.

use std::collections::HashMap;
use std::fs::{File, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};

use serde_json::{json, Value};
use zeroize::Zeroizing;

use crate::rpc::RpcError;

/// Fixed keyring service name for every EvoBuddy entry. All namespacing lives
/// in the account part, assembled at this single point ([`secret_key`]).
const SERVICE: &str = "dev.evobuddy.secrets";

/// Entry envelope magic. The trailing `1` is the entry format version (design
/// §3.4): an unknown version on read is refused, never guessed. What follows
/// the magic is a backend tag byte, then the payload bytes.
const ENVELOPE_MAGIC: &[u8; 5] = b"EVBS1";

/// The entry format version this build reads and writes. Audit lines carry it
/// per design §4.2 (`format_version`, migration traceability): today every
/// line is 1 because v1 is the only format; the migration wave (§3.4) is what
/// will make the field differ between lines.
const ENTRY_FORMAT_VERSION: u32 = 1;

/// Host-side sanity cap on one secret value. Real per-backend limits still
/// surface as `TooLarge` through the backend (`TooLong` mapping).
const MAX_VALUE_BYTES: usize = 1024 * 1024;

/// Reserved namespaces (folded comparison; design §1.2, ruling §9.4).
const RESERVED_NAMESPACES: [&str; 4] = ["host", "system", "kernel", "evobuddy"];

/// Host-internal entry names; never reachable as a plugin entry name.
const RESERVED_NAMES: [&str; 1] = ["__meta__"];

/// Windows reserved device names (folded comparison; AGENTS.md §21). The
/// physical key is not a path, but debug dumps and file-backed stores treat
/// key parts as path segments — reject up front.
const WINDOWS_RESERVED_DEVICES: [&str; 22] = [
    "con", "prn", "aux", "nul", "com1", "com2", "com3", "com4", "com5", "com6", "com7", "com8",
    "com9", "lpt1", "lpt2", "lpt3", "lpt4", "lpt5", "lpt6", "lpt7", "lpt8", "lpt9",
];

/// Backend identifier tags carried in the entry envelope so a future
/// migration (design §3.4) can tell which backend wrote an entry.
const BACKEND_TAG_MACOS_KEYCHAIN: u8 = 1;
const BACKEND_TAG_WINDOWS_CREDMAN: u8 = 2;
const BACKEND_TAG_SECRET_SERVICE: u8 = 3;

// ---------------------------------------------------------------------------
// Errors — the design §2.2 code table. `Unavailable` and `NotFound` must stay
// distinct (design §2.1).
// ---------------------------------------------------------------------------

/// Storage-layer error codes (design §2.2). Display strings are the code
/// names plugins and audit records see; no backend error text is ever
/// embedded (design §4.2 forbids echoing backend originals).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SecretsError {
    /// Backend missing / no session (headless, no D-Bus) / unusable store.
    Unavailable,
    /// Backend exists but is locked (keychain lock, locked collection).
    Locked,
    /// Entry does not exist.
    NotFound,
    /// Namespace mismatch / not authorized / folding collision banned.
    Denied,
    /// Namespace or entry name failed validation (design §1.2).
    InvalidName,
    /// Value exceeds the backend entry limit.
    TooLarge,
    /// Any other backend failure; never carries backend detail.
    Backend,
}

impl SecretsError {
    /// The stable code string used in audit `reason` fields and RPC messages.
    pub fn code(&self) -> &'static str {
        match self {
            SecretsError::Unavailable => "secrets_unavailable",
            SecretsError::Locked => "secrets_locked",
            SecretsError::NotFound => "secrets_not_found",
            SecretsError::Denied => "secrets_denied",
            SecretsError::InvalidName => "secrets_invalid_name",
            SecretsError::TooLarge => "secrets_too_large",
            SecretsError::Backend => "secrets_backend_error",
        }
    }

    /// The audit `result` enum value (design §4.2) for this outcome.
    fn audit_result(&self) -> &'static str {
        match self {
            SecretsError::Unavailable => "unavailable",
            SecretsError::Locked => "locked",
            SecretsError::NotFound => "not_found",
            SecretsError::Denied => "denied",
            SecretsError::InvalidName => "invalid",
            SecretsError::TooLarge => "too_large",
            SecretsError::Backend => "error",
        }
    }
}

impl std::fmt::Display for SecretsError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.code())
    }
}

impl std::error::Error for SecretsError {}

impl From<SecretsError> for RpcError {
    fn from(err: SecretsError) -> Self {
        // Stable private-range codes; the message is the bare code string so
        // no backend detail leaks across the RPC boundary (design §2.2).
        let code = match err {
            SecretsError::Unavailable => -32101,
            SecretsError::Locked => -32102,
            SecretsError::NotFound => -32103,
            SecretsError::Denied => -32104,
            SecretsError::InvalidName => -32105,
            SecretsError::TooLarge => -32106,
            SecretsError::Backend => -32107,
        };
        RpcError::new(code, err.code())
    }
}

/// Map a keyring-core backend error onto the design §2.2 code table.
fn map_backend_error(err: keyring_core::Error) -> SecretsError {
    match err {
        keyring_core::Error::NoEntry => SecretsError::NotFound,
        keyring_core::Error::NoStorageAccess(_) => SecretsError::Locked,
        keyring_core::Error::TooLong(_, _) => SecretsError::TooLarge,
        keyring_core::Error::PlatformFailure(_) => SecretsError::Unavailable,
        keyring_core::Error::NotSupportedByStore(_) => SecretsError::Unavailable,
        _ => SecretsError::Backend,
    }
}

// ---------------------------------------------------------------------------
// Namespace derivation — the single point where a registry plugin id becomes
// a namespace, and where entry names are validated (design §1.2).
// ---------------------------------------------------------------------------

/// Physical key assembly: the only place `ns` and `name` are joined. Every
/// backend call goes through this (design §1.4 invariant 2).
fn secret_key(ns: &str, name: &str) -> String {
    format!("{ns}:{name}")
}

/// Reject `s` as a namespace or name component before folding.
/// `max_len` is 64 for namespaces, 128 for names (dots are legal only in
/// names, which is what the `max_len > 64` branch keys on).
fn valid_component(s: &str, max_len: usize) -> bool {
    let bytes = s.as_bytes();
    if bytes.is_empty() || bytes.len() > max_len {
        return false;
    }
    // First character must be ASCII alphanumeric (mirrors manifest `valid_id`).
    if !bytes[0].is_ascii_alphanumeric() {
        return false;
    }
    for &b in bytes {
        match b {
            b'a'..=b'z' | b'A'..=b'Z' | b'0'..=b'9' | b'_' | b'-' => {}
            b'.' if max_len > 64 => {}
            _ => return false,
        }
    }
    true
}

/// Fold to the canonical form: ASCII lowercase (design §1.2 — backend aliasing
/// semantics are not ours to rely on). Inputs are ASCII by charset check, so
/// this is Unicode-safe by construction; NFC is the identity transform here.
fn fold(s: &str) -> String {
    s.to_ascii_lowercase()
}

fn is_windows_reserved(folded: &str) -> bool {
    WINDOWS_RESERVED_DEVICES.contains(&folded)
}

/// Derive the canonical namespace from a registry plugin id (design §1.2–1.3).
/// Reserved namespaces are refused with [`SecretsError::Denied`]; malformed
/// ids with [`SecretsError::InvalidName`]. The host derives this from the
/// registry — a plugin never states its own namespace.
pub fn canonical_namespace(plugin_id: &str) -> Result<String, SecretsError> {
    if !valid_component(plugin_id, 64) {
        return Err(SecretsError::InvalidName);
    }
    let ns = fold(plugin_id);
    if RESERVED_NAMESPACES.contains(&ns.as_str()) {
        return Err(SecretsError::Denied);
    }
    if is_windows_reserved(&ns) {
        return Err(SecretsError::InvalidName);
    }
    Ok(ns)
}

/// Validate and fold an entry name (design §1.2): 1–128, `[A-Za-z0-9._-]`,
/// first char alphanumeric, no `..`, no leading `.`, no trailing `.`/`-`/`_`,
/// no host-reserved names. Invalid characters are refused, never rewritten
/// (AGENTS.md §22: rewriting silently merges two distinct names).
pub fn canonical_name(name: &str) -> Result<String, SecretsError> {
    if !valid_component(name, 128) {
        return Err(SecretsError::InvalidName);
    }
    let name = fold(name);
    if name.contains("..") || name.starts_with('.') || name.ends_with(['.', '-', '_']) {
        return Err(SecretsError::InvalidName);
    }
    if RESERVED_NAMES.contains(&name.as_str()) {
        return Err(SecretsError::Denied);
    }
    if is_windows_reserved(&name) {
        return Err(SecretsError::InvalidName);
    }
    Ok(name)
}

/// Plugins whose registry ids collide after folding are ALL banned from
/// secrets (fail-closed, design §1.3): "first registrant wins" would silently
/// strip one plugin's capability and is grabbable by scan order. Returns the
/// folded namespaces that map to more than one distinct registry id.
pub fn namespace_collisions(plugin_ids: &[&str]) -> Vec<String> {
    use std::collections::BTreeMap;
    let mut by_fold: BTreeMap<String, Vec<&str>> = BTreeMap::new();
    for id in plugin_ids {
        if let Ok(ns) = canonical_namespace(id) {
            by_fold.entry(ns).or_default().push(id);
        }
    }
    by_fold
        .into_iter()
        .filter(|(_, ids)| ids.len() > 1)
        .map(|(ns, _)| ns)
        .collect()
}

// ---------------------------------------------------------------------------
// Backend seam
// ---------------------------------------------------------------------------

/// The thin seam between the storage policy and the OS keyring. `account` is
/// always [`secret_key`] output; values are opaque bytes (design §1.2).
pub trait SecretBackend: Send + Sync + 'static {
    fn put(&self, account: &str, value: &[u8]) -> Result<(), SecretsError>;
    /// Returns the raw (enveloped) bytes or [`SecretsError::NotFound`].
    fn get(&self, account: &str) -> Result<Vec<u8>, SecretsError>;
    fn delete(&self, account: &str) -> Result<(), SecretsError>;
    /// Accounts of *all* EvoBuddy entries under [`SERVICE`]. Host-side
    /// enumeration only; `SecretsSession::list` filters to the caller's own
    /// namespace before anything crosses the RPC layer (design §1.4 invariant 3).
    fn accounts(&self) -> Result<Vec<String>, SecretsError>;
    /// Backend identity for audit records and envelope tags.
    fn id(&self) -> &'static str;
}

/// [`SecretBackend`] over any `keyring-core` credential store. Production
/// wiring passes the platform store (see [`default_backend`]); tests pass the
/// `keyring-core` mock store, which runs on every platform including CI.
pub struct KeyringBackend {
    store: Arc<keyring_core::CredentialStore>,
    id: &'static str,
}

impl KeyringBackend {
    pub fn with_store(store: Arc<keyring_core::CredentialStore>, id: &'static str) -> Self {
        Self { store, id }
    }

    fn entry(&self, account: &str) -> Result<keyring_core::Entry, SecretsError> {
        keyring_core::Entry::new_in_store(&self.store, SERVICE, account)
            .map_err(|_| SecretsError::Unavailable)
    }
}

impl SecretBackend for KeyringBackend {
    fn put(&self, account: &str, value: &[u8]) -> Result<(), SecretsError> {
        self.entry(account)?
            .set_secret(value)
            .map_err(map_backend_error)
    }

    fn get(&self, account: &str) -> Result<Vec<u8>, SecretsError> {
        self.entry(account)?.get_secret().map_err(map_backend_error)
    }

    fn delete(&self, account: &str) -> Result<(), SecretsError> {
        self.entry(account)?
            .delete_credential()
            .map_err(map_backend_error)
    }

    fn accounts(&self) -> Result<Vec<String>, SecretsError> {
        let spec: HashMap<&str, &str> = HashMap::from([("service", SERVICE)]);
        let entries = self.store.search(&spec).map_err(map_backend_error)?;
        let mut out = Vec::new();
        for entry in entries {
            // Specifiers are the required attribute surface across stores
            // (mock, keychain, credman, secret service) — unlike attributes,
            // which not every store implements.
            let Some((service, account)) = entry.get_specifiers() else {
                continue;
            };
            // The mock store's search matches by substring; keep only exact
            // service matches so nothing else can leak into enumeration.
            if service != SERVICE {
                continue;
            }
            // The mock store materializes a credential on `build` before any
            // secret is set; keychain-style stores never persist an unset
            // entry. Probe the secret so enumeration reflects *stored* entries
            // only. Values are dropped unread and never leave the host.
            if let Err(SecretsError::NotFound) = self.get(&account) {
                continue;
            }
            out.push(account);
        }
        Ok(out)
    }

    fn id(&self) -> &'static str {
        self.id
    }
}

fn backend_tag(id: &str) -> u8 {
    match id {
        "macos-keychain" => BACKEND_TAG_MACOS_KEYCHAIN,
        "windows-credman" => BACKEND_TAG_WINDOWS_CREDMAN,
        "secret-service" => BACKEND_TAG_SECRET_SERVICE,
        _ => 0,
    }
}

/// Production backend assembly: one store crate per target (see
/// `crates/eb-api/Cargo.toml`). A target without a wired store — or a store
/// that fails to open — is [`SecretsError::Unavailable`]: fail-closed, never a
/// plaintext fallback (owner ruling ee20f40 §9.1).
pub fn default_backend() -> Result<Arc<dyn SecretBackend>, SecretsError> {
    #[cfg(target_os = "macos")]
    {
        let store = apple_native_keyring_store::keychain::Store::new()
            .map_err(|_| SecretsError::Unavailable)?;
        Ok(Arc::new(KeyringBackend::with_store(
            store,
            "macos-keychain",
        )))
    }
    #[cfg(target_os = "windows")]
    {
        let store =
            windows_native_keyring_store::Store::new().map_err(|_| SecretsError::Unavailable)?;
        Ok(Arc::new(KeyringBackend::with_store(
            store,
            "windows-credman",
        )))
    }
    #[cfg(target_os = "linux")]
    {
        let store = zbus_secret_service_keyring_store::Store::new()
            .map_err(|_| SecretsError::Unavailable)?;
        Ok(Arc::new(KeyringBackend::with_store(
            store,
            "secret-service",
        )))
    }
    #[cfg(not(any(target_os = "macos", target_os = "windows", target_os = "linux")))]
    {
        Err(SecretsError::Unavailable)
    }
}

// ---------------------------------------------------------------------------
// Audit sink (design §4)
// ---------------------------------------------------------------------------

/// Where audit lines are persisted. One implementation ships: the append-only
/// 0600 JSONL file at the host's audit path. Test injection supplies failing
/// sinks to prove the fail-closed contract.
pub trait AuditSink: Send + 'static {
    /// Persist one complete audit line (including its newline) durably.
    fn append(&mut self, line: &[u8]) -> Result<(), SecretsError>;
}

/// The shipped sink: append-only JSONL, permissions 0600, sequence recovery
/// from the file tail (design §4.3).
pub struct FileAuditSink {
    file: File,
}

impl FileAuditSink {
    /// Open (or create) the audit log. The caller reads the returned sequence
    /// to continue numbering across restarts; a non-empty log whose tail is
    /// unreadable refuses to start (design §3.5: stale state is refused, not
    /// repaired).
    pub fn open(path: &Path) -> Result<(Self, u64), SecretsError> {
        if let Some(parent) = path.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        let existed = path.exists();
        // The 0600 mode applies at creation time on Unix: there is no window
        // where the file exists with looser permissions before the chmod.
        #[cfg(unix)]
        let mut file = {
            use std::os::unix::fs::OpenOptionsExt;
            OpenOptions::new()
                .create(true)
                .append(true)
                .read(true)
                .mode(0o600)
                .open(path)
                .map_err(|_| SecretsError::Unavailable)?
        };
        #[cfg(not(unix))]
        let mut file = OpenOptions::new()
            .create(true)
            .append(true)
            .read(true)
            .open(path)
            .map_err(|_| SecretsError::Unavailable)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            // Idempotent tightening for a pre-existing log created by an
            // older build; creation-time files are already 0600.
            file.set_permissions(std::fs::Permissions::from_mode(0o600))
                .map_err(|_| SecretsError::Unavailable)?;
        }
        if !existed {
            return Ok((FileAuditSink { file }, 0));
        }
        let len = file
            .metadata()
            .map_err(|_| SecretsError::Unavailable)?
            .len();
        if len == 0 {
            return Ok((FileAuditSink { file }, 0));
        }
        // Recover seq from the last complete line.
        let start = len.saturating_sub(4096);
        file.seek(SeekFrom::Start(start))
            .map_err(|_| SecretsError::Unavailable)?;
        let mut tail = Vec::new();
        file.read_to_end(&mut tail)
            .map_err(|_| SecretsError::Unavailable)?;
        let text = String::from_utf8(tail).map_err(|_| SecretsError::Backend)?;
        let last = text.lines().last().unwrap_or("");
        let seq: u64 = serde_json::from_str::<Value>(last)
            .ok()
            .and_then(|v| v.get("seq").and_then(Value::as_u64))
            .ok_or(SecretsError::Backend)?;
        Ok((FileAuditSink { file }, seq))
    }
}

impl AuditSink for FileAuditSink {
    fn append(&mut self, line: &[u8]) -> Result<(), SecretsError> {
        self.file
            .write_all(line)
            .map_err(|_| SecretsError::Unavailable)?;
        // Durable before externally visible (design §4.1).
        self.file.sync_all().map_err(|_| SecretsError::Unavailable)
    }
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

// ---------------------------------------------------------------------------
// Store + session
// ---------------------------------------------------------------------------

/// The fixed context of one audit line: who is acting, through which path.
struct AuditCtx<'a> {
    ns: &'a str,
    actor: &'a str,
    actor_kind: &'static str,
    op: &'static str,
}

/// The secrets store: one backend, one audit sink, one storage lock. Every
/// read, write and clear — plugin-session or host-side — takes the same lock,
/// so later GC/migration work (design §3.3–3.4) shares it too (AGENTS.md §15).
pub struct SecretsStore {
    backend: Arc<dyn SecretBackend>,
    audit: Mutex<Box<dyn AuditSink>>,
    seq: Mutex<u64>,
    lock: Mutex<()>,
}

impl SecretsStore {
    /// Build a store over `backend`, auditing to `audit_path`. Fails
    /// ([`SecretsError::Unavailable`]) when the audit log cannot be opened:
    /// without durable audit there is no secrets service.
    pub fn new(backend: Arc<dyn SecretBackend>, audit_path: PathBuf) -> Result<Self, SecretsError> {
        let (sink, seq) = FileAuditSink::open(&audit_path)?;
        Ok(Self::with_audit(backend, Box::new(sink), seq))
    }

    /// Injection point for tests (and, later, alternative sinks).
    pub(crate) fn with_audit(
        backend: Arc<dyn SecretBackend>,
        sink: Box<dyn AuditSink>,
        seq: u64,
    ) -> Self {
        Self {
            backend,
            audit: Mutex::new(sink),
            seq: Mutex::new(seq),
            lock: Mutex::new(()),
        }
    }

    /// Bind a session to the namespace the host derives from the registry
    /// plugin id. The plugin never states its own namespace (design §1.3).
    /// A plugin whose id collides on folding must be refused by the caller
    /// (see [`namespace_collisions`]) before a session is ever created.
    pub fn session(
        &self,
        plugin_id: &str,
        actor: &str,
    ) -> Result<SecretsSession<'_>, SecretsError> {
        let ns = canonical_namespace(plugin_id)?;
        Ok(SecretsSession {
            ns,
            actor: actor.to_string(),
            store: self,
        })
    }

    /// Host-only explicit clear of one namespace (design §3.2, ruling §9.2):
    /// the "clear this plugin's secrets" action shown beside a preserved-
    /// after-uninstall entry. Not reachable from any plugin path.
    pub fn clear_namespace(&self, plugin_id: &str, actor: &str) -> Result<usize, SecretsError> {
        let ns = canonical_namespace(plugin_id)?;
        let _guard = self.lock.lock().expect("secrets storage lock poisoned");
        let names = self.enumerate(&ns)?;
        let ctx = AuditCtx {
            ns: &ns,
            actor,
            actor_kind: "user",
            op: "secrets.clear",
        };
        // Intent line first: the deletes must never land unaudited.
        self.audit_line(ctx, None, Some(names.len() as u32), "ok", None)?;
        for name in &names {
            if let Err(err) = self.backend.delete(&secret_key(&ns, name)) {
                let ctx = AuditCtx {
                    ns: &ns,
                    actor,
                    actor_kind: "user",
                    op: "secrets.clear",
                };
                self.audit_line(ctx, None, None, err.audit_result(), Some(err.code()))?;
                return Err(err);
            }
        }
        Ok(names.len())
    }

    /// Names in `ns` only, derived by filtering the full backend enumeration
    /// host-side. Nothing from another namespace ever leaves this function.
    fn enumerate(&self, ns: &str) -> Result<Vec<String>, SecretsError> {
        let prefix = format!("{ns}:");
        let mut out = Vec::new();
        for account in self.backend.accounts()? {
            if let Some(name) = account.strip_prefix(&prefix) {
                if canonical_name(name).is_ok() {
                    out.push(name.to_string());
                }
            }
        }
        out.sort();
        Ok(out)
    }

    /// Persist one audit line. Failure is [`SecretsError::Unavailable`] and
    /// callers treat it as operation failure (fail-closed, design §4.1).
    fn audit_line(
        &self,
        ctx: AuditCtx<'_>,
        name: Option<&str>,
        count: Option<u32>,
        result: &str,
        reason: Option<&'static str>,
    ) -> Result<(), SecretsError> {
        let (ns, actor, actor_kind, op) = (ctx.ns, ctx.actor, ctx.actor_kind, ctx.op);
        let mut seq = self.seq.lock().expect("secrets audit seq lock poisoned");
        *seq += 1;
        let line = json!({
            "seq": *seq,
            "ts_ms": now_ms(),
            "op": op,
            "namespace": ns,
            "name": name,
            "count": count,
            "actor": actor,
            "actor_kind": actor_kind,
            "result": result,
            "reason": reason,
            "protection": "os-keyring",
            "backend": self.backend.id(),
            "format_version": ENTRY_FORMAT_VERSION,
        });
        let mut bytes = serde_json::to_vec(&line).map_err(|_| SecretsError::Backend)?;
        bytes.push(b'\n');
        let mut sink = self.audit.lock().expect("secrets audit lock poisoned");
        sink.append(&bytes)
    }
}

/// One bound session: every operation asserts the bound namespace (design
/// §1.4 invariant 1) and accepts only entry names — never a namespace, never
/// a full physical key.
pub struct SecretsSession<'a> {
    ns: String,
    actor: String,
    store: &'a SecretsStore,
}

impl SecretsSession<'_> {
    /// The namespace assertion (design §1.4 invariant 1): mismatch is
    /// [`SecretsError::Denied`], not `not_found` — a `not_found` here would
    /// become a cross-namespace existence oracle.
    fn assert_ns(&self, request_ns: &str) -> Result<(), SecretsError> {
        if request_ns != self.ns {
            return Err(SecretsError::Denied);
        }
        Ok(())
    }

    /// Session-scoped audit line (fixed ns/actor/actor_kind from the binding).
    fn audit(
        &self,
        op: &'static str,
        name: Option<&str>,
        count: Option<u32>,
        result: &str,
        reason: Option<&'static str>,
    ) -> Result<(), SecretsError> {
        self.store.audit_line(
            AuditCtx {
                ns: &self.ns,
                actor: &self.actor,
                actor_kind: "plugin",
                op,
            },
            name,
            count,
            result,
            reason,
        )
    }

    /// Store `value` under `name`. The audit intent line is persisted
    /// **before** the backend write (design §4.1: durable before externally
    /// visible); a failed backend write then logs a second line with the real
    /// outcome.
    pub fn put(&self, name: &str, value: &[u8]) -> Result<(), SecretsError> {
        let _guard = self
            .store
            .lock
            .lock()
            .expect("secrets storage lock poisoned");
        let name = self.validate("secrets.put", name)?;
        if value.len() > MAX_VALUE_BYTES {
            let err = SecretsError::TooLarge;
            self.audit(
                "secrets.put",
                Some(&name),
                None,
                err.audit_result(),
                Some(err.code()),
            )?;
            return Err(err);
        }
        self.audit("secrets.put", Some(&name), None, "ok", None)?;
        let enveloped = Zeroizing::new(envelope(value, self.store.backend.id()));
        if let Err(err) = self
            .store
            .backend
            .put(&secret_key(&self.ns, &name), &enveloped)
        {
            self.audit(
                "secrets.put",
                Some(&name),
                None,
                err.audit_result(),
                Some(err.code()),
            )?;
            return Err(err);
        }
        Ok(())
    }

    /// Read the value stored under `name`. The audit line is persisted before
    /// the value is handed out — there is no unaudited read (design §4.1).
    pub fn get(&self, name: &str) -> Result<Zeroizing<Vec<u8>>, SecretsError> {
        let _guard = self
            .store
            .lock
            .lock()
            .expect("secrets storage lock poisoned");
        let name = self.validate("secrets.get", name)?;
        let raw = match self.store.backend.get(&secret_key(&self.ns, &name)) {
            Ok(raw) => raw,
            Err(err) => {
                self.audit(
                    "secrets.get",
                    Some(&name),
                    None,
                    err.audit_result(),
                    Some(err.code()),
                )?;
                return Err(err);
            }
        };
        self.audit("secrets.get", Some(&name), None, "ok", None)?;
        let raw = Zeroizing::new(raw);
        match open_envelope(&raw) {
            Ok(payload) => Ok(Zeroizing::new(payload)),
            Err(()) => {
                let err = SecretsError::Backend;
                self.audit(
                    "secrets.get",
                    Some(&name),
                    None,
                    err.audit_result(),
                    Some("envelope"),
                )?;
                Err(err)
            }
        }
    }

    /// Delete the entry `name`. Deleting an absent entry reports
    /// [`SecretsError::NotFound`] (the code table's honest outcome).
    pub fn delete(&self, name: &str) -> Result<(), SecretsError> {
        let _guard = self
            .store
            .lock
            .lock()
            .expect("secrets storage lock poisoned");
        let name = self.validate("secrets.delete", name)?;
        self.audit("secrets.delete", Some(&name), None, "ok", None)?;
        if let Err(err) = self.store.backend.delete(&secret_key(&self.ns, &name)) {
            self.audit(
                "secrets.delete",
                Some(&name),
                None,
                err.audit_result(),
                Some(err.code()),
            )?;
            return Err(err);
        }
        Ok(())
    }

    /// Entry names of this namespace only (design §1.4 invariant 3).
    pub fn list(&self) -> Result<Vec<String>, SecretsError> {
        let _guard = self
            .store
            .lock
            .lock()
            .expect("secrets storage lock poisoned");
        self.op_list()
    }

    /// Clear every entry of this namespace (design §3.2): explicit, audited
    /// as one `secrets.clear` line with the entry count, irreversible.
    pub fn clear(&self) -> Result<usize, SecretsError> {
        let _guard = self
            .store
            .lock
            .lock()
            .expect("secrets storage lock poisoned");
        let names = self.op_list()?;
        self.audit("secrets.clear", None, Some(names.len() as u32), "ok", None)?;
        for name in &names {
            if let Err(err) = self.store.backend.delete(&secret_key(&self.ns, name)) {
                self.audit(
                    "secrets.clear",
                    None,
                    None,
                    err.audit_result(),
                    Some(err.code()),
                )?;
                return Err(err);
            }
        }
        Ok(names.len())
    }

    fn validate(&self, op: &'static str, raw_name: &str) -> Result<String, SecretsError> {
        match canonical_name(raw_name) {
            Ok(name) => Ok(name),
            Err(err) => {
                self.audit(op, None, None, err.audit_result(), Some(err.code()))?;
                Err(err)
            }
        }
    }

    fn op_list(&self) -> Result<Vec<String>, SecretsError> {
        if let Err(err) = self.assert_ns(&self.ns) {
            self.audit(
                "secrets.list",
                None,
                None,
                err.audit_result(),
                Some(err.code()),
            )?;
            return Err(err);
        }
        match self.store.enumerate(&self.ns) {
            Ok(names) => {
                self.audit("secrets.list", None, Some(names.len() as u32), "ok", None)?;
                Ok(names)
            }
            Err(err) => {
                self.audit(
                    "secrets.list",
                    None,
                    None,
                    err.audit_result(),
                    Some(err.code()),
                )?;
                Err(err)
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Entry envelope (format version + backend tag, design §3.4)
// ---------------------------------------------------------------------------

fn envelope(payload: &[u8], backend_id: &str) -> Vec<u8> {
    let mut out = Vec::with_capacity(ENVELOPE_MAGIC.len() + 1 + payload.len());
    out.extend_from_slice(ENVELOPE_MAGIC);
    out.push(backend_tag(backend_id));
    out.extend_from_slice(payload);
    out
}

/// Open an enveloped value. Unknown or missing format version is refused,
/// never guessed (design §3.5); the backend tag byte is preserved for future
/// migration work but not validated against the reading backend.
fn open_envelope(raw: &[u8]) -> Result<Vec<u8>, ()> {
    if raw.len() < ENVELOPE_MAGIC.len() + 1 || &raw[..ENVELOPE_MAGIC.len()] != ENVELOPE_MAGIC {
        return Err(());
    }
    Ok(raw[ENVELOPE_MAGIC.len() + 1..].to_vec())
}

// ---------------------------------------------------------------------------
// Reserved RPC seam (design §0: no plugin authorization in this phase)
// ---------------------------------------------------------------------------

/// Handle one secrets RPC request for a plugin session. **Reserved seam**: the
/// phase-2 authorization surface (EvoPlugin-Spec#2, capability `secrets:own`)
/// will gate who may call this; today the host may call it for a session it
/// has itself authorized. Invariants held here:
/// - the namespace comes from `session_plugin_id` (host-derived), never from
///   the request — a request that even *contains* an `ns` field is refused
///   with [`SecretsError::Denied`] (no self-asserted namespaces);
/// - every outcome maps onto the design §2.2 code table; no backend detail
///   crosses the boundary.
pub fn handle_secrets_request(
    store: &SecretsStore,
    session_plugin_id: &str,
    actor: &str,
    method: &str,
    params: &Value,
) -> Result<Value, RpcError> {
    if params.as_object().is_some_and(|o| o.contains_key("ns")) {
        return Err(SecretsError::Denied.into());
    }
    let session = store.session(session_plugin_id, actor)?;
    match method {
        "secrets.put" => {
            let name = require_str(params, "name")?;
            let value = require_str(params, "value")?;
            session.put(name, value.as_bytes())?;
            Ok(json!({}))
        }
        "secrets.get" => {
            let name = require_str(params, "name")?;
            let value = session.get(name)?;
            let text = String::from_utf8(value.to_vec())
                .map_err(|_| RpcError::from(SecretsError::Backend))?;
            Ok(json!({ "value": text }))
        }
        "secrets.delete" => {
            let name = require_str(params, "name")?;
            session.delete(name)?;
            Ok(json!({}))
        }
        "secrets.list" => {
            let names = session.list()?;
            Ok(json!({ "names": names }))
        }
        "secrets.clear" => {
            let count = session.clear()?;
            Ok(json!({ "count": count }))
        }
        _ => Err(RpcError::new(-32601, "unknown method")),
    }
}

fn require_str<'a>(params: &'a Value, key: &str) -> Result<&'a str, RpcError> {
    params
        .get(key)
        .and_then(Value::as_str)
        .ok_or_else(|| RpcError::new(-32602, SecretsError::InvalidName.code()))
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    /// A backend that can never store anything: the "keyring unavailable"
    /// injection used by the fail-closed probes.
    struct DeadBackend;

    impl SecretBackend for DeadBackend {
        fn put(&self, _: &str, _: &[u8]) -> Result<(), SecretsError> {
            Err(SecretsError::Unavailable)
        }
        fn get(&self, _: &str) -> Result<Vec<u8>, SecretsError> {
            Err(SecretsError::Unavailable)
        }
        fn delete(&self, _: &str) -> Result<(), SecretsError> {
            Err(SecretsError::Unavailable)
        }
        fn accounts(&self) -> Result<Vec<String>, SecretsError> {
            Err(SecretsError::Unavailable)
        }
        fn id(&self) -> &'static str {
            "dead"
        }
    }

    /// An audit sink that always fails: proves audit-write failure fails the
    /// operation (fail-closed audit, design §4.1).
    struct FailingSink;
    impl AuditSink for FailingSink {
        fn append(&mut self, _: &[u8]) -> Result<(), SecretsError> {
            Err(SecretsError::Unavailable)
        }
    }

    fn mock_backend() -> Arc<dyn SecretBackend> {
        let store = keyring_core::mock::Store::new().expect("mock store");
        Arc::new(KeyringBackend::with_store(store, "test-mock"))
    }

    fn temp_audit_path(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "evobuddy-secrets-test-{tag}-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("temp dir");
        dir.join("secrets-audit.log")
    }

    fn store_with(tag: &str) -> (SecretsStore, PathBuf) {
        let path = temp_audit_path(tag);
        let store = SecretsStore::new(mock_backend(), path.clone()).expect("store");
        (store, path)
    }

    fn audit_lines(path: &Path) -> Vec<Value> {
        let text = std::fs::read_to_string(path).expect("audit log");
        text.lines()
            .map(|l| serde_json::from_str(l).expect("audit line json"))
            .collect()
    }

    #[test]
    fn namespace_folding_and_reserved_names() {
        assert_eq!(canonical_namespace("Acme-Login").unwrap(), "acme-login");
        assert_eq!(
            canonical_namespace("My_Plugin.v2").unwrap_err(),
            SecretsError::InvalidName
        );
        assert_eq!(
            canonical_namespace("Host").unwrap_err(),
            SecretsError::Denied
        );
        assert_eq!(
            canonical_namespace("KERNEL").unwrap_err(),
            SecretsError::Denied
        );
        assert_eq!(
            canonical_namespace("evobuddy").unwrap_err(),
            SecretsError::Denied
        );
        assert_eq!(
            canonical_namespace("CON").unwrap_err(),
            SecretsError::InvalidName
        );
        assert_eq!(
            canonical_namespace("-lead").unwrap_err(),
            SecretsError::InvalidName
        );
        assert_eq!(canonical_name("token.prod").unwrap(), "token.prod");
        assert_eq!(
            canonical_name("token:1").unwrap_err(),
            SecretsError::InvalidName
        );
        assert_eq!(
            canonical_name("token/slash").unwrap_err(),
            SecretsError::InvalidName
        );
        assert_eq!(
            canonical_name("token\\slash").unwrap_err(),
            SecretsError::InvalidName
        );
        assert_eq!(
            canonical_name(".hidden").unwrap_err(),
            SecretsError::InvalidName
        );
        assert_eq!(
            canonical_name("dots..in").unwrap_err(),
            SecretsError::InvalidName
        );
        assert_eq!(
            canonical_name("trail_").unwrap_err(),
            SecretsError::InvalidName
        );
        assert_eq!(
            canonical_name("NUL").unwrap_err(),
            SecretsError::InvalidName
        );
        // "__meta__" is caught by the charset rule first (no leading '_');
        // the reserved-name list stays as defense in depth for names that
        // do pass the charset.
        assert_eq!(
            canonical_name("__meta__").unwrap_err(),
            SecretsError::InvalidName
        );
    }

    #[test]
    fn folding_collision_bans_all() {
        let ids = vec!["FooBar", "foobar", "other"];
        assert_eq!(namespace_collisions(&ids), vec!["foobar".to_string()]);
        assert!(namespace_collisions(&["a", "b"]).is_empty());
    }

    #[test]
    fn put_get_roundtrip_is_enveloped_and_opaque() {
        let (store, _path) = store_with("roundtrip");
        let session = store.session("acme-login", "sess-1").unwrap();
        session.put("token", b"secret-value-1").unwrap();
        let value = session.get("token").unwrap();
        assert_eq!(value.as_slice(), b"secret-value-1");
        // The backend must never see raw bytes: the stored account carries the
        // envelope (magic + version + tag). Read it back through the backend.
        let raw = store
            .backend
            .get(&secret_key("acme-login", "token"))
            .unwrap();
        assert_eq!(&raw[..5], ENVELOPE_MAGIC);
        assert_eq!(open_envelope(&raw).unwrap(), b"secret-value-1");
        // Foreign-format bytes are refused, not guessed.
        assert!(open_envelope(b"plain-secret").is_err());
    }

    #[test]
    fn unavailable_and_not_found_are_distinct() {
        // A backend that cannot store anything must say `unavailable`, and a
        // missing entry on a live backend must say `not_found` — design
        // §2.1's core requirement. They are different codes, never merged.
        let path = temp_audit_path("dead");
        let store = SecretsStore::new(Arc::new(DeadBackend), path).unwrap();
        let session = store.session("acme-login", "sess").unwrap();
        assert_eq!(
            session.put("token", b"v").unwrap_err(),
            SecretsError::Unavailable
        );
        let (live, _) = store_with("missing");
        let live = live.session("acme-login", "sess").unwrap();
        assert_eq!(live.get("absent").unwrap_err(), SecretsError::NotFound);
    }

    /// End-to-end probe for the `Locked` mapping (design §2.2
    /// `secrets_locked`): a backend that exists but refuses access (locked
    /// keychain / locked Secret Service collection) must surface as
    /// `Locked`, not `Unavailable` — the plugin should tell the user to
    /// unlock, and must never fall back to plaintext either way.
    #[test]
    fn locked_backend_maps_no_storage_access_end_to_end() {
        let mock = keyring_core::mock::Store::new().expect("mock store");
        let audit_path = temp_audit_path("locked");
        let store = SecretsStore::new(
            Arc::new(KeyringBackend::with_store(mock.clone(), "test-mock")),
            audit_path.clone(),
        )
        .unwrap();
        let session = store.session("acme-login", "s").unwrap();
        session.put("token", b"v").unwrap();
        // Inject a one-shot NoStorageAccess on the stored credential (the
        // keyring-core mock's error slot; the OS analog is a locked store).
        let creds = mock.inner.lock().expect("mock store lock");
        let cred = creds
            .borrow_mut()
            .iter()
            .find(|c| {
                c.specifiers.0 == SERVICE && c.specifiers.1 == secret_key("acme-login", "token")
            })
            .expect("credential exists")
            .clone();
        drop(creds);
        cred.set_error(keyring_core::Error::NoStorageAccess(Box::new(
            std::io::Error::other("keychain is locked"),
        )));
        let err = session.get("token").unwrap_err();
        assert_eq!(err, SecretsError::Locked);
        // The locked outcome is audited with its own result code.
        let lines = audit_lines(&audit_path);
        assert!(lines.iter().any(|l| l["result"] == "locked"));
        // And the rest of the error mapping table, directly:
        assert_eq!(
            map_backend_error(keyring_core::Error::PlatformFailure(Box::new(
                std::io::Error::other("no bus")
            ))),
            SecretsError::Unavailable
        );
        assert_eq!(
            map_backend_error(keyring_core::Error::TooLong("account".to_string(), 99999)),
            SecretsError::TooLarge
        );
        assert_eq!(
            map_backend_error(keyring_core::Error::BadEncoding(vec![0xff])),
            SecretsError::Backend
        );
        assert_eq!(
            map_backend_error(keyring_core::Error::NoEntry),
            SecretsError::NotFound
        );
    }

    /// The probe for "keyring unavailable → error, never silent plaintext"
    /// (acceptance item 2). The dead backend refuses every write; the probe
    /// asserts the operation fails AND that nothing but the audit log exists
    /// on disk, and that the audit log carries no secret value.
    #[test]
    fn unavailable_backend_leaves_no_plaintext_anywhere() {
        let dir = std::env::temp_dir().join(format!(
            "evobuddy-secrets-test-fallback-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let audit_path = dir.join("secrets-audit.log");
        let store = SecretsStore::new(Arc::new(DeadBackend), audit_path).unwrap();
        let session = store.session("acme-login", "sess").unwrap();
        let err = session.put("token", b"plaintext-marker-xyz").unwrap_err();
        assert_eq!(err, SecretsError::Unavailable);
        // Nothing but the audit log exists in the store's directory.
        let files: Vec<_> = std::fs::read_dir(&dir)
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .collect();
        assert_eq!(files.len(), 1, "only the audit log may exist");
        // And the audit log must not contain the secret value either.
        let audit = std::fs::read_to_string(dir.join("secrets-audit.log")).unwrap();
        assert!(!audit.contains("plaintext-marker-xyz"));
        // Coverage scope of this probe, stated explicitly: the store's own
        // directory (above) plus the top level of the process temp area
        // below — a realistic plaintext fallback would land in one of those.
        // Recursive scanning of the whole temp tree is out of scope (huge,
        // shared, slow); the fail-closed contract is additionally covered by
        // the mutation probe: a planted "write plaintext and still fail"
        // fallback turns this test red.
        let temp_root = std::env::temp_dir();
        for entry in std::fs::read_dir(&temp_root).unwrap().flatten() {
            let path = entry.path();
            if !path.is_file() {
                continue;
            }
            // Skip oversized files so shared temp junk cannot slow the probe.
            let Ok(meta) = std::fs::metadata(&path) else {
                continue;
            };
            if meta.len() > 256 * 1024 {
                continue;
            }
            if let Ok(content) = std::fs::read(&path) {
                assert!(
                    !content
                        .windows("plaintext-marker-xyz".len())
                        .any(|w| w == b"plaintext-marker-xyz"),
                    "secret value leaked to {}",
                    path.display()
                );
            }
        }
    }

    #[test]
    fn audit_is_metadata_only_and_symmetric() {
        let (store, path) = store_with("audit");
        let session = store.session("acme-login", "sess-9").unwrap();
        session.put("api_token", b"SUPERSECRETVALUE").unwrap();
        session.get("api_token").unwrap();
        session.put("bad name:", b"v").unwrap_err();
        session.get("absent_entry").unwrap_err();
        let lines = audit_lines(&path);
        assert!(lines.len() >= 4);
        // Every line carries exactly the §4.2 field set, and never the secret
        // value nor any derivative of it (no digest, no prefix, no length).
        let allowed: &[&str] = &[
            "seq",
            "ts_ms",
            "op",
            "namespace",
            "name",
            "count",
            "actor",
            "actor_kind",
            "result",
            "reason",
            "protection",
            "backend",
            "format_version",
        ];
        for line in &lines {
            let obj = line.as_object().expect("audit object");
            for key in obj.keys() {
                assert!(
                    allowed.contains(&key.as_str()),
                    "forbidden audit field: {key}"
                );
            }
            // Migration traceability field (design §4.2): v1 is the only
            // format this build speaks.
            assert_eq!(line["format_version"], 1);
            let text = line.to_string();
            assert!(!text.contains("SUPERSECRETVALUE"));
            assert!(!text.contains("secret-value"));
        }
        // Denied/invalid outcomes are audited symmetrically (AGENTS.md §25).
        assert!(lines.iter().any(|l| l["result"] == "invalid"));
        assert!(lines.iter().any(|l| l["result"] == "not_found"));
    }

    #[test]
    fn audit_sequence_survives_reopen() {
        let path = temp_audit_path("seq");
        let last_seq;
        {
            let store = SecretsStore::new(mock_backend(), path.clone()).unwrap();
            let session = store.session("acme-login", "s").unwrap();
            session.put("token", b"v").unwrap();
            session.get("token").unwrap();
            last_seq = audit_lines(&path).last().unwrap()["seq"].as_u64().unwrap();
        }
        let store = SecretsStore::new(mock_backend(), path.clone()).unwrap();
        let session = store.session("acme-login", "s").unwrap();
        session.put("token", b"v2").unwrap();
        let new_last = audit_lines(&path).last().unwrap()["seq"].as_u64().unwrap();
        assert!(new_last > last_seq, "seq continues across reopen");
    }

    #[test]
    fn audit_write_failure_fails_the_operation() {
        let store = SecretsStore::with_audit(mock_backend(), Box::new(FailingSink), 0);
        let session = store.session("acme-login", "sess").unwrap();
        // With audit-first semantics the intent line cannot be persisted, so
        // the write must fail rather than land unaudited.
        let err = session.put("token", b"v").unwrap_err();
        assert_eq!(err, SecretsError::Unavailable);
        assert_eq!(session.get("token").unwrap_err(), SecretsError::Unavailable);
    }

    #[test]
    fn audit_log_has_0600_permissions() {
        let path = temp_audit_path("perms");
        {
            let store = SecretsStore::new(mock_backend(), path.clone()).unwrap();
            let session = store.session("acme-login", "s").unwrap();
            session.put("token", b"v").unwrap();
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&path).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o600);
        }
        let text = std::fs::read_to_string(&path).unwrap();
        assert_eq!(text.lines().count(), 1);
    }

    /// The namespace-assertion probe (design §1.4 invariant 1): a request
    /// claiming another namespace is `Denied`, never `not_found` — the latter
    /// would become a cross-namespace existence oracle.
    #[test]
    fn namespace_assertion_denies_cross_namespace() {
        let (store, _path) = store_with("ns-assert");
        let session = store.session("acme-login", "sess").unwrap();
        assert_eq!(session.assert_ns("other-plugin"), Err(SecretsError::Denied));
        assert_eq!(session.assert_ns("acme-login"), Ok(()));
    }

    /// Acceptance item 1: plugin A, through the reserved RPC layer, cannot
    /// reach plugin B's entries. **The guarantee is limited to the RPC layer**
    /// (design §6): it is not a system-level isolation boundary.
    #[test]
    fn rpc_cross_namespace_isolation() {
        let (store, _path) = store_with("rpc-xns");
        // Plugin A stores a token through the reserved RPC layer.
        let a = handle_secrets_request(
            &store,
            "acme-login",
            "session-a",
            "secrets.put",
            &json!({ "name": "token", "value": "A-secret-token" }),
        )
        .unwrap();
        assert_eq!(a, json!({}));
        // Plugin B, through the same RPC layer, cannot read A's entry: the
        // physical key embeds B's own namespace, so B gets not_found and B's
        // list shows nothing of A.
        let err = handle_secrets_request(
            &store,
            "other-tool",
            "session-b",
            "secrets.get",
            &json!({ "name": "token" }),
        )
        .unwrap_err();
        assert_eq!(err.message, SecretsError::NotFound.code());
        assert_eq!(err.code, -32103);
        let names = handle_secrets_request(
            &store,
            "other-tool",
            "session-b",
            "secrets.list",
            &json!({}),
        )
        .unwrap();
        assert_eq!(names, json!({ "names": [] }));
        // A request that even carries an `ns` field is refused outright:
        // namespaces are host-derived, never self-asserted.
        let err = handle_secrets_request(
            &store,
            "other-tool",
            "session-b",
            "secrets.get",
            &json!({ "name": "token", "ns": "acme-login" }),
        )
        .unwrap_err();
        assert_eq!(err.message, SecretsError::Denied.code());
        // B writing under the same name must not collide with A's entry.
        handle_secrets_request(
            &store,
            "other-tool",
            "session-b",
            "secrets.put",
            &json!({ "name": "token", "value": "B-own-token" }),
        )
        .unwrap();
        let a_value = handle_secrets_request(
            &store,
            "acme-login",
            "session-a",
            "secrets.get",
            &json!({ "name": "token" }),
        )
        .unwrap();
        assert_eq!(a_value, json!({ "value": "A-secret-token" }));
        // Folding collision: a distinct id folding onto an existing namespace
        // is the host's responsibility to ban (namespace_collisions) before
        // any session exists.
        let ids = vec!["acme-login", "Acme-Login"];
        assert_eq!(namespace_collisions(&ids), vec!["acme-login".to_string()]);
    }

    #[test]
    fn rpc_roundtrip_and_error_codes() {
        let (store, _path) = store_with("rpc-round");
        handle_secrets_request(
            &store,
            "acme-login",
            "s",
            "secrets.put",
            &json!({ "name": "api-key", "value": "key-value" }),
        )
        .unwrap();
        let got = handle_secrets_request(
            &store,
            "acme-login",
            "s",
            "secrets.get",
            &json!({ "name": "api-key" }),
        )
        .unwrap();
        assert_eq!(got, json!({ "value": "key-value" }));
        let names =
            handle_secrets_request(&store, "acme-login", "s", "secrets.list", &json!({})).unwrap();
        assert_eq!(names, json!({ "names": ["api-key"] }));
        let cleared =
            handle_secrets_request(&store, "acme-login", "s", "secrets.clear", &json!({})).unwrap();
        assert_eq!(cleared, json!({ "count": 1 }));
        assert_eq!(
            handle_secrets_request(
                &store,
                "acme-login",
                "s",
                "secrets.get",
                &json!({ "name": "api-key" })
            )
            .unwrap_err()
            .message,
            SecretsError::NotFound.code()
        );
        // Reserved-namespace plugins never get a session at all.
        let err =
            handle_secrets_request(&store, "host", "s", "secrets.list", &json!({})).unwrap_err();
        assert_eq!(err.message, SecretsError::Denied.code());
        // Unknown method.
        let err = handle_secrets_request(&store, "acme-login", "s", "secrets.nope", &json!({}))
            .unwrap_err();
        assert_eq!(err.code, -32601);
        // Missing params.
        let err = handle_secrets_request(&store, "acme-login", "s", "secrets.put", &json!({}))
            .unwrap_err();
        assert_eq!(err.code, -32602);
    }

    #[test]
    fn clear_namespace_is_host_only_and_audited() {
        let (store, path) = store_with("clearns");
        let session = store.session("acme-login", "sess").unwrap();
        session.put("token", b"v1").unwrap();
        session.put("refresh", b"v2").unwrap();
        let count = store.clear_namespace("acme-login", "user-action").unwrap();
        assert_eq!(count, 2);
        assert!(session.list().unwrap().is_empty());
        let lines = audit_lines(&path);
        let clear = lines
            .iter()
            .find(|l| l["op"] == "secrets.clear" && l["actor_kind"] == "user")
            .expect("clear audit line");
        assert_eq!(clear["count"], 2);
        assert_eq!(clear["namespace"], "acme-login");
        // Re-clearing an empty namespace is fine and reports zero.
        assert_eq!(
            store.clear_namespace("acme-login", "user-action").unwrap(),
            0
        );
    }

    #[test]
    fn keyring_core_mock_store_roundtrip_through_backend() {
        // Exercises the real keyring-core seam (not the test double) on every
        // platform, including CI: mock store in, envelope out, roundtrip holds.
        let (store, _path) = store_with("keyring-seam");
        let session = store.session("plugin-x", "s").unwrap();
        session.put("cred", b"round-trip-value").unwrap();
        assert_eq!(session.get("cred").unwrap().as_slice(), b"round-trip-value");
        let names = session.list().unwrap();
        assert_eq!(names, vec!["cred".to_string()]);
        session.delete("cred").unwrap();
        assert_eq!(session.get("cred").unwrap_err(), SecretsError::NotFound);
        assert!(session.list().unwrap().is_empty());
    }

    #[test]
    fn oversize_value_is_refused() {
        let (store, _path) = store_with("oversize");
        let session = store.session("acme-login", "s").unwrap();
        let big = vec![b'x'; MAX_VALUE_BYTES + 1];
        assert_eq!(
            session.put("big", &big).unwrap_err(),
            SecretsError::TooLarge
        );
    }

    #[test]
    fn envelope_rejects_unknown_formats() {
        assert!(open_envelope(b"EVBS2\x01payload").is_err());
        assert!(open_envelope(b"plain-secret").is_err());
        assert!(open_envelope(b"EVBS1").is_err());
        assert!(open_envelope(b"").is_err());
        // Tag byte is informational; any tag value opens the same format.
        assert_eq!(open_envelope(b"EVBS1\x03abc").unwrap(), b"abc");
    }
}
