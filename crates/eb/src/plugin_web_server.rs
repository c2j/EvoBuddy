//! Localhost server for out-of-process plugin workbenches.
//!
//! Sibling of [`crate::preview_web_server`], not a replacement: that one
//! serves the CodeMirror artifact preview on its own token; this one serves
//! every discovered external plugin's `web_dir` under a **capability URL** —
//! `/t/<32-hex-token>/plugins/<id>/...` — so multi-file Vite SPAs keep their
//! token on every relative subresource (a `?token=` query would be dropped by
//! `./assets/*.js`).
//!
//! The token is **per plugin**: `SHA-256(server_secret ‖ id)[0..16]`. The id is
//! inside the token, so a page that keeps its own token but rewrites the path to
//! another plugin fails the comparison and gets the same 404 as any other bad
//! token (§4).
//!
//! Routes under the capability prefix:
//!
//! | path                              | method | purpose                          |
//! |-----------------------------------|--------|----------------------------------|
//! | `/` … static files                | GET    | `web_dir` contents, SPA fallback |
//! | `/__eb_bridge.js`                 | GET    | generated bridge script          |
//! | `/events`                         | GET    | SSE stream (1–2 per plugin)      |
//! | `/rpc`                            | POST   | `{cmd,args}` → `rpc.invoke`      |
//! | `/action`                         | POST   | host actions (draft prompt)      |
//!
//! The same Host-header whitelist and Origin / `Sec-Fetch-Site` checks as
//! `preview_web_server` apply to every request, plus `canonicalize()`
//! containment for static files and `nosniff` / `no-store` on every response.
//! SSE streams live in their own pool: they never count against the 32
//! short-connection slots.

use std::collections::HashMap;
use std::fs::File;
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::mpsc::{channel, sync_channel, SyncSender};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use serde_json::{json, Value};
use sha2::{Digest, Sha256};

use crate::preview_session::random_16;

const HEADER_LIMIT: usize = 16 * 1024;
const BODY_LIMIT: usize = 8 * 1024 * 1024;
const MAX_CONNECTIONS: usize = 32;
const READ_TIMEOUT: Duration = Duration::from_secs(5);
/// Longest an SSE stream may go without a frame before the `: ping` comment.
const SSE_HEARTBEAT: Duration = Duration::from_secs(15);
/// Hard ceiling on concurrent SSE streams across all plugins.
const MAX_SSE_STREAMS: usize = 32;
/// Per-plugin SSE budget (§4.3.2): the bridge multiplexes topics on one stream.
const MAX_SSE_PER_PLUGIN: usize = 2;

/// Frames a single SSE subscriber may fall behind by. A reader that stops
/// draining is dropped rather than growing without bound, so `emit` never
/// blocks the event thread and one stalled page cannot pin memory.
const SSE_QUEUE: usize = 64;

/// A socket that cannot take a heartbeat within this long is gone.
/// `set_read_timeout` says nothing about writes, so the bound is explicit.
const SSE_WRITE_TIMEOUT: Duration = Duration::from_secs(5);

/// The generated bridge. Served verbatim at `__eb_bridge.js`; relative URLs
/// (`./rpc`, `./events`, `./action`) resolve inside the capability prefix.
const BRIDGE_JS: &str = include_str!("../assets/eb-bridge.js");

/// One plugin's SSE subscriber list. The bridge holds at most
/// [`MAX_SSE_PER_PLUGIN`] streams; each carries every topic the plugin emits.
#[derive(Default)]
struct PluginBus {
    subs: Vec<SseSub>,
}

/// A subscriber is `(id, sender)` so disconnect cleanup never confuses two
/// clones of the same channel type.
struct SseSub {
    id: u64,
    tx: SyncSender<String>,
}

static NEXT_SUB_ID: AtomicUsize = AtomicUsize::new(1);

/// Test hook: unit tests cannot reach the ext-loader registry, so roots may
/// be registered directly. Empty in production.
static ROOT_OVERRIDE: Mutex<Option<HashMap<String, (PathBuf, String)>>> = Mutex::new(None);

#[cfg(test)]
fn register_root_override(plugin_id: &str, root: PathBuf, entry: &str) {
    ROOT_OVERRIDE
        .lock()
        .unwrap()
        .get_or_insert_with(HashMap::new)
        .insert(plugin_id.to_string(), (root, entry.to_string()));
}

fn resolve_web_root(plugin_id: &str) -> Option<(PathBuf, String)> {
    if let Ok(map) = ROOT_OVERRIDE.lock() {
        if let Some(found) = map.as_ref().and_then(|map| map.get(plugin_id)) {
            return Some(found.clone());
        }
    }
    eb_plugin_ext_loader::web_root(plugin_id)
}

static BUS: Mutex<Option<HashMap<String, PluginBus>>> = Mutex::new(None);

fn bus_map() -> &'static Mutex<Option<HashMap<String, PluginBus>>> {
    &BUS
}

/// Plugin id charset, mirrored from the manifest validator.
fn valid_plugin_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 64
        && id
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
        && id.chars().next().is_some_and(|c| c.is_ascii_alphanumeric())
}

/// Forward one plugin event to its SSE subscribers. Called from the
/// ext-loader's event sink (backend `event.emit`) and from host code that
/// needs to reach the page (`host.context_open`).
pub fn emit(plugin_id: &str, topic: &str, payload: Value) {
    if topic.contains('\n') || topic.contains('\r') {
        return;
    }
    let frame = format!("event: {topic}\ndata: {}\n\n", payload);
    let mut guard = match bus_map().lock() {
        Ok(guard) => guard,
        Err(_) => return,
    };
    let Some(buses) = guard.as_mut() else { return };
    let Some(bus) = buses.get_mut(plugin_id) else { return };
    // `try_send` is the whole eviction policy: `Full` means the page stopped
    // reading, `Disconnected` means it closed. Either way the subscriber's own
    // loop sees the dropped sender and releases its slot.
    bus.subs.retain(|sub| sub.tx.try_send(frame.clone()).is_ok());
}

/// Host actions arriving over HTTP `/action`. The shell installs the real
/// handler; the default below only knows `draft_chat_prompt`.
type ActionFn = Arc<dyn Fn(&str, &str, &Value) + Send + Sync>;
static ACTION_HANDLER: Mutex<Option<ActionFn>> = Mutex::new(None);
static PENDING_DRAFTS: Mutex<Vec<String>> = Mutex::new(Vec::new());
/// Set when a draft was queued since the shell last looked; the eager apply
/// drains `PENDING_DRAFTS` before `refresh` runs, so the drawer-reveal
/// decision needs this separate signal (§3.4).
static DRAFTS_PENDING: AtomicBool = AtomicBool::new(false);
/// `eb-action://` URIs awaiting routing on the GTK main thread (§3.4).
static PENDING_NAV: Mutex<Vec<String>> = Mutex::new(Vec::new());

pub fn set_action_handler(handler: ActionFn) {
    if let Ok(mut slot) = ACTION_HANDLER.lock() {
        *slot = Some(handler);
    }
}

/// Draft prompts queued by `draft_chat_prompt` (bridge or backend
/// `host.action`), oldest first. The composer drains them on refresh.
pub fn take_pending_drafts() -> Vec<String> {
    PENDING_DRAFTS
        .lock()
        .map(|mut drafts| std::mem::take(&mut *drafts))
        .unwrap_or_default()
}

/// Called (on the HTTP/plugin thread) whenever a draft is queued, so the
/// shell can schedule a main-loop repaint. Must be `Send + Sync`; the shell
/// marshals onto the GTK main context itself.
type DraftNotifier = Arc<dyn Fn() + Send + Sync>;
static DRAFT_NOTIFIER: Mutex<Option<DraftNotifier>> = Mutex::new(None);

pub fn set_draft_notifier(notifier: DraftNotifier) {
    if let Ok(mut slot) = DRAFT_NOTIFIER.lock() {
        *slot = Some(notifier);
    }
}

/// `eb-action:` URIs queued by `open_eb_action` actions, oldest first. The
/// shell drains them, validates the target and routes — the web server never
/// decides navigation itself.
pub fn take_pending_nav_uris() -> Vec<String> {
    PENDING_NAV
        .lock()
        .map(|mut uris| std::mem::take(&mut *uris))
        .unwrap_or_default()
}

/// Called (on the HTTP/plugin thread) whenever a nav URI is queued.
type NavNotifier = Arc<dyn Fn() + Send + Sync>;
static NAV_NOTIFIER: Mutex<Option<NavNotifier>> = Mutex::new(None);

pub fn set_nav_notifier(notifier: NavNotifier) {
    if let Ok(mut slot) = NAV_NOTIFIER.lock() {
        *slot = Some(notifier);
    }
}

fn queue_nav(uri: &str) {
    if uri.is_empty() || uri.len() > 4096 {
        return;
    }
    if let Ok(mut uris) = PENDING_NAV.lock() {
        uris.push(uri.to_string());
    }
    if let Ok(slot) = NAV_NOTIFIER.lock() {
        if let Some(notify) = slot.as_ref() {
            notify();
        }
    }
}

/// Whether drafts arrived since the last call. Consume-on-read.
pub fn take_drafts_pending() -> bool {
    DRAFTS_PENDING.swap(false, Ordering::AcqRel)
}

fn queue_draft(prompt: &str) {
    if prompt.is_empty() {
        return;
    }
    DRAFTS_PENDING.store(true, Ordering::Release);
    if let Ok(mut drafts) = PENDING_DRAFTS.lock() {
        drafts.push(prompt.to_string());
    }
    if let Ok(slot) = DRAFT_NOTIFIER.lock() {
        if let Some(notify) = slot.as_ref() {
            notify();
        }
    }
}

struct Ctx {
    /// Per-run secret; each plugin's token is derived from it, never this value.
    secret: [u8; 16],
    port: u16,
    inflight: AtomicUsize,
    sse_streams: AtomicUsize,
}

pub struct PluginServer {
    port: u16,
    inner: Arc<Ctx>,
    shutdown: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

impl PluginServer {
    pub fn port(&self) -> u16 {
        self.port
    }

    /// The capability token of one plugin. `None` for an id outside the manifest
    /// charset, which is what `capability_path` refuses too.
    pub fn token_for(&self, plugin_id: &str) -> Option<String> {
        if !valid_plugin_id(plugin_id) {
            return None;
        }
        Some(encode_hex(&derive_token(&self.inner.secret, plugin_id)))
    }

    /// `http://127.0.0.1:{port}/t/{token}/plugins/{id}/{entry}` — the URL a
    /// workbench WebView loads, with the token of that plugin only. `None` when
    /// the plugin or its web_dir is unknown to the ext loader.
    pub fn workbench_url(&self, plugin_id: &str) -> Option<String> {
        let (_, entry) = resolve_web_root(plugin_id)?;
        let token = self.token_for(plugin_id)?;
        Some(format!(
            "http://127.0.0.1:{}/t/{}/plugins/{}/{}",
            self.port, token, plugin_id, entry
        ))
    }
}

impl Drop for PluginServer {
    fn drop(&mut self) {
        self.shutdown.store(true, Ordering::SeqCst);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

static SHARED: Mutex<Option<Arc<PluginServer>>> = Mutex::new(None);

/// Start the shared server and wire the ext-loader's event/action sinks.
/// Idempotent; a failed bind leaves `None` and workbench URLs unavailable.
pub fn ensure() {
    let mut guard = match SHARED.lock() {
        Ok(guard) => guard,
        Err(_) => return,
    };
    if guard.is_some() {
        return;
    }
    // Route backend `event.emit` frames into the SSE buses. The sink is a
    // process-wide slot; installing it here covers every discovered plugin.
    eb_plugin_ext_loader::set_event_sink(Arc::new(|plugin, topic, payload| {
        emit(plugin, topic, payload);
    }));
    // Backend `host.action` frames reuse the page action routing, so a draft or
    // an `eb-action://` jump behaves identically whichever side sent it. The
    // loader has already narrowed these to the built-in types.
    eb_plugin_ext_loader::set_host_action_handler(Arc::new(|_plugin, kind, params| {
        apply_action(kind, params);
    }));
    let Ok(server) = start() else {
        eprintln!("[evobuddy] plugin web server failed to bind");
        return;
    };
    *guard = Some(Arc::new(server));
}

/// The workbench URL for a plugin, starting the server on first use.
pub fn workbench_url(plugin_id: &str) -> Option<String> {
    ensure();
    SHARED
        .lock()
        .ok()?
        .as_ref()
        .and_then(|server| server.workbench_url(plugin_id))
}

fn start() -> std::io::Result<PluginServer> {
    let listener = TcpListener::bind("127.0.0.1:0")?;
    listener.set_nonblocking(true)?;
    let port = listener.local_addr()?.port();
    let secret = random_16()?;
    let ctx = Arc::new(Ctx {
        secret,
        port,
        inflight: AtomicUsize::new(0),
        sse_streams: AtomicUsize::new(0),
    });
    let shutdown = Arc::new(AtomicBool::new(false));
    let accept_ctx = Arc::clone(&ctx);
    let accept_shutdown = Arc::clone(&shutdown);
    let thread = thread::spawn(move || accept_loop(listener, accept_ctx, accept_shutdown));
    Ok(PluginServer {
        port,
        inner: ctx,
        shutdown,
        thread: Some(thread),
    })
}

fn accept_loop(listener: TcpListener, ctx: Arc<Ctx>, shutdown: Arc<AtomicBool>) {
    while !shutdown.load(Ordering::SeqCst) {
        match listener.accept() {
            Ok((mut stream, _)) => {
                if ctx.inflight.load(Ordering::SeqCst) >= MAX_CONNECTIONS {
                    let _ = write_response(&mut stream, too_many());
                    continue;
                }
                let connection_ctx = Arc::clone(&ctx);
                let mut slot = Slot::arm(Arc::clone(&connection_ctx));
                thread::spawn(move || {
                    // Whether this connection ends as an ordinary response, an
                    // error, or a long-lived stream, the slot is released once:
                    // `serve_connection` hands it off or its drop does.
                    let _ = serve_connection(stream, &connection_ctx, &mut slot);
                });
            }
            Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => {
                thread::sleep(Duration::from_millis(10));
            }
            Err(err) if err.kind() == std::io::ErrorKind::Interrupted => {}
            Err(_) => break,
        }
    }
}

/// One short-connection slot: armed at accept, released exactly once.
///
/// Two independent releases used to be possible. The SSE hand-off subtracted
/// inside `serve_connection`, and the accept-loop guard subtracted again
/// whenever that stream then returned `Err` — which includes a client that
/// resets the socket before the handshake reaches it. `inflight` is a `usize`,
/// so the extra subtraction wrapped it, and `inflight >= MAX_CONNECTIONS` held
/// forever after: one aborted stream was enough to make the whole server refuse
/// every later connection until the host restarted.
struct Slot {
    ctx: Arc<Ctx>,
    armed: bool,
}

impl Slot {
    fn arm(ctx: Arc<Ctx>) -> Self {
        ctx.inflight.fetch_add(1, Ordering::SeqCst);
        Self { ctx, armed: true }
    }

    /// Releases the slot at an SSE hand-off. Only the first call does anything,
    /// so a stream that fails after its hand-off cannot take the count down twice.
    fn hand_off(&mut self) -> bool {
        if !self.armed {
            return false;
        }
        self.armed = false;
        self.ctx.inflight.fetch_sub(1, Ordering::SeqCst);
        true
    }
}

impl Drop for Slot {
    fn drop(&mut self) {
        if self.armed {
            self.ctx.inflight.fetch_sub(1, Ordering::SeqCst);
        }
    }
}

/// Handles one connection. The short-connection `slot` is released here only at
/// the SSE hand-off, where the connection genuinely stops being a short one;
/// every other path leaves it to the slot's `Drop`.
fn serve_connection(
    mut stream: TcpStream,
    ctx: &Ctx,
    slot: &mut Slot,
) -> std::io::Result<()> {
    stream.set_nonblocking(false)?;
    stream.set_read_timeout(Some(READ_TIMEOUT))?;
    let raw = match read_request(&mut stream) {
        Ok(raw) => raw,
        Err(ReadFail::Timeout) => return Ok(()),
        Err(ReadFail::Io(_)) => return Ok(()),
        Err(ReadFail::HeaderTooLarge) => {
            return write_response(&mut stream, text(400, "header too large")).map(|()| ());
        }
        Err(ReadFail::BodyTooLarge) => {
            return write_response(&mut stream, text(413, "body too large")).map(|()| ());
        }
    };
    match route(ctx, &raw) {
        Route::Sse { plugin_id } => {
            slot.hand_off();
            serve_sse(stream, ctx, &plugin_id)
        }
        Route::Http(response) => write_response(&mut stream, response).map(|()| ()),
    }
}

enum Route {
    Http(Response),
    Sse { plugin_id: String },
}

struct RawRequest {
    method: String,
    path: String,
    headers: HashMap<String, String>,
    body: Vec<u8>,
}

enum ReadFail {
    Timeout,
    Io(std::io::Error),
    HeaderTooLarge,
    BodyTooLarge,
}

fn read_request(stream: &mut TcpStream) -> Result<RawRequest, ReadFail> {
    let mut buf = Vec::new();
    let mut tmp = [0u8; 1024];
    let header_end = loop {
        if buf.len() > HEADER_LIMIT {
            return Err(ReadFail::HeaderTooLarge);
        }
        let n = match stream.read(&mut tmp) {
            Ok(0) => {
                return Err(ReadFail::Io(std::io::Error::new(
                    std::io::ErrorKind::UnexpectedEof,
                    "eof",
                )))
            }
            Ok(n) => n,
            Err(err)
                if err.kind() == std::io::ErrorKind::TimedOut
                    || err.kind() == std::io::ErrorKind::WouldBlock =>
            {
                return Err(ReadFail::Timeout);
            }
            Err(err) => return Err(ReadFail::Io(err)),
        };
        buf.extend_from_slice(&tmp[..n]);
        if let Some(pos) = buf.windows(4).position(|window| window == b"\r\n\r\n") {
            break pos;
        }
    };
    let head = String::from_utf8_lossy(&buf[..header_end]).into_owned();
    let mut lines = head.split("\r\n");
    let request_line = lines.next().unwrap_or("");
    let mut parts = request_line.split_whitespace();
    let method = parts.next().unwrap_or("").to_string();
    let target = parts.next().unwrap_or("/");
    let (path, _) = target.split_once('?').unwrap_or((target, ""));
    let mut headers = HashMap::new();
    for line in lines {
        if let Some((name, value)) = line.split_once(':') {
            headers.insert(name.trim().to_ascii_lowercase(), value.trim().to_string());
        }
    }
    let mut body = buf[header_end + 4..].to_vec();
    if method == "POST" {
        let Some(length) = headers
            .get("content-length")
            .and_then(|value| value.parse::<usize>().ok())
        else {
            return Ok(RawRequest {
                method,
                path: path.to_string(),
                headers,
                body,
            });
        };
        if length > BODY_LIMIT {
            return Err(ReadFail::BodyTooLarge);
        }
        while body.len() < length {
            let n = match stream.read(&mut tmp) {
                Ok(0) => break,
                Ok(n) => n,
                Err(err)
                    if err.kind() == std::io::ErrorKind::TimedOut
                        || err.kind() == std::io::ErrorKind::WouldBlock =>
                {
                    return Err(ReadFail::Timeout);
                }
                Err(err) => return Err(ReadFail::Io(err)),
            };
            body.extend_from_slice(&tmp[..n]);
        }
        body.truncate(length);
    }
    Ok(RawRequest {
        method,
        path: path.to_string(),
        headers,
        body,
    })
}

/// Everything under `/t/<token>/plugins/<id>/`. Returns the plugin id and the
/// in-plugin remainder, or `None` for any other path.
///
/// The id is parsed *before* the token is checked, because the token is a
/// function of the id: every failure below has the same shape (a 404 that looks
/// like any other bad token), so nothing here reveals which ids exist.
fn capability_path<'a>(path: &'a str, ctx: &Ctx) -> Option<(&'a str, &'a str)> {
    let rest = path.strip_prefix("/t/")?;
    let (token, rest) = rest.split_once('/')?;
    // One decode first: a malformed token is simply not a capability URL, and
    // must not be able to fail before the length check. The compare happens
    // against the id parsed below, so it comes last.
    let token = decode_hex_16(token)?;
    let rest = rest.strip_prefix("plugins/")?;
    let (id, tail) = rest.split_once('/').unwrap_or((rest, ""));
    if !valid_plugin_id(id) {
        return None;
    }
    if !same_bytes(&token, &derive_token(&ctx.secret, id)) {
        return None;
    }
    Some((id, tail))
}

/// `SHA-256(secret ‖ plugin_id)` truncated to the 16 bytes the URL carries.
/// Deriving rather than storing per-plugin tokens keeps the server's state at one
/// random value while still making a token unusable against another id.
fn derive_token(secret: &[u8; 16], plugin_id: &str) -> [u8; 16] {
    let mut hasher = Sha256::new();
    hasher.update(secret);
    hasher.update(plugin_id.as_bytes());
    let digest = hasher.finalize();
    let mut out = [0u8; 16];
    out.copy_from_slice(&digest[..16]);
    out
}

fn route(ctx: &Ctx, raw: &RawRequest) -> Route {
    // Host whitelist — identical semantics to preview_web_server.
    let host = raw.headers.get("host").map(String::as_str).unwrap_or("");
    if host != format!("127.0.0.1:{}", ctx.port) && host != format!("[::1]:{}", ctx.port) {
        return Route::Http(text(400, "bad host"));
    }
    if let Some(origin) = raw.headers.get("origin") {
        let own = format!("http://127.0.0.1:{}", ctx.port);
        let own_v6 = format!("http://[::1]:{}", ctx.port);
        if origin != &own && origin != &own_v6 {
            return Route::Http(text(403, "bad origin"));
        }
    }
    if raw
        .headers
        .get("sec-fetch-site")
        .is_some_and(|value| value.eq_ignore_ascii_case("cross-site"))
    {
        return Route::Http(text(403, "cross-site"));
    }
    let Some((plugin_id, tail)) = capability_path(&raw.path, ctx) else {
        return Route::Http(text(404, "not found"));
    };
    match (raw.method.as_str(), tail) {
        ("GET", "events") => {
            if ctx.sse_streams.load(Ordering::SeqCst) >= MAX_SSE_STREAMS {
                return Route::Http(too_many());
            }
            if sse_count_for(plugin_id) >= MAX_SSE_PER_PLUGIN {
                return Route::Http(too_many());
            }
            Route::Sse {
                plugin_id: plugin_id.to_string(),
            }
        }
        ("POST", "rpc") => Route::Http(rpc_response(plugin_id, raw)),
        ("POST", "action") => Route::Http(action_response(plugin_id, raw)),
        ("GET", "__eb_bridge.js") => Route::Http(bytes(
            200,
            "text/javascript; charset=utf-8",
            BRIDGE_JS.as_bytes().to_vec(),
            vec![],
        )),
        ("GET", _) => {
            let mut response = static_response(plugin_id, tail);
            if is_html(&response) {
                attach_bridge(
                    &mut response,
                    &encode_hex(&derive_token(&ctx.secret, plugin_id)),
                    plugin_id,
                );
            }
            Route::Http(response)
        }
        _ => Route::Http(text(405, "method not allowed")),
    }
}

/// Only documents are rewritten; a stylesheet or script body must stay verbatim.
fn is_html(response: &Response) -> bool {
    response.status == 200
        && response.headers.iter().any(|(name, value)| {
            name.eq_ignore_ascii_case("content-type") && value.starts_with("text/html")
        })
}

/// The host owns the bridge, so every document it serves gets the tag whether
/// or not the plugin author remembered it. A page that already references the
/// bridge is left untouched. The `src` is absolute because `./__eb_bridge.js`
/// resolves against the plugin root only, which a nested SPA route is not.
fn attach_bridge(response: &mut Response, token_hex: &str, plugin_id: &str) {
    const MARKER: &[u8] = b"__eb_bridge.js";
    if response
        .body
        .windows(MARKER.len())
        .any(|window| window.eq_ignore_ascii_case(MARKER))
    {
        return;
    }
    let tag = format!("<script src=\"/t/{token_hex}/plugins/{plugin_id}/__eb_bridge.js\"></script>");
    let at = bridge_insertion_point(&response.body);
    response.body.splice(at..at, tag.as_bytes().iter().copied());
}

/// Just past the `<head>` start tag, else past `<html>`, else the very front,
/// so the bridge is defined before a plugin's own classic scripts evaluate.
fn bridge_insertion_point(html: &[u8]) -> usize {
    let scan = &html[..html.len().min(64 * 1024)];
    let lowered = scan.to_ascii_lowercase();
    for name in [b"<head".as_slice(), b"<html".as_slice()] {
        let mut from = 0usize;
        while let Some(offset) = lowered[from..]
            .windows(name.len())
            .position(|window| window == name)
        {
            let at = from + offset;
            from = at + name.len();
            // `<head` must not match `<header`.
            if !matches!(
                lowered.get(at + name.len()).copied(),
                Some(b'>') | Some(b' ') | Some(b'\t') | Some(b'\n') | Some(b'\r') | Some(b'/')
            ) {
                continue;
            }
            if let Some(gt) = scan[at..].iter().position(|&byte| byte == b'>') {
                return at + gt + 1;
            }
        }
    }
    0
}

fn sse_count_for(plugin_id: &str) -> usize {
    let guard = match bus_map().lock() {
        Ok(guard) => guard,
        Err(_) => return MAX_SSE_PER_PLUGIN,
    };
    guard
        .as_ref()
        .and_then(|buses| buses.get(plugin_id))
        .map(|bus| bus.subs.len())
        .unwrap_or(0)
}

fn rpc_response(plugin_id: &str, raw: &RawRequest) -> Response {
    let content_type = raw
        .headers
        .get("content-type")
        .map(String::as_str)
        .unwrap_or("");
    if !content_type
        .split(';')
        .next()
        .unwrap_or("")
        .trim()
        .eq_ignore_ascii_case("application/json")
    {
        return text(415, "expected application/json");
    }
    let Ok(value) = serde_json::from_slice::<Value>(&raw.body) else {
        return text(400, "bad json");
    };
    let cmd = value.get("cmd").and_then(Value::as_str).unwrap_or("");
    if cmd.is_empty() {
        return text(400, "missing cmd");
    }
    let args = value.get("args").cloned().unwrap_or(json!({}));
    // Blocks this connection thread only; the GTK main loop is untouched.
    match eb_plugin_ext_loader::invoke(plugin_id, cmd, args) {
        Ok(result) => bytes(
            200,
            "application/json",
            json!({ "result": result }).to_string().into_bytes(),
            vec![],
        ),
        Err(failure) => bytes(
            200,
            "application/json",
            json!({ "error": { "code": failure.code, "message": failure.message } })
                .to_string()
                .into_bytes(),
            vec![],
        ),
    }
}

fn action_response(plugin_id: &str, raw: &RawRequest) -> Response {
    // Reachable page, reachable action: disabling or unloading a plugin drops
    // its web root, and with it its say in the shell (§2.7).
    if resolve_web_root(plugin_id).is_none() {
        return text(404, "plugin unavailable");
    }
    let Ok(value) = serde_json::from_slice::<Value>(&raw.body) else {
        return text(400, "bad json");
    };
    let kind = value.get("type").and_then(Value::as_str).unwrap_or("");
    if apply_action(kind, &value) {
        return text(204, "");
    }
    let handler = ACTION_HANDLER
        .lock()
        .ok()
        .and_then(|slot| slot.clone());
    if let Some(handler) = handler {
        handler(plugin_id, kind, &value);
        text(204, "")
    } else {
        text(400, "unknown action")
    }
}

/// Route one of the two built-in actions through the same queues whether it
/// arrived from the page's `/action` endpoint or a backend `host.action` frame
/// — the shell drains one queue and cannot tell the origins apart (§3.4).
/// `false` means the type is not built-in.
fn apply_action(kind: &str, value: &Value) -> bool {
    match kind {
        "draft_chat_prompt" => {
            if let Some(prompt) = value.get("prompt").and_then(Value::as_str) {
                queue_draft(prompt);
            }
            true
        }
        // §3.4 cross-panel jump: the URI is queued verbatim; the shell
        // parses `eb-action://workbench/<id>?…`, validates the id against
        // the registered workbenches and emits `host.context_open`.
        "open_eb_action" => {
            if let Some(uri) = value.get("uri").and_then(Value::as_str) {
                if uri.starts_with("eb-action:") {
                    queue_nav(uri);
                }
            }
            true
        }
        _ => false,
    }
}

/// Serve one file from the plugin's canonical `web_dir`. `..` segments,
/// absolute paths, and backslashes end at 403, a symlink that resolves outside
/// the root at 404, and an unknown client route falls back to `entry_html` as
/// a Vite SPA would.
fn static_response(plugin_id: &str, tail: &str) -> Response {
    let Some((root, entry)) = resolve_web_root(plugin_id) else {
        return text(404, "not found");
    };
    let decoded = percent_decode(tail);
    if decoded.contains("..") || decoded.starts_with('/') || decoded.contains('\\') {
        return text(403, "forbidden");
    }
    let candidate = root.join(&decoded);
    // A directory (or the bare entry URL) resolves to the entry document.
    let file = if candidate.is_dir() {
        candidate.join("index.html")
    } else {
        candidate
    };
    if file.is_file() {
        // Prove the canonical path still lives under the canonical root —
        // a symlink inside web_dir must not serve host files.
        match file.canonicalize() {
            Ok(canon) if canon.starts_with(&root) && canon.is_file() => {
                return match File::open(&file) {
                    Ok(mut handle) => {
                        let mut body = Vec::new();
                        if handle.read_to_end(&mut body).is_err() {
                            return text(500, "read failed");
                        }
                        bytes(
                            200,
                            content_type(&file),
                            body,
                            vec![(
                                "X-Content-Type-Options".to_string(),
                                "nosniff".to_string(),
                            )],
                        )
                    }
                    Err(_) => text(404, "not found"),
                };
            }
            // The file exists but its canonical target escapes web_dir.
            Ok(_) => return text(403, "forbidden"),
            Err(_) => return text(404, "not found"),
        }
    }
    // SPA fallback: extensionless or .html misses render the entry document.
    let looks_like_page = decoded.is_empty()
        || decoded.ends_with('/')
        || !decoded.rsplit('.').next().is_some_and(|ext| {
            matches!(
                ext.to_ascii_lowercase().as_str(),
                "js" | "mjs" | "css" | "map" | "json" | "png" | "jpg" | "jpeg" | "gif"
                    | "svg" | "webp" | "ico" | "woff" | "woff2" | "ttf" | "otf" | "wasm"
                    | "mp4" | "webm" | "mp3" | "wav" | "pdf" | "txt" | "xml"
            )
        });
    if looks_like_page {
        spa_fallback(&root, &entry)
    } else {
        text(404, "not found")
    }
}

fn spa_fallback(root: &Path, entry: &str) -> Response {
    let file = root.join(entry);
    match File::open(&file) {
        Ok(mut handle) => {
            let mut body = Vec::new();
            if handle.read_to_end(&mut body).is_err() {
                return text(500, "read failed");
            }
            bytes(
                200,
                "text/html; charset=utf-8",
                body,
                vec![(
                    "X-Content-Type-Options".to_string(),
                    "nosniff".to_string(),
                )],
            )
        }
        Err(_) => text(404, "not found"),
    }
}

fn content_type(path: &Path) -> &'static str {
    match path
        .extension()
        .map(|ext| ext.to_string_lossy().to_ascii_lowercase())
        .as_deref()
    {
        Some("html" | "htm") => "text/html; charset=utf-8",
        Some("js" | "mjs") => "text/javascript; charset=utf-8",
        Some("css") => "text/css; charset=utf-8",
        Some("json" | "map") => "application/json",
        Some("svg") => "image/svg+xml",
        Some("png") => "image/png",
        Some("jpg" | "jpeg") => "image/jpeg",
        Some("gif") => "image/gif",
        Some("webp") => "image/webp",
        Some("ico") => "image/x-icon",
        Some("woff") => "font/woff",
        Some("woff2") => "font/woff2",
        Some("ttf") => "font/ttf",
        Some("otf") => "font/otf",
        Some("wasm") => "application/wasm",
        Some("mp4") => "video/mp4",
        Some("webm") => "video/webm",
        Some("mp3") => "audio/mpeg",
        Some("wav") => "audio/wav",
        Some("pdf") => "application/pdf",
        Some("txt" | "md" | "log") => "text/plain; charset=utf-8",
        Some("xml") => "application/xml",
        _ => "application/octet-stream",
    }
}

/// One SSE connection: register, write the handshake, then pump bus frames
/// with a heartbeat until the peer goes away.
fn serve_sse(mut stream: TcpStream, ctx: &Ctx, plugin_id: &str) -> std::io::Result<()> {
    let (tx, rx) = sync_channel::<String>(SSE_QUEUE);
    let sub_id = NEXT_SUB_ID.fetch_add(1, Ordering::SeqCst) as u64;
    // Check-and-register under one lock: the per-plugin cap cannot be raced.
    {
        let mut guard = bus_map().lock().map_err(|_| {
            std::io::Error::new(std::io::ErrorKind::Other, "bus poisoned")
        })?;
        let buses = guard.get_or_insert_with(HashMap::new);
        let bus = buses.entry(plugin_id.to_string()).or_default();
        if bus.subs.len() >= MAX_SSE_PER_PLUGIN {
            let _ = write_response(&mut stream, too_many());
            return Ok(());
        }
        bus.subs.push(SseSub {
            id: sub_id,
            tx: tx.clone(),
        });
    }
    ctx.sse_streams.fetch_add(1, Ordering::SeqCst);
    struct SseGuard<'a> {
        ctx: &'a Ctx,
        plugin_id: String,
        sub_id: u64,
    }
    impl Drop for SseGuard<'_> {
        fn drop(&mut self) {
            self.ctx.sse_streams.fetch_sub(1, Ordering::SeqCst);
            if let Ok(mut guard) = bus_map().lock() {
                if let Some(buses) = guard.as_mut() {
                    if let Some(bus) = buses.get_mut(&self.plugin_id) {
                        bus.subs.retain(|sub| sub.id != self.sub_id);
                    }
                }
            }
        }
    }
    let _guard = SseGuard {
        ctx,
        plugin_id: plugin_id.to_string(),
        sub_id,
    };
    stream.set_nonblocking(false)?;
    stream.set_read_timeout(None)?;
    stream.set_write_timeout(Some(SSE_WRITE_TIMEOUT))?;
    let head = format!(
        "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nCache-Control: no-store\r\nX-Content-Type-Options: nosniff\r\nConnection: keep-alive\r\n\r\n: ok\n\n"
    );
    stream.write_all(head.as_bytes())?;
    stream.flush()?;
    loop {
        match rx.recv_timeout(SSE_HEARTBEAT) {
            Ok(frame) => {
                if stream.write_all(frame.as_bytes()).and_then(|()| stream.flush()).is_err() {
                    return Ok(());
                }
            }
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
                if stream.write_all(b": ping\n\n").and_then(|()| stream.flush()).is_err() {
                    return Ok(());
                }
            }
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => return Ok(()),
        }
    }
}

struct Response {
    status: u16,
    headers: Vec<(String, String)>,
    body: Vec<u8>,
}

fn text(status: u16, body: &str) -> Response {
    bytes(
        status,
        if status == 204 { "" } else { "text/plain; charset=utf-8" },
        body.as_bytes().to_vec(),
        vec![],
    )
}

fn bytes(status: u16, content_type: &str, body: Vec<u8>, mut headers: Vec<(String, String)>) -> Response {
    if !content_type.is_empty() {
        headers.insert(0, ("Content-Type".to_string(), content_type.to_string()));
    }
    headers.push(("Cache-Control".to_string(), "no-store".to_string()));
    headers.push((
        "X-Content-Type-Options".to_string(),
        "nosniff".to_string(),
    ));
    Response {
        status,
        headers,
        body,
    }
}

fn too_many() -> Response {
    let mut response = text(503, "too many connections");
    response
        .headers
        .push(("Retry-After".to_string(), "1".to_string()));
    response
}

fn write_response(stream: &mut TcpStream, response: Response) -> std::io::Result<()> {
    let mut head = format!(
        "HTTP/1.1 {} {}\r\nConnection: close\r\n",
        response.status,
        reason(response.status)
    );
    for (name, value) in &response.headers {
        head.push_str(name);
        head.push_str(": ");
        head.push_str(value);
        head.push_str("\r\n");
    }
    if response.status != 204 {
        head.push_str(&format!("Content-Length: {}\r\n", response.body.len()));
    }
    head.push_str("\r\n");
    stream.write_all(head.as_bytes())?;
    if response.status != 204 {
        stream.write_all(&response.body)?;
    }
    stream.flush()?;
    Ok(())
}

fn reason(status: u16) -> &'static str {
    match status {
        200 => "OK",
        204 => "No Content",
        400 => "Bad Request",
        403 => "Forbidden",
        404 => "Not Found",
        405 => "Method Not Allowed",
        413 => "Payload Too Large",
        415 => "Unsupported Media Type",
        500 => "Internal Server Error",
        503 => "Service Unavailable",
        _ => "Error",
    }
}

fn percent_decode(value: &str) -> String {
    let bytes = value.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == b'%' && index + 2 < bytes.len() {
            if let Ok(byte) = u8::from_str_radix(
                std::str::from_utf8(&bytes[index + 1..index + 3]).unwrap_or(""),
                16,
            ) {
                out.push(byte);
                index += 3;
                continue;
            }
        }
        out.push(bytes[index]);
        index += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn encode_hex(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        out.push(HEX[(byte >> 4) as usize] as char);
        out.push(HEX[(byte & 0xf) as usize] as char);
    }
    out
}

/// Decodes a 32-hex-character token. Byte-indexed on purpose: the path is
/// attacker-controlled and arrives *before* any authentication, and `str`
/// slicing at `index * 2` panics when that offset lands inside a multi-byte
/// character (`GET /t/0ßaaaa…/plugins/x/` used to abort the connection thread).
fn decode_hex_16(value: &str) -> Option<[u8; 16]> {
    let bytes = value.as_bytes();
    // `is_ascii` is what makes every slice below land on a char boundary.
    if bytes.len() != 32 || !bytes.is_ascii() {
        return None;
    }
    let mut out = [0u8; 16];
    for index in 0..16 {
        let pair = std::str::from_utf8(&bytes[index * 2..index * 2 + 2]).ok()?;
        out[index] = u8::from_str_radix(pair, 16).ok()?;
    }
    Some(out)
}

fn same_bytes(left: &[u8; 16], right: &[u8; 16]) -> bool {
    let mut diff = 0u8;
    for index in 0..16 {
        diff |= left[index] ^ right[index];
    }
    diff == 0
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Read, Write};
    use std::time::Instant;

    fn temp_dir(label: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("eb-plugin-web-{label}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn write_file(dir: &Path, name: &str, bytes: &[u8]) -> PathBuf {
        let path = dir.join(name);
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).unwrap();
        }
        std::fs::write(&path, bytes).unwrap();
        path
    }

    struct Http {
        status: u16,
        headers: HashMap<String, String>,
        body: Vec<u8>,
    }

    fn exchange(port: u16, request: &str) -> Http {
        let mut stream = TcpStream::connect(("127.0.0.1", port)).unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(3)))
            .unwrap();
        stream.write_all(request.as_bytes()).unwrap();
        let mut buf = Vec::new();
        let _ = stream.read_to_end(&mut buf);
        let sep = buf
            .windows(4)
            .position(|window| window == b"\r\n\r\n")
            .expect("response headers");
        let head = std::str::from_utf8(&buf[..sep]).unwrap();
        let mut lines = head.split("\r\n");
        let status = lines
            .next()
            .unwrap()
            .split_whitespace()
            .nth(1)
            .unwrap()
            .parse()
            .unwrap();
        let mut headers = HashMap::new();
        for line in lines {
            if let Some((name, value)) = line.split_once(':') {
                headers.insert(name.trim().to_ascii_lowercase(), value.trim().to_string());
            }
        }
        Http {
            status,
            headers,
            body: buf[sep + 4..].to_vec(),
        }
    }

    fn get(port: u16, path: &str, extra_headers: &str) -> Http {
        exchange(
            port,
            &format!(
                "GET {path} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nConnection: close\r\n{extra_headers}\r\n"
            ),
        )
    }

    /// A server plus one fake plugin root registered through the test-only
    /// override the server consults before the ext-loader registry.
    fn server_with_plugin(label: &str) -> (PluginServer, PathBuf, String) {
        let dir = temp_dir(label);
        write_file(&dir, "index.html", b"<html><body>SPA</body></html>");
        write_file(&dir, "assets/app.js", b"console.log(1)");
        write_file(&dir, "assets/app.css", b"body{}");
        let server = start().unwrap();
        register_root_override(
            "fixture",
            dir.canonicalize().unwrap(),
            "index.html",
        );
        let token = server.token_for("fixture").unwrap();
        (server, dir, token)
    }

    /// Tests share the "fixture" root override and temp dirs; serialize them.
    static SERIAL: Mutex<()> = Mutex::new(());

    #[test]
    fn spa_subresources_all_carry_the_token() {
        let _serial = SERIAL.lock().unwrap();
        let (server, _dir, token) = server_with_plugin("spa");
        let base = format!("/t/{token}/plugins/fixture");
        for tail in ["", "/", "/index.html", "/assets/app.js", "/assets/app.css"] {
            let path = if tail.is_empty() { base.clone() } else { format!("{base}{tail}") };
            let res = get(server.port(), &path, "");
            assert_eq!(res.status, 200, "{path}");
        }
        // SPA fallback: an unknown client route still renders index.html.
        let res = get(server.port(), &format!("{base}/runs/42"), "");
        assert_eq!(res.status, 200);
        assert!(String::from_utf8_lossy(&res.body).contains("SPA"));
        // Missing real assets are 404, not the SPA shell.
        let res = get(server.port(), &format!("{base}/assets/missing.png"), "");
        assert_eq!(res.status, 404);
        let _ = std::fs::remove_dir_all(&_dir);
    }

    #[test]
    fn every_served_document_carries_the_bridge() {
        let _serial = SERIAL.lock().unwrap();
        let (server, _dir, token) = server_with_plugin("bridge");
        let base = format!("/t/{token}/plugins/fixture");
        let tag = format!("<script src=\"/t/{token}/plugins/fixture/__eb_bridge.js\"></script>");
        for path in [format!("{base}/index.html"), format!("{base}/runs/42")] {
            let res = get(server.port(), &path, "");
            assert_eq!(res.status, 200, "{path}");
            assert!(res.body.windows(tag.len()).any(|w| w == tag.as_bytes()), "{path}");
        }
        // Scripts and stylesheets stay byte-for-byte verbatim.
        let js = get(server.port(), &format!("{base}/__eb_bridge.js"), "");
        assert_eq!(js.body, BRIDGE_JS.as_bytes());
        let asset = get(server.port(), &format!("{base}/assets/app.js"), "");
        assert_eq!(asset.body, b"console.log(1)");
        let _ = std::fs::remove_dir_all(&_dir);
    }

    /// `/action` follows the plugin's reachability: with no web root — disabled
    /// or unloaded — the page cannot move the shell (§2.7).
    #[test]
    fn an_unreachable_plugin_cannot_post_actions() {
        let _serial = SERIAL.lock().unwrap();
        let (server, _dir, _token) = server_with_plugin("action-gate");
        let body = r#"{"type":"draft_chat_prompt","prompt":"来自页面"}"#;
        // Each POST carries the token of the plugin it addresses, so the 404
        // below is the reachability answer rather than the capability gate
        // (§4 cross-plugin escalation has its own test).
        let post = |plugin: &str| {
            let port = server.port();
            let token = server.token_for(plugin).unwrap();
            exchange(
                port,
                &format!(
                    "POST /t/{token}/plugins/{plugin}/action HTTP/1.1\r\n\
                     Host: 127.0.0.1:{port}\r\nContent-Type: application/json\r\n\
                     Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                ),
            )
        };
        assert_eq!(post("fixture").status, 204, "a reachable page may act");
        assert_eq!(
            post("retired-plugin").status,
            404,
            "no web root means no action either"
        );
        let _ = std::fs::remove_dir_all(&_dir);
    }

    /// Every plugin page shares one origin, so the capability token is the only
    /// thing separating two plugins (§4). A's token must fail on B's files, B's
    /// `/rpc`, B's `/action`, and B's SSE stream alike — and fail with the same
    /// 404 a bad token already gives, so a probe cannot enumerate installed ids.
    #[test]
    fn a_plugin_token_only_reaches_its_own_plugin() {
        let _serial = SERIAL.lock().unwrap();
        let (server, dir_a, _token) = server_with_plugin("two-a");
        let dir_b = temp_dir("two-b");
        write_file(&dir_b, "index.html", b"<html><body>B</body></html>");
        write_file(&dir_b, "private.txt", b"plugin-b-secret");
        register_root_override("other", dir_b.canonicalize().unwrap(), "index.html");
        let a = server.token_for("fixture").unwrap();
        let b = server.token_for("other").unwrap();
        assert_ne!(a, b, "the token carries the plugin id");
        let port = server.port();

        // B is genuinely reachable with B's own token, so the failures below are
        // the gate rather than a fixture that never worked.
        let own = get(port, &format!("/t/{b}/plugins/other/private.txt"), "");
        assert_eq!(own.status, 200);
        assert_eq!(own.body, b"plugin-b-secret");

        for tail in ["__eb_bridge.js", "private.txt", "index.html", "runs/42"] {
            let res = get(port, &format!("/t/{a}/plugins/other/{tail}"), "");
            assert_eq!(res.status, 404, "A's token must not read {tail}");
        }
        for body in [
            r#"{"cmd":"ping","args":{}}"#,
            r#"{"type":"draft_chat_prompt","prompt":"as B"}"#,
        ] {
            for tail in ["rpc", "action"] {
                let res = exchange(
                    port,
                    &format!(
                        "POST /t/{a}/plugins/other/{tail} HTTP/1.1\r\n\
                         Host: 127.0.0.1:{port}\r\nContent-Type: application/json\r\n\
                         Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    ),
                );
                assert_eq!(res.status, 404, "A's token must not POST {tail} as B");
            }
        }
        // The symmetric direction, and the event bus: B's token on A's id is
        // equally meaningless, and a refused stream never subscribes.
        assert_eq!(get(port, &format!("/t/{b}/plugins/fixture/"), "").status, 404);
        assert_eq!(get(port, &format!("/t/{a}/plugins/other/events"), "").status, 404);
        assert_eq!(sse_count_for("other"), 0);
        // A is unaffected.
        let home = get(port, &format!("/t/{a}/plugins/fixture/index.html"), "");
        assert_eq!(home.status, 200);
        assert!(home.body.windows(3).any(|w| w == b"SPA"));
        let _ = std::fs::remove_dir_all(&dir_a);
        let _ = std::fs::remove_dir_all(&dir_b);
    }

    /// Two servers over the same id differ, because the secret is the key; one
    /// server over two ids differ, because the id is inside the token.
    #[test]
    fn tokens_are_derived_from_the_secret_and_the_id() {
        let one = start().unwrap();
        let two = start().unwrap();
        assert_ne!(one.token_for("fixture"), two.token_for("fixture"));
        assert_eq!(one.token_for("fixture"), one.token_for("fixture"));
        let hex = one.token_for("fixture").unwrap();
        assert_eq!(hex.len(), 32);
        assert!(hex.chars().all(|c| c.is_ascii_hexdigit()));
        // The same charset rule the path gate applies, so a caller cannot build a
        // URL whose id segment the server would refuse to match.
        assert_eq!(one.token_for(""), None);
        assert_eq!(one.token_for("a/b"), None);
    }

    #[test]
    fn bridge_lands_after_the_head_tag_not_a_header_element() {
        let head = b"<!doctype html><HEAD lang=x><body>";
        let mut response = bytes(200, "text/html; charset=utf-8", head.to_vec(), vec![]);
        attach_bridge(&mut response, "ab", "p");
        assert_eq!(
            String::from_utf8(response.body).unwrap(),
            "<!doctype html><HEAD lang=x><script src=\"/t/ab/plugins/p/__eb_bridge.js\"></script><body>"
        );
        // A <header> element is not a head tag, so this falls through to <html>.
        let only = b"<html><header>hi</header></html>".to_vec();
        assert_eq!(bridge_insertion_point(&only), 6);
        // A document that loads the bridge itself is left alone.
        let mut own = bytes(
            200,
            "text/html; charset=utf-8",
            b"<html><head><script src=\"./__eb_bridge.js\"></script></head></html>".to_vec(),
            vec![],
        );
        attach_bridge(&mut own, "ab", "p");
        assert_eq!(own.body, b"<html><head><script src=\"./__eb_bridge.js\"></script></head></html>");
    }

    #[test]
    fn wrong_token_bad_host_and_cross_origin_are_rejected() {
        let _serial = SERIAL.lock().unwrap();
        let (server, _dir, token) = server_with_plugin("auth");
        let base = format!("/t/{token}/plugins/fixture/index.html");
        let bad = get(server.port(), &base.replacen(&token, &"0".repeat(32), 1), "");
        assert_eq!(bad.status, 404);
        let no_token = get(server.port(), "/t//plugins/fixture/index.html", "");
        assert_eq!(no_token.status, 404);
        let bad_host = exchange(
            server.port(),
            &format!("GET {base} HTTP/1.1\r\nHost: localhost:{}\r\nConnection: close\r\n\r\n", server.port()),
        );
        assert_eq!(bad_host.status, 400);
        let cross = get(server.port(), &base, "Origin: http://evil.example\r\n");
        assert_eq!(cross.status, 403);
        let fetch = get(
            server.port(),
            &base,
            "Sec-Fetch-Site: cross-site\r\n",
        );
        assert_eq!(fetch.status, 403);
        let _ = std::fs::remove_dir_all(&_dir);
    }

    /// The token segment is attacker-controlled and parsed before any
    /// authentication. The old decoder sliced it as a `str` at odd byte offsets,
    /// so one multi-byte character in the path panicked the connection thread —
    /// remotely, with no token, and repeatable as a log-spam / availability
    /// nuisance. Byte-indexed now, and a 404 like any other bad token.
    /// A page that stops reading must cost itself a stream, not the host's
    /// memory, the plugin's event thread, or the per-plugin stream pool.
    #[test]
    fn a_stalled_sse_reader_is_dropped_not_queued() {
        let _serial = SERIAL.lock().unwrap();
        let (server, dir, _token) = server_with_plugin("stall");
        register_root_override("stall", dir.canonicalize().unwrap(), "index.html");
        let token = server.token_for("stall").unwrap();
        let open = |label: &str| {
            let mut stream = TcpStream::connect(("127.0.0.1", server.port())).unwrap();
            stream
                .write_all(
                    format!(
                        "GET /t/{token}/plugins/stall/events HTTP/1.1\r\nHost: 127.0.0.1:{}\r\nAccept: text/event-stream\r\n\r\n",
                        server.port()
                    )
                    .as_bytes(),
                )
                .unwrap();
            stream.flush().unwrap();
            let mut head = [0u8; 5];
            stream
                .read_exact(&mut head)
                .unwrap_or_else(|e| panic!("{label} handshake: {e}"));
            assert_eq!(&head, b"HTTP/", "{label} handshake reached us");
            stream
        };
        // Both slots of the plugin are taken by readers that never read again.
        // Both readers stall in the socket write, so the per-subscriber queue is
        // what has to back up.
        let mut stalled = vec![open("first"), open("second")];
        assert_eq!(sse_count_for("stall"), 2, "both slots are held");
        let pad = "x".repeat(8 * 1024);

        // Enough bytes to overrun any plausible loopback send buffer, because a
        // subscriber is only queued once the serving thread cannot drain into the
        // socket. Linux sizes that buffer far larger than macOS does.
        let began = Instant::now();
        for _ in 0..4096 {
            emit("stall", "flood", json!({"pad": pad}));
        }
        assert!(
            began.elapsed() < Duration::from_secs(5),
            "emit blocked {:?} behind a reader that never drains",
            began.elapsed()
        );
        assert_eq!(
            sse_count_for("stall"),
            0,
            "a full queue must evict the subscriber instead of growing"
        );

        // The pool is reusable, which is what the report's permanent starvation
        // would have prevented. The stalled threads leave when their write times
        // out; the accounting catches up on its own.
        let mut live = open("replacement");
        live.set_read_timeout(Some(Duration::from_secs(1))).unwrap();
        let mut seen = String::new();
        let mut buf = [0u8; 4096];
        let until = Instant::now() + Duration::from_secs(5);
        while !seen.contains("hello-again") && Instant::now() < until {
            emit("stall", "hello-again", json!({}));
            match live.read(&mut buf) {
                Ok(0) => break,
                Ok(n) => seen.push_str(&String::from_utf8_lossy(&buf[..n])),
                Err(_) => std::thread::sleep(Duration::from_millis(20)),
            }
        }
        assert!(
            seen.contains("hello-again"),
            "the replacement stream never got a frame: {seen:?}"
        );
        for stream in stalled.drain(..) {
            drop(stream);
        }
        let res = get(
            server.port(),
            &format!("/t/{token}/plugins/stall/index.html"),
            "",
        );
        assert_eq!(res.status, 200, "ordinary traffic still served");
    }

    #[test]
    fn a_multi_byte_token_segment_is_refused_not_panicking() {
        // 1 + 2 + 29 = 32 bytes, so it passes the length gate; the old decoder
        // sliced [0..2], which ends inside 'ß' (0xC3 0x9F) — the reported panic.
        let at_odd_offset = format!("0ß{}", "a".repeat(29));
        assert_eq!(at_odd_offset.len(), 32);
        assert_eq!(decode_hex_16(&at_odd_offset), None);
        // Same shape one byte later: the multi-byte character sits across the
        // [2..4] boundary.
        let mid_string = format!("00fß{}", "0".repeat(27));
        assert_eq!(mid_string.len(), 32);
        assert_eq!(decode_hex_16(&mid_string), None);
        assert_eq!(decode_hex_16(&"z".repeat(32)), None);
        assert_eq!(decode_hex_16(&"0".repeat(31)), None);
        assert_eq!(decode_hex_16(&"0".repeat(33)), None);
        // Still decodes the form the server actually issues.
        assert_eq!(
            decode_hex_16("00ff102030405060708090a0b0c0d0e0"),
            Some([
                0x00, 0xff, 0x10, 0x20, 0x30, 0x40, 0x50, 0x60, 0x70, 0x80, 0x90, 0xa0, 0xb0, 0xc0,
                0xd0, 0xe0
            ])
        );

        let _serial = SERIAL.lock().unwrap();
        let (server, _dir, _token) = server_with_plugin("multibyte");
        let answer = get(server.port(), &format!("/t/{at_odd_offset}/plugins/fixture/"), "");
        assert_eq!(answer.status, 404, "a malformed token is simply not a capability URL");
        // The server is alive and the honest paths still behave afterwards.
        let still = get(server.port(), "/t//plugins/fixture/index.html", "");
        assert_eq!(still.status, 404);
        let _ = std::fs::remove_dir_all(&_dir);
    }

    /// The short-connection counter is a `usize` and used to be released twice on
    /// the SSE path: once at the hand-off and once by the accept-loop guard when
    /// the stream then returned `Err` — which a client that resets before the
    /// handshake reliably causes. One wrapped subtraction and
    /// `inflight >= MAX_CONNECTIONS` holds forever, so the whole server refuses
    /// every later connection until the host restarts.
    #[test]
    fn a_connection_slot_is_released_exactly_once() {
        let _serial = SERIAL.lock().unwrap();
        let (server, _dir, token) = server_with_plugin("slots");
        let base = server.inner.inflight.load(Ordering::SeqCst);
        for _ in 0..200 {
            let mut handed = Slot::arm(Arc::clone(&server.inner));
            assert!(handed.hand_off(), "the first hand-off releases the slot");
            assert!(!handed.hand_off(), "a repeat releases nothing");
            drop(handed);
        }
        assert_eq!(
            server.inner.inflight.load(Ordering::SeqCst),
            base,
            "the hand-off path gives back one"
        );
        for _ in 0..200 {
            let plain = Slot::arm(Arc::clone(&server.inner));
            drop(plain);
        }
        assert_eq!(
            server.inner.inflight.load(Ordering::SeqCst),
            base,
            "the ordinary path gives back one"
        );
        // Real SSE traffic under its own plugin id, so the streams cannot starve
        // the shared "fixture" bus the sibling tests subscribe to. Two is the
        // per-plugin cap. `MAX_SSE_PER_PLUGIN` aside, the point is that every
        // hand-off gives its short slot back exactly once, so the accounting
        // lands on the baseline instead of drifting.
        register_root_override("slots", _dir.canonicalize().unwrap(), "index.html");
        let slots_token = server.token_for("slots").unwrap();
        let mut streams = Vec::new();
        for _ in 0..2 {
            let mut stream = TcpStream::connect(("127.0.0.1", server.port())).unwrap();
            stream
                .write_all(
                    format!(
                        "GET /t/{slots_token}/plugins/slots/events HTTP/1.1\r\nHost: 127.0.0.1:{}\r\nAccept: text/event-stream\r\n\r\n",
                        server.port()
                    )
                    .as_bytes(),
                )
                .unwrap();
            stream.flush().unwrap();
            let mut head = [0u8; 5];
            stream.read_exact(&mut head).unwrap();
            assert_eq!(&head, b"HTTP/", "the stream handshake reached us");
            streams.push(stream);
        }
        // Ordinary traffic interleaved, then everything closes.
        for _ in 0..20 {
            let res = get(server.port(), &format!("/t/{slots_token}/plugins/slots/index.html"), "");
            assert_eq!(res.status, 200);
        }
        drop(streams);
        // A stream only notices a gone peer when it writes, and the heartbeat is
        // 15 s. Push frames at them instead of waiting out the interval.
        let settle = Instant::now() + Duration::from_secs(10);
        while server.inner.sse_streams.load(Ordering::SeqCst) > 0 {
            emit("slots", "farewell", json!({}));
            std::thread::sleep(Duration::from_millis(50));
            assert!(settle.elapsed() < Duration::from_secs(10), "the streams never retired");
        }
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            let now = server.inner.inflight.load(Ordering::SeqCst);
            if now == base {
                break;
            }
            assert!(
                Instant::now() < deadline,
                "inflight drifted to {now}, wanted {base} — a double release wrapped it"
            );
            std::thread::sleep(Duration::from_millis(20));
        }
        // Still serving afterwards, which is what the wrap used to destroy.
        let ok = get(server.port(), &format!("/t/{token}/plugins/fixture/index.html"), "");
        assert_eq!(ok.status, 200);
        let _ = std::fs::remove_dir_all(_dir);
    }

    #[test]
    fn symlink_escape_and_dotdot_stay_inside_the_root() {
        let _serial = SERIAL.lock().unwrap();
        let (server, dir, token) = server_with_plugin("escape");
        let outside = temp_dir("outside");
        write_file(&outside, "secret.txt", b"host-secret");
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(outside.join("secret.txt"), dir.join("link.txt")).unwrap();
        }
        let base = format!("/t/{token}/plugins/fixture");
        let dotdot = get(server.port(), &format!("{base}/../secret.txt"), "");
        assert_eq!(dotdot.status, 403);
        // A normalized client would send %2e%2e; the decoded check catches it.
        let encoded = get(server.port(), &format!("{base}/%2e%2e/secret.txt"), "");
        assert_eq!(encoded.status, 403);
        #[cfg(unix)]
        {
            let link = get(server.port(), &format!("{base}/link.txt"), "");
            assert_eq!(link.status, 403);
            assert_ne!(link.body, b"host-secret");
        }
        let _ = std::fs::remove_dir_all(&dir);
        let _ = std::fs::remove_dir_all(&outside);
    }

    #[test]
    fn bridge_js_is_served_and_events_stream_frames() {
        let _serial = SERIAL.lock().unwrap();
        let (server, _dir, token) = server_with_plugin("sse");
        let base = format!("/t/{token}/plugins/fixture");
        let bridge = get(server.port(), &format!("{base}/__eb_bridge.js"), "");
        assert_eq!(bridge.status, 200);
        let js = String::from_utf8(bridge.body).unwrap();
        assert!(js.contains("__EVOBUDDY_BRIDGE__"));
        assert!(js.contains("EventSource"));
        assert!(js.contains("./rpc"));

        // SSE: open the stream on a thread, emit a frame, read it back.
        let port = server.port();
        let events_path = format!("{base}/events");
        let (tx, rx) = channel::<Vec<u8>>();
        thread::spawn(move || {
            let mut stream = TcpStream::connect(("127.0.0.1", port)).unwrap();
            stream
                .set_read_timeout(Some(Duration::from_secs(5)))
                .unwrap();
            let request = format!(
                "GET {events_path} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nConnection: keep-alive\r\n\r\n"
            );
            stream.write_all(request.as_bytes()).unwrap();
            let mut buf = vec![0u8; 8192];
            let mut collected = Vec::new();
            // Read until the emitted frame arrives (headers + : ok + frame).
            let deadline = Instant::now() + Duration::from_secs(5);
            while Instant::now() < deadline {
                match stream.read(&mut buf) {
                    Ok(0) => break,
                    Ok(n) => {
                        collected.extend_from_slice(&buf[..n]);
                        if collected.windows(11).any(|w| w == b"fixture.ping") {
                            break;
                        }
                    }
                    Err(_) => break,
                }
            }
            let _ = tx.send(collected);
        });
        // Give the stream a moment to register, then emit.
        thread::sleep(Duration::from_millis(200));
        emit("fixture", "fixture.ping", json!({ "n": 1 }));
        let data = rx
            .recv_timeout(Duration::from_secs(6))
            .expect("sse stream timed out");
        let text = String::from_utf8_lossy(&data);
        assert!(text.starts_with("HTTP/1.1 200"));
        assert!(text.contains("text/event-stream"));
        assert!(text.contains("event: fixture.ping"));
        assert!(text.contains("\"n\":1"));
        let _ = std::fs::remove_dir_all(&_dir);
    }

    #[test]
    fn a_backend_action_and_a_page_action_queue_the_same_way() {
        // Both origins hand the shell one shape to drain, so a plugin cannot
        // tell — and cannot reach — a queue the other one fills (§3.4).
        assert!(apply_action(
            "draft_chat_prompt",
            &json!({ "prompt": "后端预填" })
        ));
        assert!(apply_action(
            "open_eb_action",
            &json!({ "uri": "eb-action://workbench/fixture?job=1" })
        ));
        assert_eq!(take_pending_drafts(), vec!["后端预填".to_string()]);
        assert_eq!(
            take_pending_nav_uris(),
            vec!["eb-action://workbench/fixture?job=1".to_string()]
        );
        assert!(
            !apply_action("open_url", &json!({ "uri": "https://example.com" })),
            "an unannounced type stays the shell's business"
        );
        apply_action("open_eb_action", &json!({ "uri": "https://example.com" }));
        assert!(
            take_pending_nav_uris().is_empty(),
            "only an eb-action: URI may navigate"
        );
    }
}
