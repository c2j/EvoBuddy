//! MCP entry for the kernel control plane (docs §13.16, trigger condition met).
//!
//! §13.16 deferred an MCP transport until the host had an **in-process observer
//! channel**. It has one: this process owns the kernel and can open a second
//! `Observer` session on it, so an external MCP client can now observe and
//! answer the control plane of the *live* host — including pending approvals,
//! which no separate process can reach (they do not survive an owner restart
//! and there is no cross-process attach).
//!
//! What this module is, and is not:
//!
//! * It runs **inside the host process** and never opens a data directory: it
//!   is handed the already-open [`Kernel`]. No cross-process attach, no second
//!   owner, no `Kernel::shutdown` — an observer's exit cancels nothing.
//! * Identity is **bound by the kernel, not by the client**. Every MCP session
//!   gets exactly one `Observer` session from `Kernel::observer_session()`;
//!   the client's `clientInfo` is ignored and never reaches an audit line. A
//!   client cannot name, forge or reuse a session: the id it holds is a
//!   server-side capability.
//! * **Every `tools/call` leaves exactly one `EntryAudited` line.** A tool that
//!   delegates to a mutating kernel entry point (`respond_approval`,
//!   `wake_coordinator`, `cancel_run`, `cancel_dispatch`) is audited by that
//!   entry point, by result, so the entry writes nothing more. Everything else — read-only queries, argument
//!   refusals, unknown tools, unauthenticated calls — writes exactly one line
//!   through [`Kernel::audit_entry`]. Data is never returned without its line:
//!   if the audit write fails the call fails. A call that is malformed beyond
//!   use (no `name`, a non-string `name`, a bad `id`, no `params`, a
//!   notification) is recognised from its method alone, so it too leaves
//!   exactly one `allowed = false` line before it is refused: a shape the entry
//!   cannot run is never a shape it can skip auditing. A body that is not JSON
//!   at all, or not an object, is not identifiable as a `tools/call` and stays
//!   a transport-level rejection.
//! * Only **observer-reachable** operations are exposed. Nothing that needs a
//!   control session (create/adopt/dispatch/retry/schedule) is in the catalog,
//!   and a call for such a name is refused *and* audited. Approval answers and
//!   explicit cancels go through the kernel's mediation exactly as the CLI
//!   operator's do — same session kind, same checks, no bypass. A cancel names
//!   one run or one dispatch so one call stays one audit line; the all-runs
//!   sweep belongs to the CLI operator entry.
//!
//! Transport: the Streamable HTTP subset the host already speaks elsewhere
//! (`plugin_web_server`, `preview_web_server`) — loopback only, a capability
//! token in the path, `Host`/`Origin`/`Sec-Fetch-Site` checks, bounded
//! headers/body/connections. POST only, one JSON-RPC message per request,
//! plain JSON responses (no SSE, no server-initiated messages, no batching).
//!
//! A connection that has not yet proved it holds the token is counted apart
//! from the ones that have, and every connection has a total deadline from
//! accept ([`AUTH_DEADLINE`], shortened to [`PROBATION_DEADLINE`] once the
//! unauthenticated pool is full). `READ_TIMEOUT` alone bounds a single read,
//! so a peer that drips one byte at a time would otherwise hold a slot
//! forever; the deadline is what releases it, silently and without an audit
//! line, since such a connection never became a request.
//!
//! The operator supplies both the port and the token, so the whole endpoint
//! address is known to the client that is configured for it and the host never
//! has to reveal a secret: the token is never logged, printed or written to
//! disk. The entry refuses to start without them.

use std::cell::Cell;
use std::collections::HashMap;
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use eb_kernel::{
    ApprovalId, DispatchId, EventCursor, IdempotencyKey, Kernel, KernelEvent, MessageKind,
    MessageState, RunId, SessionHandle, TaskId,
};
use serde::Serialize;
use serde_json::{json, Map, Value};

use crate::preview_session::random_16;

const HEADER_LIMIT: usize = 16 * 1024;
/// Tool arguments are ids and short filters; a body this large is a mistake or
/// an attack, never a legitimate call.
const BODY_LIMIT: usize = 256 * 1024;
const MAX_CONNECTIONS: usize = 32;
/// Connections that have not yet proved they hold the token. Counted apart
/// from the authenticated ones, so peers that never finish a request cannot
/// crowd out the clients that do.
const MAX_UNAUTHENTICATED: usize = 8;
/// Total time a connection has, from accept, to deliver its whole request.
/// `READ_TIMEOUT` bounds a single read; without a total deadline a peer that
/// drips one byte at a time never trips it and holds its slot forever.
const AUTH_DEADLINE: Duration = Duration::from_secs(30);
/// Deadline for a connection admitted while the unauthenticated pool is full.
/// A client that holds the token finishes in milliseconds, so a short
/// probation keeps slow peers from filling the slots that are left.
const PROBATION_DEADLINE: Duration = Duration::from_secs(2);
const READ_TIMEOUT: Duration = Duration::from_secs(5);
const WRITE_TIMEOUT: Duration = Duration::from_secs(5);
/// Concurrent MCP clients. Each one holds a kernel observer session.
const MAX_SESSIONS: usize = 8;
const SESSION_IDLE: Duration = Duration::from_secs(30 * 60);
/// Ceiling on rows any one list returns, and on a client-declared `limit`.
const MAX_ROWS: usize = 200;
const DEFAULT_ROWS: usize = 50;
/// Ceiling on a client-supplied string (filter, key, id).
const MAX_TEXT: usize = 128;
/// Ceiling on the wake reason handed to the kernel.
const MAX_REASON: usize = 200;
/// Ceiling on an audit reason, which may quote client input.
const MAX_AUDIT_REASON: usize = 256;
/// Audit op for every line this entry writes itself.
const AUDIT_OP: &str = "mcp_tool_call";
const SUPPORTED_PROTOCOLS: [&str; 2] = ["2025-06-18", "2025-03-26"];
const SERVER_NAME: &str = "evobuddy-kernel";
const SERVER_VERSION: &str = env!("CARGO_PKG_VERSION");
/// Fixed comparison span for secrets: the longest token `valid_token` accepts.
/// A comparison that ran only as long as its input would leak the token's
/// length through response timing.
const COMPARE_SPAN: usize = 128;

/// The MCP entry server. Dropping it stops the listener and closes every
/// observer session it opened — which cancels nothing.
pub struct McpEntry {
    port: u16,
    shutdown: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

impl McpEntry {
    /// Start on `127.0.0.1:port` behind `token`, which must be 32–128
    /// characters of `[A-Za-z0-9_-]`. Port `0` picks an ephemeral port, which
    /// only a caller that can read [`McpEntry::port`] can address.
    pub fn start(kernel: Kernel, port: u16, token: &str) -> std::io::Result<McpEntry> {
        if !valid_token(token) {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "an MCP entry token needs 32 to 128 characters of [A-Za-z0-9_-]",
            ));
        }
        let listener = TcpListener::bind(("127.0.0.1", port))?;
        listener.set_nonblocking(true)?;
        let port = listener.local_addr()?.port();
        // One long-lived observer session records refusals that arrive before
        // any client is authenticated, so an unauthenticated attempt is still
        // auditable without letting a caller mint sessions.
        let anonymous = kernel.observer_session();
        let ctx = Arc::new(Ctx {
            kernel,
            port,
            token: token.to_string(),
            anonymous,
            sessions: Mutex::new(HashMap::new()),
        });
        let shutdown = Arc::new(AtomicBool::new(false));
        let slots = Arc::new(Slots::default());
        let accept_ctx = Arc::clone(&ctx);
        let accept_shutdown = Arc::clone(&shutdown);
        let accept_slots = Arc::clone(&slots);
        let thread = thread::Builder::new()
            .name("eb-mcp-entry".into())
            .spawn(move || {
                accept_loop(listener, accept_ctx, accept_slots, accept_shutdown)
            })?;
        Ok(McpEntry {
            port,
            shutdown,
            thread: Some(thread),
        })
    }

    pub fn port(&self) -> u16 {
        self.port
    }
}

impl Drop for McpEntry {
    fn drop(&mut self) {
        self.shutdown.store(true, Ordering::SeqCst);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

struct Ctx {
    kernel: Kernel,
    port: u16,
    token: String,
    anonymous: SessionHandle,
    sessions: Mutex<HashMap<String, McpSession>>,
}

struct McpSession {
    /// The kernel session this client's calls run on. Shared so an in-flight
    /// call keeps it alive; dropping the last reference closes it.
    kernel: Arc<SessionHandle>,
    last_used: Instant,
}

impl Ctx {
    /// Drop idle sessions (closing their observer sessions) and open a new one.
    fn open_session(&self) -> Result<String, String> {
        let id = encode_hex(&random_16().map_err(|error| error.to_string())?);
        let mut sessions = self.sessions.lock().unwrap();
        let now = Instant::now();
        sessions.retain(|_, session| now.duration_since(session.last_used) <= SESSION_IDLE);
        if sessions.len() >= MAX_SESSIONS {
            return Err(format!("too many MCP sessions (limit {MAX_SESSIONS})"));
        }
        sessions.insert(
            id.clone(),
            McpSession {
                kernel: Arc::new(self.kernel.observer_session()),
                last_used: now,
            },
        );
        Ok(id)
    }

    /// Resolve a client session id. The scan is linear and constant-time per
    /// candidate so a session id cannot be recovered from response timing.
    fn session(&self, id: &str) -> Option<Arc<SessionHandle>> {
        if id.len() != 32 {
            return None;
        }
        let now = Instant::now();
        let mut sessions = self.sessions.lock().unwrap();
        sessions.retain(|_, session| now.duration_since(session.last_used) <= SESSION_IDLE);
        let mut found = None;
        for (candidate, session) in sessions.iter_mut() {
            if same_bytes(candidate.as_bytes(), id.as_bytes()) {
                session.last_used = now;
                found = Some(Arc::clone(&session.kernel));
            }
        }
        found
    }

    /// One entry-layer audit line. Fails closed: no line, no result.
    fn audit(
        &self,
        session: &SessionHandle,
        target: &str,
        allowed: bool,
        reason: Option<String>,
    ) -> Result<(), String> {
        self.kernel
            .audit_entry(
                session,
                AUDIT_OP,
                &cap_chars(target, MAX_AUDIT_REASON),
                allowed,
                reason.map(|text| cap_chars(&text, MAX_AUDIT_REASON)),
            )
            .map_err(|error| error.to_string())
    }
}

// ---------- transport ----------

/// Connection accounting. A connection that has not yet proved it holds the
/// token is counted apart from the ones that have, so peers which never finish
/// a request can only ever occupy [`MAX_UNAUTHENTICATED`] long-lived slots.
#[derive(Default)]
struct Slots {
    authenticated: AtomicUsize,
    unauthenticated: AtomicUsize,
}

impl Slots {
    fn total(&self) -> usize {
        self.authenticated.load(Ordering::SeqCst) + self.unauthenticated.load(Ordering::SeqCst)
    }
}

/// One connection's slot. It starts in the unauthenticated pool and moves to
/// the authenticated one the moment the token checks out.
struct SlotGuard {
    slots: Arc<Slots>,
    authenticated: Cell<bool>,
}

impl SlotGuard {
    fn promote(&self) {
        if !self.authenticated.replace(true) {
            self.slots.unauthenticated.fetch_sub(1, Ordering::SeqCst);
            self.slots.authenticated.fetch_add(1, Ordering::SeqCst);
        }
    }
}

impl Drop for SlotGuard {
    fn drop(&mut self) {
        if self.authenticated.get() {
            self.slots.authenticated.fetch_sub(1, Ordering::SeqCst);
        } else {
            self.slots.unauthenticated.fetch_sub(1, Ordering::SeqCst);
        }
    }
}

fn accept_loop(
    listener: TcpListener,
    ctx: Arc<Ctx>,
    slots: Arc<Slots>,
    shutdown: Arc<AtomicBool>,
) {
    while !shutdown.load(Ordering::SeqCst) {
        match listener.accept() {
            Ok((mut stream, _)) => {
                if slots.total() >= MAX_CONNECTIONS {
                    let _ = write_response(&mut stream, too_many());
                    continue;
                }
                // Only the unauthenticated pool grants the long deadline; once
                // it is full a new connection is on probation, so a slow peer
                // cannot keep a client that holds the token out of the entry.
                let deadline = Instant::now()
                    + if slots.unauthenticated.load(Ordering::SeqCst) < MAX_UNAUTHENTICATED {
                        AUTH_DEADLINE
                    } else {
                        PROBATION_DEADLINE
                    };
                slots.unauthenticated.fetch_add(1, Ordering::SeqCst);
                let guard = Arc::clone(&slots);
                let ctx = Arc::clone(&ctx);
                let spawned = thread::Builder::new()
                    .name("eb-mcp-conn".into())
                    .spawn(move || {
                        let slot = SlotGuard {
                            slots: guard,
                            authenticated: Cell::new(false),
                        };
                        let _ = serve_connection(stream, &ctx, deadline, &slot);
                    });
                if spawned.is_err() {
                    // The connection thread never ran, so its guard never
                    // existed: release the slot here.
                    slots.unauthenticated.fetch_sub(1, Ordering::SeqCst);
                }
            }
            Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                thread::sleep(Duration::from_millis(10));
            }
            Err(error) if error.kind() == std::io::ErrorKind::Interrupted => {}
            Err(_) => break,
        }
    }
}

fn serve_connection(
    mut stream: TcpStream,
    ctx: &Ctx,
    deadline: Instant,
    slot: &SlotGuard,
) -> std::io::Result<()> {
    stream.set_nonblocking(false)?;
    stream.set_write_timeout(Some(WRITE_TIMEOUT))?;
    let raw = match read_request(&mut stream, deadline) {
        Ok(raw) => raw,
        Err(ReadFail::HeaderTooLarge) => return write_response(&mut stream, text(431, "header too large")),
        Err(ReadFail::BodyTooLarge) => return write_response(&mut stream, text(413, "body too large")),
        Err(ReadFail::LengthRequired) => return write_response(&mut stream, text(411, "length required")),
        Err(ReadFail::BadRequest) => return write_response(&mut stream, text(400, "bad request")),
        // A stalled connection, one that ran out its deadline, and a broken
        // one are closed without a word: none of them ever became a request.
        Err(ReadFail::Timeout) | Err(ReadFail::Deadline) | Err(ReadFail::Io) => return Ok(()),
    };
    let response = match gate(ctx, &raw) {
        Err(response) => response,
        Ok(()) => {
            // The token checked out: this connection stops competing for the
            // unauthenticated pool.
            slot.promote();
            match serde_json::from_slice::<Value>(&raw.body) {
                Ok(message) => dispatch_rpc(ctx, &raw, message),
                Err(_) => rpc_error(400, Value::Null, -32700, "parse error"),
            }
        }
    };
    write_response(&mut stream, response)
}

struct RawRequest {
    method: String,
    path: String,
    headers: HashMap<String, String>,
    body: Vec<u8>,
}

enum ReadFail {
    Timeout,
    Deadline,
    Io,
    HeaderTooLarge,
    BodyTooLarge,
    LengthRequired,
    BadRequest,
}

fn read_some(stream: &mut TcpStream, buf: &mut [u8], deadline: Instant) -> Result<usize, ReadFail> {
    let remaining = deadline.saturating_duration_since(Instant::now());
    if remaining.is_zero() {
        return Err(ReadFail::Deadline);
    }
    // Each read is still bounded on its own, so a stalled peer cannot hold the
    // thread; the deadline is what stops one that keeps dripping bytes. Never
    // zero, which std reads as "no timeout at all".
    let timeout = remaining.max(Duration::from_millis(1)).min(READ_TIMEOUT);
    if stream.set_read_timeout(Some(timeout)).is_err() {
        return Err(ReadFail::Io);
    }
    match stream.read(buf) {
        Ok(0) => Err(ReadFail::Io),
        Ok(n) => Ok(n),
        Err(error)
            if error.kind() == std::io::ErrorKind::TimedOut
                || error.kind() == std::io::ErrorKind::WouldBlock =>
        {
            Err(ReadFail::Timeout)
        }
        Err(_) => Err(ReadFail::Io),
    }
}

fn read_request(stream: &mut TcpStream, deadline: Instant) -> Result<RawRequest, ReadFail> {
    let mut buf: Vec<u8> = Vec::new();
    let mut chunk = [0u8; 2048];
    let header_end = loop {
        if let Some(position) = buf.windows(4).position(|window| window == b"\r\n\r\n") {
            break position;
        }
        if buf.len() >= HEADER_LIMIT {
            return Err(ReadFail::HeaderTooLarge);
        }
        let read = read_some(stream, &mut chunk, deadline)?;
        buf.extend_from_slice(&chunk[..read]);
    };
    let head = String::from_utf8_lossy(&buf[..header_end]).into_owned();
    let mut lines = head.split("\r\n");
    let request_line = lines.next().unwrap_or("");
    let mut parts = request_line.split_whitespace();
    let method = parts.next().unwrap_or("").to_string();
    let target = parts.next().unwrap_or("").to_string();
    if method.is_empty() || target.is_empty() {
        return Err(ReadFail::BadRequest);
    }
    let path = target.split('?').next().unwrap_or("").to_string();
    let mut headers: HashMap<String, String> = HashMap::new();
    for line in lines {
        let Some((name, value)) = line.split_once(':') else {
            return Err(ReadFail::BadRequest);
        };
        let name = name.trim().to_ascii_lowercase();
        let value = value.trim().to_string();
        // Two framing headers with different values is request smuggling; two
        // identical ones are harmless, so only the conflict is refused.
        if let Some(previous) = headers.get(&name) {
            if name == "content-length" && previous != &value {
                return Err(ReadFail::BadRequest);
            }
        }
        headers.insert(name, value);
    }
    let mut body = buf[header_end + 4..].to_vec();
    if method == "POST" {
        let Some(length) = headers
            .get("content-length")
            .and_then(|value| value.parse::<usize>().ok())
        else {
            return Err(ReadFail::LengthRequired);
        };
        if length > BODY_LIMIT {
            return Err(ReadFail::BodyTooLarge);
        }
        if headers
            .get("expect")
            .is_some_and(|value| value.eq_ignore_ascii_case("100-continue"))
        {
            let _ = stream.write_all(b"HTTP/1.1 100 Continue\r\n\r\n");
            let _ = stream.flush();
        }
        while body.len() < length {
            let read = read_some(stream, &mut chunk, deadline)?;
            body.extend_from_slice(&chunk[..read]);
        }
        body.truncate(length);
    }
    Ok(RawRequest {
        method,
        path,
        headers,
        body,
    })
}

/// Everything that must hold before the body is looked at. Split from the
/// dispatch so that a connection whose token checks out stops competing for the
/// unauthenticated slots.
fn gate(ctx: &Ctx, raw: &RawRequest) -> Result<(), Response> {
    let host = raw.headers.get("host").map(String::as_str).unwrap_or("");
    if host != format!("127.0.0.1:{}", ctx.port) && host != format!("[::1]:{}", ctx.port) {
        return Err(text(400, "bad host"));
    }
    if raw.method != "POST" {
        let mut response = text(405, "method not allowed");
        response.headers.push(("Allow".to_string(), "POST".to_string()));
        return Err(response);
    }
    let Some(rest) = raw.path.strip_prefix("/t/") else {
        return Err(text(404, "not found"));
    };
    let Some((token, tail)) = rest.split_once('/') else {
        return Err(text(404, "not found"));
    };
    if tail != "mcp" || !same_bytes(token.as_bytes(), ctx.token.as_bytes()) {
        return Err(text(404, "not found"));
    }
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
        return Err(text(415, "expected application/json"));
    }
    if let Some(origin) = raw.headers.get("origin") {
        let own = format!("http://127.0.0.1:{}", ctx.port);
        let own_v6 = format!("http://[::1]:{}", ctx.port);
        if origin != &own && origin != &own_v6 {
            return Err(text(403, "bad origin"));
        }
    }
    if raw
        .headers
        .get("sec-fetch-site")
        .is_some_and(|value| value.eq_ignore_ascii_case("cross-site"))
    {
        return Err(text(403, "cross-site"));
    }
    Ok(())
}

fn dispatch_rpc(ctx: &Ctx, raw: &RawRequest, message: Value) -> Response {
    let Value::Object(map) = &message else {
        return rpc_error(
            400,
            Value::Null,
            -32600,
            "a JSON-RPC message must be an object; batching is not supported",
        );
    };
    let method = map.get("method").and_then(Value::as_str);
    if method == Some("tools/call") {
        // Recognisable from its method alone, so it is routed before any other
        // field is judged: a malformed call still leaves exactly one audit line.
        return dispatch_tool_call(ctx, raw, map);
    }
    if map.get("jsonrpc").and_then(Value::as_str) != Some("2.0") {
        return rpc_error(400, Value::Null, -32600, "jsonrpc must be \"2.0\"");
    }
    let Some(method) = method else {
        return rpc_error(400, Value::Null, -32600, "method must be a string");
    };
    let id = map.get("id").cloned().unwrap_or(Value::Null);
    let is_request = match &id {
        Value::Null => false,
        Value::String(_) | Value::Number(_) => true,
        _ => return rpc_error(400, Value::Null, -32600, "id must be a string or a number"),
    };
    let params = map.get("params").cloned().unwrap_or(Value::Null);

    if method == "initialize" {
        if !is_request {
            return accepted();
        }
        return initialize(ctx, id, &params);
    }

    let session_id = raw
        .headers
        .get("mcp-session-id")
        .map(String::as_str)
        .unwrap_or("");
    if ctx.session(session_id).is_none() {
        return rpc_error(400, id, -32000, "no valid MCP session");
    }

    if !is_request {
        return accepted();
    }

    match method {
        "ping" => rpc_result(id, json!({})),
        "tools/list" => rpc_result(id, tool_catalog()),
        other => rpc_error(200, id, -32601, &format!("unknown method {other}")),
    }
}

/// One `tools/call`, whatever shape it arrived in, leaves exactly one audit line
/// behind. A call with no usable name has no tool to run, so it is refused after
/// its line is written; a call that cannot even be answered keeps its line too.
fn dispatch_tool_call(ctx: &Ctx, raw: &RawRequest, map: &Map<String, Value>) -> Response {
    let id = map.get("id").cloned().unwrap_or(Value::Null);
    let params = map.get("params").cloned().unwrap_or(Value::Null);
    let target = tool_name_of(&params);
    let session = ctx.session(
        raw.headers
            .get("mcp-session-id")
            .map(String::as_str)
            .unwrap_or(""),
    );

    if map.get("jsonrpc").and_then(Value::as_str) != Some("2.0") {
        return refuse_tool_call(
            ctx,
            session.as_deref(),
            &target,
            "jsonrpc must be \"2.0\"",
            Value::Null,
            400,
            -32600,
        );
    }
    let is_request = match &id {
        Value::Null => false,
        Value::String(_) | Value::Number(_) => true,
        _ => {
            return refuse_tool_call(
                ctx,
                session.as_deref(),
                &target,
                "id must be a string or a number",
                Value::Null,
                400,
                -32600,
            )
        }
    };
    let Some(session) = session else {
        // An unauthenticated tool call is still an attempt against the control
        // plane: record it on the entry's own observer session.
        return refuse_tool_call(
            ctx,
            None,
            &target,
            "no valid MCP session",
            id,
            400,
            -32000,
        );
    };
    if !is_request {
        return match ctx.audit(
            &session,
            &target,
            false,
            Some("tools/call must be a request, not a notification".to_string()),
        ) {
            Ok(()) => accepted(),
            Err(error) => rpc_error(
                400,
                Value::Null,
                -32000,
                &format!("the audit line could not be recorded ({error})"),
            ),
        };
    }
    let Some(name) = params.get("name").and_then(Value::as_str) else {
        return refuse_tool_call(
            ctx,
            Some(&session),
            &target,
            "tools/call needs a string name",
            id,
            400,
            -32602,
        );
    };
    let arguments = params.get("arguments").cloned().unwrap_or(Value::Null);
    let reply = call_tool(ctx, &session, name, &arguments);
    rpc_result(
        id,
        json!({
            "content": [{ "type": "text", "text": reply.text }],
            "isError": !reply.ok,
        }),
    )
}

/// Write the one audit line a refused call owes, then answer it. A session that
/// never existed is recorded on the entry's own observer session.
fn refuse_tool_call(
    ctx: &Ctx,
    session: Option<&SessionHandle>,
    target: &str,
    reason: &str,
    id: Value,
    status: u16,
    code: i64,
) -> Response {
    let audited = match session {
        Some(session) => ctx.audit(session, target, false, Some(reason.to_string())),
        None => ctx.audit(&ctx.anonymous, target, false, Some(reason.to_string())),
    };
    match audited {
        Ok(()) => rpc_error(status, id, code, reason),
        Err(error) => rpc_error(
            status,
            id,
            code,
            &format!("{reason}; the audit line could not be recorded ({error})"),
        ),
    }
}

fn initialize(ctx: &Ctx, id: Value, params: &Value) -> Response {
    let requested = params
        .get("protocolVersion")
        .and_then(Value::as_str)
        .unwrap_or("");
    let protocol = if SUPPORTED_PROTOCOLS.contains(&requested) {
        requested.to_string()
    } else {
        SUPPORTED_PROTOCOLS[0].to_string()
    };
    let session_id = match ctx.open_session() {
        Ok(session_id) => session_id,
        Err(reason) => return rpc_error(503, id, -32000, &reason),
    };
    let mut response = rpc_result(
        id,
        json!({
            "protocolVersion": protocol,
            "capabilities": { "tools": { "listChanged": false } },
            "serverInfo": { "name": SERVER_NAME, "version": SERVER_VERSION },
            "instructions": "Read-only views of the EvoBuddy kernel control plane plus approval \
answers, explicit cancels and coordinator wakes, on an observer session. Every tool call is audited.",
        }),
    );
    response
        .headers
        .push(("Mcp-Session-Id".to_string(), session_id));
    response
}

fn tool_name_of(params: &Value) -> String {
    match params.get("name").and_then(Value::as_str) {
        Some(name) => cap_chars(name, MAX_TEXT),
        None => "tools/call".to_string(),
    }
}

// ---------- tools ----------

struct ToolReply {
    ok: bool,
    text: String,
}

/// Why a tool call produced no result.
enum ToolFail {
    /// Refused before any kernel entry point ran: this entry audits it.
    Entry(String),
    /// A kernel entry point refused or failed, and already audited itself.
    Kernel(String),
}

impl ToolFail {
    fn entry(reason: impl Into<String>) -> ToolFail {
        ToolFail::Entry(reason.into())
    }
}

/// Run one tool call and leave exactly one audit line behind.
fn call_tool(ctx: &Ctx, session: &SessionHandle, name: &str, arguments: &Value) -> ToolReply {
    let args = match arguments {
        Value::Object(map) => map.clone(),
        Value::Null => Map::new(),
        _ => {
            return finish_entry_failure(
                ctx,
                session,
                name,
                "arguments must be an object".to_string(),
            )
        }
    };
    let target = audit_target(name, &args);
    match run_tool(ctx, session, name, &args) {
        Ok(value) => {
            if delegates_to_kernel(name) {
                // The kernel entry point wrote the line for this call.
                return ToolReply {
                    ok: true,
                    text: value.to_string(),
                };
            }
            match ctx.audit(session, &target, true, None) {
                Ok(()) => ToolReply {
                    ok: true,
                    text: value.to_string(),
                },
                Err(error) => ToolReply {
                    ok: false,
                    text: json!({
                        "error": format!(
                            "the audit line could not be recorded ({error}); the call was refused"
                        )
                    })
                    .to_string(),
                },
            }
        }
        Err(ToolFail::Entry(reason)) => finish_entry_failure(ctx, session, &target, reason),
        Err(ToolFail::Kernel(reason)) => ToolReply {
            ok: false,
            text: json!({ "error": reason }).to_string(),
        },
    }
}

fn finish_entry_failure(
    ctx: &Ctx,
    session: &SessionHandle,
    target: &str,
    reason: String,
) -> ToolReply {
    let audited = ctx.audit(session, target, false, Some(reason.clone()));
    let error = match audited {
        Ok(()) => reason,
        Err(error) => format!("{reason}; the audit line could not be recorded ({error})"),
    };
    ToolReply {
        ok: false,
        text: json!({ "error": error }).to_string(),
    }
}

/// The mutating tools whose audit line the kernel itself writes.
fn delegates_to_kernel(name: &str) -> bool {
    matches!(name, "kernel_approve" | "kernel_wake" | "kernel_cancel")
}

fn run_tool(
    ctx: &Ctx,
    session: &SessionHandle,
    name: &str,
    args: &Map<String, Value>,
) -> Result<Value, ToolFail> {
    match name {
        "kernel_mailbox" => tool_mailbox(ctx, args),
        "kernel_audit" => tool_audit(ctx, args),
        "kernel_status" => tool_status(ctx, session, args),
        "kernel_approve" => tool_approve(ctx, session, args),
        "kernel_wake" => tool_wake(ctx, session, args),
        "kernel_cancel" => tool_cancel(ctx, session, args),
        other => Err(ToolFail::entry(format!(
            "tool {other} is not exposed to an observer session"
        ))),
    }
}

fn tool_mailbox(ctx: &Ctx, args: &Map<String, Value>) -> Result<Value, ToolFail> {
    let run = opt_id::<RunId>(args, "run")?;
    let dispatch = opt_id::<DispatchId>(args, "dispatch")?;
    let state = match opt_string(args, "state")? {
        None => StateFilter::Any,
        Some(text) => parse_state(&text)?,
    };
    let kind = match opt_string(args, "kind")? {
        None => None,
        Some(text) => Some(parse_kind(&text)?),
    };
    let limit = limit_of(args)?;
    let mut records = ctx.kernel.all_messages();
    if let Some(run) = &run {
        records.retain(|record| &record.run == run);
    }
    if let Some(dispatch) = &dispatch {
        records.retain(|record| record.dispatch.as_ref() == Some(dispatch));
    }
    if let Some(kind) = kind {
        records.retain(|record| record.kind == kind);
    }
    records.retain(|record| state_matches(state, record.state));
    Ok(json!({ "messages": rows(&records, limit)? }))
}

fn tool_audit(ctx: &Ctx, args: &Map<String, Value>) -> Result<Value, ToolFail> {
    let since = opt_u64(args, "since")?.unwrap_or(0);
    let op = opt_string(args, "op")?;
    let session_kind = opt_string(args, "session_kind")?;
    let allowed = opt_bool(args, "allowed")?;
    let target = opt_string(args, "target")?;
    let limit = limit_of(args)?;
    let mut rows_out: Vec<Value> = Vec::new();
    for persisted in ctx.kernel.events_since(EventCursor(since)) {
        let KernelEvent::EntryAudited {
            op: row_op,
            target: row_target,
            session: row_session,
            kind: row_kind,
            allowed: row_allowed,
            reason: row_reason,
        } = &persisted.event
        else {
            continue;
        };
        if let Some(wanted) = &op {
            if row_op != wanted {
                continue;
            }
        }
        if let Some(wanted) = &session_kind {
            if row_kind != wanted {
                continue;
            }
        }
        if let Some(wanted) = allowed {
            if *row_allowed != wanted {
                continue;
            }
        }
        if let Some(wanted) = &target {
            if !row_target.contains(wanted.as_str()) {
                continue;
            }
        }
        rows_out.push(json!({
            "seq": persisted.seq,
            "ts_ms": persisted.ts_ms,
            "op": row_op,
            "target": row_target,
            "session": row_session,
            "kind": row_kind,
            "allowed": row_allowed,
            "reason": row_reason,
        }));
    }
    Ok(json!({ "rows": rows_value(rows_out, limit) }))
}

fn tool_status(
    ctx: &Ctx,
    session: &SessionHandle,
    args: &Map<String, Value>,
) -> Result<Value, ToolFail> {
    let run = opt_id::<RunId>(args, "run")?;
    let task = opt_id::<TaskId>(args, "task")?;
    let dispatch = opt_id::<DispatchId>(args, "dispatch")?;
    let limit = limit_of(args)?;
    let approvals = ctx.kernel.list_pending_approvals(session);
    let reviews = ctx.kernel.pending_reviews();
    let questions = ctx.kernel.open_questions();
    Ok(json!({
        "owner": to_value(&ctx.kernel.owner_info())?,
        "run": match &run {
            Some(id) => to_value(&ctx.kernel.run(id))?,
            None => Value::Null,
        },
        "task": match &task {
            Some(id) => to_value(&ctx.kernel.task(id))?,
            None => Value::Null,
        },
        "dispatch": match &dispatch {
            Some(id) => to_value(&ctx.kernel.get_dispatch(id))?,
            None => Value::Null,
        },
        "pending_approvals": rows(&approvals, limit)?,
        "pending_reviews": rows(&reviews, limit)?,
        "open_questions": rows(&questions, limit)?,
    }))
}

fn tool_approve(
    ctx: &Ctx,
    session: &SessionHandle,
    args: &Map<String, Value>,
) -> Result<Value, ToolFail> {
    let approval = opt_id::<ApprovalId>(args, "approval")?
        .ok_or_else(|| ToolFail::entry("approval is required"))?;
    let verdict = req_string(args, "verdict")?;
    let allow = match verdict.as_str() {
        "allow" => true,
        "deny" => false,
        other => {
            return Err(ToolFail::entry(format!(
                "verdict must be allow or deny, got {other}"
            )))
        }
    };
    // A pinned version is how a caller proves a revoked grant cannot be
    // resurrected by a late answer. Without one the record's current version
    // is used; an unknown record still goes to the kernel, which refuses it
    // and audits the refusal (the CLI entry returns early instead, and leaves
    // that call unaudited — §13.15).
    let version = match opt_u64(args, "grant_version")? {
        Some(version) => version,
        None => ctx
            .kernel
            .approval(&approval)
            .map(|record| record.grant_version)
            .unwrap_or(0),
    };
    match ctx
        .kernel
        .respond_approval(session, &approval, version, allow)
    {
        Ok(()) => Ok(json!({
            "approval": approval,
            "verdict": verdict,
            "grant_version": version,
            "ok": true,
        })),
        Err(error) => Err(ToolFail::Kernel(error.to_string())),
    }
}

fn tool_wake(
    ctx: &Ctx,
    session: &SessionHandle,
    args: &Map<String, Value>,
) -> Result<Value, ToolFail> {
    let run = opt_id::<RunId>(args, "run")?.ok_or_else(|| ToolFail::entry("run is required"))?;
    let reason = match opt_string(args, "reason")? {
        Some(text) => cap_chars(&text, MAX_REASON),
        None => "mcp wake".to_string(),
    };
    let key = match opt_string(args, "key")? {
        Some(text) => text,
        None => format!("mcp-wake:{run}:{reason}"),
    };
    // The marker only: redelivering mail is the reader's business (an external
    // client is not the coordinator), and one tool call must stay one audit
    // line.
    match ctx
        .kernel
        .wake_coordinator(session, &run, &reason, IdempotencyKey::new(key))
    {
        Ok(Some(message)) => Ok(json!({ "run": run, "wake": message, "ok": true })),
        Ok(None) => Ok(json!({
            "run": run,
            "wake": Value::Null,
            "ok": true,
            "note": "nothing to wake: no unprocessed mail, or the run is not active",
        })),
        Err(error) => Err(ToolFail::Kernel(error.to_string())),
    }
}

fn tool_cancel(
    ctx: &Ctx,
    session: &SessionHandle,
    args: &Map<String, Value>,
) -> Result<Value, ToolFail> {
    let run = opt_id::<RunId>(args, "run")?;
    let dispatch = opt_id::<DispatchId>(args, "dispatch")?;
    match (&run, &dispatch) {
        (Some(_), Some(_)) | (None, None) => {
            return Err(ToolFail::entry("cancel needs exactly one of run or dispatch"))
        }
        (Some(run), None) => match ctx.kernel.cancel_run(session, run) {
            Ok(()) => Ok(json!({ "kind": "run", "run": run, "ok": true })),
            Err(error) => Err(ToolFail::Kernel(error.to_string())),
        },
        (None, Some(dispatch)) => match ctx.kernel.cancel_dispatch(session, dispatch) {
            Ok(()) => Ok(json!({ "kind": "dispatch", "dispatch": dispatch, "ok": true })),
            Err(error) => Err(ToolFail::Kernel(error.to_string())),
        },
    }
}

// ---------- argument parsing ----------

#[derive(Clone, Copy)]
enum StateFilter {
    Any,
    Open,
    Exact(MessageState),
}

fn state_matches(filter: StateFilter, state: MessageState) -> bool {
    match filter {
        StateFilter::Any => true,
        StateFilter::Open => state.is_open(),
        StateFilter::Exact(exact) => state == exact,
    }
}

fn parse_state(text: &str) -> Result<StateFilter, ToolFail> {
    Ok(match text {
        "all" => StateFilter::Any,
        "open" => StateFilter::Open,
        "queued" => StateFilter::Exact(MessageState::Queued),
        "delivered" => StateFilter::Exact(MessageState::Delivered),
        "read" => StateFilter::Exact(MessageState::Read),
        "handled" => StateFilter::Exact(MessageState::Handled),
        "settled" => StateFilter::Exact(MessageState::Settled),
        "dropped" => StateFilter::Exact(MessageState::Dropped),
        other => {
            return Err(ToolFail::entry(format!(
                "state must be queued|delivered|read|handled|settled|dropped|open|all, got {other}"
            )))
        }
    })
}

fn parse_kind(text: &str) -> Result<MessageKind, ToolFail> {
    Ok(match text {
        "instruction" => MessageKind::Instruction,
        "question" => MessageKind::Question,
        "answer" => MessageKind::Answer,
        "result" => MessageKind::Result,
        "status" => MessageKind::Status,
        "wake" => MessageKind::Wake,
        other => {
            return Err(ToolFail::entry(format!(
                "kind must be instruction|question|answer|result|status|wake, got {other}"
            )))
        }
    })
}

fn opt_string(args: &Map<String, Value>, key: &str) -> Result<Option<String>, ToolFail> {
    match args.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(text)) => {
            if text.chars().count() > MAX_TEXT {
                return Err(ToolFail::entry(format!(
                    "{key} is longer than {MAX_TEXT} characters"
                )));
            }
            Ok(Some(text.clone()))
        }
        Some(_) => Err(ToolFail::entry(format!("{key} must be a string"))),
    }
}

fn req_string(args: &Map<String, Value>, key: &str) -> Result<String, ToolFail> {
    opt_string(args, key)?.ok_or_else(|| ToolFail::entry(format!("{key} is required")))
}

fn opt_u64(args: &Map<String, Value>, key: &str) -> Result<Option<u64>, ToolFail> {
    match args.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Number(number)) => number
            .as_u64()
            .map(Some)
            .ok_or_else(|| ToolFail::entry(format!("{key} must be a non-negative integer"))),
        Some(_) => Err(ToolFail::entry(format!(
            "{key} must be a non-negative integer"
        ))),
    }
}

fn opt_bool(args: &Map<String, Value>, key: &str) -> Result<Option<bool>, ToolFail> {
    match args.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Bool(value)) => Ok(Some(*value)),
        Some(_) => Err(ToolFail::entry(format!("{key} must be true or false"))),
    }
}

fn opt_id<T: std::str::FromStr<Err = ()>>(
    args: &Map<String, Value>,
    key: &str,
) -> Result<Option<T>, ToolFail> {
    match opt_string(args, key)? {
        None => Ok(None),
        Some(text) => text
            .parse::<T>()
            .map(Some)
            .map_err(|_| ToolFail::entry(format!("{key} is not a valid id: {text}"))),
    }
}

fn limit_of(args: &Map<String, Value>) -> Result<usize, ToolFail> {
    match opt_u64(args, "limit")? {
        None => Ok(DEFAULT_ROWS),
        Some(0) => Err(ToolFail::entry("limit must be at least 1")),
        Some(limit) if limit > MAX_ROWS as u64 => Err(ToolFail::entry(format!(
            "limit must not exceed {MAX_ROWS}"
        ))),
        Some(limit) => Ok(limit as usize),
    }
}

// ---------- result shaping ----------

fn to_value<T: Serialize>(value: &T) -> Result<Value, ToolFail> {
    serde_json::to_value(value).map_err(|error| ToolFail::entry(error.to_string()))
}

/// A list result: the most recent `limit` rows, oldest first, plus whether
/// older ones were left out. Truncation is always visible.
fn rows<T: Serialize>(items: &[T], limit: usize) -> Result<Value, ToolFail> {
    let total = items.len();
    let kept = if total > limit {
        &items[total - limit..]
    } else {
        items
    };
    Ok(json!({
        "items": to_value(&kept)?,
        "count": kept.len(),
        "truncated": total > limit,
    }))
}

fn rows_value(items: Vec<Value>, limit: usize) -> Value {
    let total = items.len();
    let kept = if total > limit {
        items[total - limit..].to_vec()
    } else {
        items
    };
    json!({
        "items": kept,
        "count": kept.len(),
        "truncated": total > limit,
    })
}

fn audit_target(name: &str, args: &Map<String, Value>) -> String {
    let mut target = String::from(name);
    for key in ["approval", "run", "task", "dispatch"] {
        if let Some(Value::String(id)) = args.get(key) {
            target.push(' ');
            target.push_str(&cap_chars(id, MAX_TEXT));
        }
    }
    target
}

fn tool_catalog() -> Value {
    json!({
        "tools": [
            {
                "name": "kernel_mailbox",
                "description": "Read the kernel mailbox: durable messages across runs, oldest first. \
Read-only; it does not deliver, ack or settle anything. Returns the most recent `limit` matches.",
                "inputSchema": {
                    "type": "object",
                    "properties": {
                        "run": { "type": "string", "description": "run id (run_...)" },
                        "dispatch": { "type": "string", "description": "dispatch id (disp_...)" },
                        "state": {
                            "type": "string",
                            "enum": ["all", "open", "queued", "delivered", "read", "handled", "settled", "dropped"]
                        },
                        "kind": {
                            "type": "string",
                            "enum": ["instruction", "question", "answer", "result", "status", "wake"]
                        },
                        "limit": { "type": "integer", "minimum": 1, "maximum": MAX_ROWS }
                    }
                }
            },
            {
                "name": "kernel_audit",
                "description": "Read cross-entry audit lines (EntryAudited) from the durable event log, \
oldest first. Every tool call on this entry leaves exactly one such line.",
                "inputSchema": {
                    "type": "object",
                    "properties": {
                        "since": { "type": "integer", "minimum": 0, "description": "first event seq to read" },
                        "op": { "type": "string", "description": "exact op, e.g. respond_approval or mcp_tool_call" },
                        "session_kind": { "type": "string", "enum": ["control", "observer"] },
                        "allowed": { "type": "boolean" },
                        "target": { "type": "string", "description": "substring of the target" },
                        "limit": { "type": "integer", "minimum": 1, "maximum": MAX_ROWS }
                    }
                }
            },
            {
                "name": "kernel_status",
                "description": "Read run/task/dispatch state by id, plus the owner's pending approvals, \
dispatches awaiting review and open questions. Read-only.",
                "inputSchema": {
                    "type": "object",
                    "properties": {
                        "run": { "type": "string" },
                        "task": { "type": "string" },
                        "dispatch": { "type": "string" },
                        "limit": { "type": "integer", "minimum": 1, "maximum": MAX_ROWS }
                    }
                }
            },
            {
                "name": "kernel_approve",
                "description": "Answer a pending approval, exactly as the CLI operator entry does: the \
record is the authorization, any live session may answer it, and a stale grant_version is refused. \
Both outcomes are audited.",
                "inputSchema": {
                    "type": "object",
                    "required": ["approval", "verdict"],
                    "properties": {
                        "approval": { "type": "string", "description": "approval id (appr_...)" },
                        "verdict": { "type": "string", "enum": ["allow", "deny"] },
                        "grant_version": {
                            "type": "integer",
                            "minimum": 0,
                            "description": "pin the version you saw; omit to use the record's current one"
                        }
                    }
                }
            },
            {
                "name": "kernel_wake",
                "description": "Write one wake marker for a run's coordinator (idempotent on the key, \
never dispatches, never redelivers mail). A run that is not active is not woken.",
                "inputSchema": {
                    "type": "object",
                    "required": ["run"],
                    "properties": {
                        "run": { "type": "string", "description": "run id (run_...)" },
                        "reason": { "type": "string" },
                        "key": { "type": "string", "description": "idempotency key (default mcp-wake:<run>:<reason>)" }
                    }
                }
            },
            {
                "name": "kernel_cancel",
                "description": "Request cancellation of exactly one run or one dispatch, exactly as \
the CLI operator entry does: the kernel records the cancel, invalidates its authorizations and \
audits the outcome. An observer session never cancels anything on exit.",
                "inputSchema": {
                    "type": "object",
                    "properties": {
                        "run": { "type": "string", "description": "run id (run_...)" },
                        "dispatch": { "type": "string", "description": "dispatch id (disp_...)" }
                    }
                }
            }
        ]
    })
}

// ---------- responses ----------

struct Response {
    status: u16,
    headers: Vec<(String, String)>,
    body: Vec<u8>,
}

fn bytes(status: u16, content_type: &str, body: Vec<u8>) -> Response {
    Response {
        status,
        headers: vec![
            ("Content-Type".to_string(), content_type.to_string()),
            ("Cache-Control".to_string(), "no-store".to_string()),
            ("X-Content-Type-Options".to_string(), "nosniff".to_string()),
        ],
        body,
    }
}

fn text(status: u16, body: &str) -> Response {
    bytes(status, "text/plain; charset=utf-8", body.as_bytes().to_vec())
}

fn json_body(status: u16, value: &Value) -> Response {
    bytes(status, "application/json", value.to_string().into_bytes())
}

fn rpc_result(id: Value, result: Value) -> Response {
    json_body(200, &json!({ "jsonrpc": "2.0", "id": id, "result": result }))
}

fn rpc_error(status: u16, id: Value, code: i64, message: &str) -> Response {
    json_body(
        status,
        &json!({
            "jsonrpc": "2.0",
            "id": id,
            "error": { "code": code, "message": message },
        }),
    )
}

fn accepted() -> Response {
    Response {
        status: 202,
        headers: vec![("Cache-Control".to_string(), "no-store".to_string())],
        body: Vec::new(),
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
    head.push_str(&format!("Content-Length: {}\r\n\r\n", response.body.len()));
    stream.write_all(head.as_bytes())?;
    stream.write_all(&response.body)?;
    stream.flush()
}

fn reason(status: u16) -> &'static str {
    match status {
        200 => "OK",
        202 => "Accepted",
        400 => "Bad Request",
        403 => "Forbidden",
        404 => "Not Found",
        405 => "Method Not Allowed",
        411 => "Length Required",
        413 => "Payload Too Large",
        415 => "Unsupported Media Type",
        431 => "Request Header Fields Too Large",
        503 => "Service Unavailable",
        _ => "Error",
    }
}

// ---------- small helpers ----------

fn encode_hex(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        out.push(HEX[(byte >> 4) as usize] as char);
        out.push(HEX[(byte & 0xf) as usize] as char);
    }
    out
}

fn valid_token(token: &str) -> bool {
    (32..=128).contains(&token.len())
        && token
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-' || byte == b'_')
}

/// Secret comparison over a fixed span, so neither the value nor the length
/// of the server's secret shows up in response timing. Lengths are folded in
/// whole, so a longer input can never match by having its tail ignored — and
/// the server side is validated to at most `COMPARE_SPAN` bytes.
fn same_bytes(left: &[u8], right: &[u8]) -> bool {
    let mut diff = (left.len() ^ right.len()) as u64;
    for index in 0..COMPARE_SPAN {
        let a = left.get(index).copied().unwrap_or(0);
        let b = right.get(index).copied().unwrap_or(0);
        diff |= (a ^ b) as u64;
    }
    diff == 0
}

/// Truncate on a character boundary; audit lines and kernel inputs are bounded
/// even when the client is not.
fn cap_chars(text: &str, max: usize) -> String {
    if text.chars().count() <= max {
        return text.to_string();
    }
    text.chars().take(max).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agent::AgentRuntime;
    use crate::kernel_bridge::{KernelBridge, TurnRequest};
    use eb_api::{
        AgentEvent, AgentSink, AnswerHandle, AnswerSource, PermissionOption, PermissionPrompter,
        PermissionRequest, PermissionScope, TurnContext,
    };
    use eb_kernel::KernelConfig;
    use std::path::{Path, PathBuf};
    use std::sync::atomic::AtomicUsize;
    use std::sync::mpsc;

    const TOKEN: &str = "0123456789abcdef0123456789abcdef";

    fn temp_dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "eb-mcp-{name}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|time| time.as_nanos())
                .unwrap_or(0)
        ));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn bare_kernel(dir: &Path) -> Kernel {
        Kernel::open(dir, Vec::new(), KernelConfig::default()).unwrap()
    }

    // ---------- a minimal MCP client over the real socket ----------

    fn raw(port: u16, request: &str) -> (u16, HashMap<String, String>, String) {
        let mut stream = TcpStream::connect(("127.0.0.1", port)).unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(30)))
            .unwrap();
        stream.write_all(request.as_bytes()).unwrap();
        let mut response = String::new();
        stream.read_to_string(&mut response).unwrap();
        let (head, body) = response.split_once("\r\n\r\n").unwrap_or((&response, ""));
        let mut lines = head.split("\r\n");
        let status = lines
            .next()
            .unwrap_or("")
            .split_whitespace()
            .nth(1)
            .and_then(|code| code.parse::<u16>().ok())
            .unwrap_or(0);
        let mut headers = HashMap::new();
        for line in lines {
            if let Some((name, value)) = line.split_once(':') {
                headers.insert(name.trim().to_ascii_lowercase(), value.trim().to_string());
            }
        }
        (status, headers, body.to_string())
    }

    fn post(
        port: u16,
        path: &str,
        session: Option<&str>,
        extra: &[(&str, &str)],
        body: &str,
    ) -> (u16, HashMap<String, String>, Value) {
        let mut request = format!(
            "POST {path} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n",
            body.len()
        );
        if let Some(session) = session {
            request.push_str(&format!("Mcp-Session-Id: {session}\r\n"));
        }
        for (name, value) in extra {
            request.push_str(&format!("{name}: {value}\r\n"));
        }
        request.push_str("\r\n");
        request.push_str(body);
        let (status, headers, body) = raw(port, &request);
        (
            status,
            headers,
            serde_json::from_str(&body).unwrap_or(Value::Null),
        )
    }

    fn rpc(port: u16, session: Option<&str>, message: Value) -> (u16, HashMap<String, String>, Value) {
        let path = format!("/t/{TOKEN}/mcp");
        post(port, &path, session, &[], &message.to_string())
    }

    fn handshake(port: u16) -> String {
        let (status, headers, value) = rpc(
            port,
            None,
            json!({
                "jsonrpc": "2.0",
                "id": 1,
                "method": "initialize",
                "params": {
                    "protocolVersion": "2025-06-18",
                    "capabilities": {},
                    "clientInfo": { "name": "test client", "version": "1" }
                }
            }),
        );
        assert_eq!(status, 200, "{value}");
        assert_eq!(value["result"]["protocolVersion"], "2025-06-18");
        headers
            .get("mcp-session-id")
            .cloned()
            .expect("initialize must hand back a session id")
    }

    /// One `tools/call`: `(isError, the JSON the tool returned)`.
    fn call(port: u16, session: &str, name: &str, arguments: Value) -> (bool, Value) {
        let (status, _, value) = rpc(
            port,
            Some(session),
            json!({
                "jsonrpc": "2.0",
                "id": 2,
                "method": "tools/call",
                "params": { "name": name, "arguments": arguments }
            }),
        );
        assert_eq!(status, 200, "{value}");
        let result = &value["result"];
        let is_error = result["isError"].as_bool().expect("isError");
        let text = result["content"][0]["text"].as_str().expect("text content");
        (is_error, serde_json::from_str(text).expect("a tool returns JSON"))
    }

    #[derive(Debug, PartialEq)]
    struct AuditLine {
        op: String,
        target: String,
        session: String,
        kind: String,
        allowed: bool,
        reason: Option<String>,
    }

    fn audit_since(kernel: &Kernel, cursor: u64) -> Vec<AuditLine> {
        kernel
            .events_since(EventCursor(cursor))
            .into_iter()
            .filter_map(|persisted| match persisted.event {
                KernelEvent::EntryAudited {
                    op,
                    target,
                    session,
                    kind,
                    allowed,
                    reason,
                } => Some(AuditLine {
                    op,
                    target,
                    session: session.to_string(),
                    kind,
                    allowed,
                    reason,
                }),
                _ => None,
            })
            .collect()
    }

    /// The lines written by exactly one call, from the cursor just before it.
    fn lines_of_one_call(kernel: &Kernel, call: impl FnOnce()) -> Vec<AuditLine> {
        let before = kernel.latest_cursor().0;
        call();
        audit_since(kernel, before)
    }

    // ---------- a scripted host turn, for the live-approval probe ----------

    struct Scripted {
        script: Arc<dyn Fn(&AgentSink, Arc<dyn PermissionPrompter>) + Send + Sync>,
        started: Arc<AtomicUsize>,
    }

    impl Scripted {
        fn new(
            script: impl Fn(&AgentSink, Arc<dyn PermissionPrompter>) + Send + Sync + 'static,
        ) -> Arc<Self> {
            Arc::new(Self {
                script: Arc::new(script),
                started: Arc::new(AtomicUsize::new(0)),
            })
        }
    }

    struct DeafHandle;

    impl AnswerHandle for DeafHandle {
        fn cancel(&self) {}
    }

    impl AnswerSource for Scripted {
        fn start(&self, prompt: &str, sink: AgentSink) -> Box<dyn AnswerHandle> {
            self.start_in_context(
                prompt,
                sink,
                Arc::new(eb_api::DenyAll),
                None,
                None,
                TurnContext::default(),
            )
        }

        fn start_in_context(
            &self,
            _prompt: &str,
            sink: AgentSink,
            permissions: Arc<dyn PermissionPrompter>,
            _workspace: Option<PathBuf>,
            _route: Option<&str>,
            _context: TurnContext,
        ) -> Box<dyn AnswerHandle> {
            let script = self.script.clone();
            let started = self.started.clone();
            std::thread::spawn(move || {
                started.fetch_add(1, Ordering::SeqCst);
                script(&sink, permissions);
            });
            Box::new(DeafHandle)
        }
    }

    fn wait_for(bridge: &KernelBridge, token: u64, what: &str) -> Vec<AgentEvent> {
        let deadline = Instant::now() + Duration::from_secs(10);
        let mut seen = Vec::new();
        loop {
            for item in bridge.drain_events() {
                if item.token == token {
                    seen.push(item.event);
                }
            }
            if seen
                .iter()
                .any(|event| matches!(event, AgentEvent::Finished | AgentEvent::Failed { .. }))
            {
                return seen;
            }
            assert!(
                Instant::now() < deadline,
                "timed out waiting for {what}: {seen:?}"
            );
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    // ---------- probes ----------

    #[test]
    fn the_catalog_is_exactly_the_observer_surface() {
        let dir = temp_dir("catalog");
        let kernel = bare_kernel(&dir.join("kernel"));
        let entry = McpEntry::start(kernel.clone(), 0, TOKEN).unwrap();
        let session = handshake(entry.port());

        let (status, _, value) = rpc(
            entry.port(),
            Some(&session),
            json!({ "jsonrpc": "2.0", "id": 3, "method": "tools/list" }),
        );
        assert_eq!(status, 200, "{value}");
        let mut names: Vec<String> = value["result"]["tools"]
            .as_array()
            .expect("tools")
            .iter()
            .map(|tool| tool["name"].as_str().unwrap_or_default().to_string())
            .collect();
        names.sort();
        assert_eq!(
            names,
            vec![
                "kernel_approve",
                "kernel_audit",
                "kernel_cancel",
                "kernel_mailbox",
                "kernel_status",
                "kernel_wake"
            ]
        );
        // Nothing that needs a control session is offered.
        for tool in value["result"]["tools"].as_array().unwrap() {
            assert!(tool["inputSchema"].is_object(), "{tool}");
        }

        drop(entry);
        kernel.shutdown();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn every_tool_call_leaves_exactly_one_audit_line() {
        let dir = temp_dir("one-line");
        let kernel = bare_kernel(&dir.join("kernel"));
        let entry = McpEntry::start(kernel.clone(), 0, TOKEN).unwrap();
        let port = entry.port();
        let session = handshake(port);

        // allowed: a read-only query the entry audits itself
        let mut outcome = None;
        let lines = lines_of_one_call(&kernel, || {
            outcome = Some(call(port, &session, "kernel_status", json!({})));
        });
        let (is_error, payload) = outcome.unwrap();
        assert!(!is_error, "{payload}");
        assert_eq!(lines.len(), 1, "{lines:?}");
        assert_eq!(lines[0].op, "mcp_tool_call");
        assert_eq!(lines[0].kind, "observer");
        assert!(lines[0].allowed);
        assert_eq!(lines[0].reason, None);

        // refused: an operation that belongs to a control session
        let mut outcome = None;
        let lines = lines_of_one_call(&kernel, || {
            outcome = Some(call(
                port,
                &session,
                "kernel_dispatch",
                json!({ "task": "task_1" }),
            ));
        });
        let (is_error, payload) = outcome.unwrap();
        assert!(is_error, "{payload}");
        assert_eq!(lines.len(), 1, "{lines:?}");
        assert!(!lines[0].allowed);
        // The target names the tool and every id the client supplied, so the
        // line says what was attempted, not just which tool was named.
        assert_eq!(lines[0].target, "kernel_dispatch task_1");

        // failed: the entry never reached the kernel
        let mut outcome = None;
        let lines = lines_of_one_call(&kernel, || {
            outcome = Some(call(port, &session, "kernel_mailbox", json!({ "limit": 0 })));
        });
        let (is_error, payload) = outcome.unwrap();
        assert!(is_error, "{payload}");
        assert_eq!(lines.len(), 1, "{lines:?}");
        assert!(!lines[0].allowed);
        assert!(lines[0].reason.is_some());

        // refused by the kernel itself, which writes the line
        let mut outcome = None;
        let lines = lines_of_one_call(&kernel, || {
            outcome = Some(call(
                port,
                &session,
                "kernel_approve",
                json!({ "approval": "appr_missing", "verdict": "allow" }),
            ));
        });
        let (is_error, payload) = outcome.unwrap();
        assert!(is_error, "{payload}");
        assert_eq!(lines.len(), 1, "{lines:?}");
        assert_eq!(lines[0].op, "respond_approval");
        assert!(!lines[0].allowed);
        assert!(lines[0].reason.is_some());

        // refused by the kernel: a run that does not exist
        let mut outcome = None;
        let lines = lines_of_one_call(&kernel, || {
            outcome = Some(call(
                port,
                &session,
                "kernel_wake",
                json!({ "run": "run_missing" }),
            ));
        });
        let (is_error, payload) = outcome.unwrap();
        assert!(is_error, "{payload}");
        // The owner guard audits its own NotFound refusal, then the called
        // entry audits its refusal: two exact metadata lines, not one.
        assert_eq!(lines.len(), 2, "{lines:?}");
        assert_eq!(lines[0].op, "run_owner");
        assert_eq!(lines[0].target, "run_missing");
        assert_eq!(lines[0].kind, "observer");
        assert!(!lines[0].allowed);
        assert!(lines[0].reason.is_some());
        assert_eq!(lines[1].op, "wake_coordinator");
        assert!(!lines[1].allowed);

        // refused by the entry: a wake without a run never reaches the kernel
        let mut outcome = None;
        let lines = lines_of_one_call(&kernel, || {
            outcome = Some(call(port, &session, "kernel_wake", json!({})));
        });
        let (is_error, _) = outcome.unwrap();
        assert!(is_error);
        assert_eq!(lines.len(), 1, "{lines:?}");
        assert_eq!(lines[0].op, "mcp_tool_call");
        assert!(!lines[0].allowed);

        // allowed by the kernel itself: a delegated write is one line too —
        // the kernel entry point wrote it, so the entry must not add its own.
        let ctl = kernel.control_session();
        let run = kernel
            .create_run(&ctl, "probe", IdempotencyKey::new("run-mcp-one-line"))
            .unwrap();
        let mut outcome = None;
        let lines = lines_of_one_call(&kernel, || {
            outcome = Some(call(
                port,
                &session,
                "kernel_wake",
                json!({ "run": run.as_str(), "reason": "probe" }),
            ));
        });
        let (is_error, payload) = outcome.unwrap();
        assert!(!is_error, "{payload}");
        assert_eq!(lines.len(), 1, "{lines:?}");
        assert_eq!(lines[0].op, "wake_coordinator");
        assert_eq!(lines[0].kind, "observer");
        assert!(lines[0].allowed);

        // refused by the entry: a cancel without a target or with two targets
        // never reaches the kernel, and still writes its one line.
        for arguments in [json!({}), json!({ "run": run.as_str(), "dispatch": "disp_1" })] {
            let mut outcome = None;
            let lines = lines_of_one_call(&kernel, || {
                outcome = Some(call(port, &session, "kernel_cancel", arguments));
            });
            let (is_error, _) = outcome.unwrap();
            assert!(is_error);
            assert_eq!(lines.len(), 1, "{lines:?}");
            assert_eq!(lines[0].op, "mcp_tool_call");
            assert!(!lines[0].allowed);
        }

        // allowed by the kernel: explicit cancel of one run is one line too.
        let mut outcome = None;
        let lines = lines_of_one_call(&kernel, || {
            outcome = Some(call(
                port,
                &session,
                "kernel_cancel",
                json!({ "run": run.as_str() }),
            ));
        });
        let (is_error, payload) = outcome.unwrap();
        assert!(!is_error, "{payload}");
        assert_eq!(lines.len(), 1, "{lines:?}");
        assert_eq!(lines[0].op, "cancel_run");
        assert_eq!(lines[0].kind, "observer");
        assert!(lines[0].allowed);
        // No task or dispatch exists on this run, so cancel_run settles
        // Created -> Cancelled synchronously before it returns.
        assert_eq!(kernel.run(&run).unwrap().status, eb_kernel::RunStatus::Cancelled);

        // refused by the kernel: an unknown run is audited by cancel_run.
        let mut outcome = None;
        let lines = lines_of_one_call(&kernel, || {
            outcome = Some(call(
                port,
                &session,
                "kernel_cancel",
                json!({ "run": "run_missing" }),
            ));
        });
        let (is_error, _) = outcome.unwrap();
        assert!(is_error);
        assert_eq!(lines.len(), 2, "{lines:?}");
        assert_eq!(lines[0].op, "run_owner");
        assert_eq!(lines[0].target, "run_missing");
        assert!(!lines[0].allowed);
        assert_eq!(lines[1].op, "cancel_run");
        assert!(!lines[1].allowed);

        drop(entry);
        kernel.shutdown();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn identity_comes_from_the_kernel_not_from_the_client() {
        let dir = temp_dir("identity");
        let kernel = bare_kernel(&dir.join("kernel"));
        let entry = McpEntry::start(kernel.clone(), 0, TOKEN).unwrap();
        let port = entry.port();

        let first = handshake(port);
        let second = handshake(port);
        assert_ne!(first, second, "each client gets its own session id");

        let mut first_line = None;
        let lines = lines_of_one_call(&kernel, || {
            first_line = Some(call(port, &first, "kernel_status", json!({})));
        });
        assert_eq!(lines.len(), 1, "{lines:?}");
        let first_session = lines[0].session.clone();

        let mut second_line = None;
        let lines = lines_of_one_call(&kernel, || {
            second_line = Some(call(port, &second, "kernel_status", json!({})));
        });
        assert_eq!(lines.len(), 1, "{lines:?}");
        let second_session = lines[0].session.clone();

        assert!(first_line.unwrap().0 == false);
        assert!(second_line.unwrap().0 == false);
        assert_ne!(
            first_session, second_session,
            "two clients must not share a kernel session"
        );
        // The id a client holds is not a kernel session id, and the kernel
        // derived the role itself.
        assert_ne!(first_session, first);
        assert_ne!(second_session, second);
        for line in audit_since(&kernel, 0) {
            assert_eq!(line.kind, "observer", "{line:?}");
        }

        // A forged session id is refused, and the refusal is still audited —
        // on the entry's own session, not on either client's.
        let mut status = 0;
        let lines = lines_of_one_call(&kernel, || {
            let (code, _, _) = rpc(
                port,
                Some(&"f".repeat(32)),
                json!({
                    "jsonrpc": "2.0",
                    "id": 9,
                    "method": "tools/call",
                    "params": { "name": "kernel_approve", "arguments": { "approval": "appr_x", "verdict": "allow" } }
                }),
            );
            status = code;
        });
        assert_eq!(status, 400);
        assert_eq!(lines.len(), 1, "{lines:?}");
        assert!(!lines[0].allowed);
        assert_ne!(lines[0].session, first_session);
        assert_ne!(lines[0].session, second_session);

        drop(entry);
        kernel.shutdown();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn only_an_authenticated_post_reaches_a_tool() {
        let dir = temp_dir("transport");
        let kernel = bare_kernel(&dir.join("kernel"));
        let entry = McpEntry::start(kernel.clone(), 0, TOKEN).unwrap();
        let port = entry.port();
        let host = format!("127.0.0.1:{port}");
        let body = json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "tools/call",
            "params": { "name": "kernel_status", "arguments": {} }
        })
        .to_string();

        let request = |path: &str, host: &str, extra: &str, content_type: &str, body: &str| {
            format!(
                "POST {path} HTTP/1.1\r\nHost: {host}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n{extra}\r\n{body}",
                body.len()
            )
        };

        // wrong token
        let (status, _, _) = raw(
            port,
            &request(
                &format!("/t/{}/mcp", "a".repeat(32)),
                &host,
                "",
                "application/json",
                &body,
            ),
        );
        assert_eq!(status, 404);

        // the right token with a tail, a prefix of it, and a same-length token
        // that differs only in its last byte: the comparison spans a fixed
        // width over the whole secret, so none of them may match.
        for path in [
            format!("/t/{TOKEN}x/mcp"),
            format!("/t/{}/mcp", &TOKEN[..31]),
            format!("/t/{}z/mcp", &TOKEN[..31]),
        ] {
            let (status, _, _) = raw(port, &request(&path, &host, "", "application/json", &body));
            assert_eq!(status, 404, "{path}");
        }

        // GET (this entry has no SSE stream to offer)
        let (status, _, _) = raw(
            port,
            &format!("GET /t/{TOKEN}/mcp HTTP/1.1\r\nHost: {host}\r\nConnection: close\r\n\r\n"),
        );
        assert_eq!(status, 405);

        // a Host header that is not this endpoint (DNS rebinding)
        let (status, _, _) = raw(
            port,
            &request(
                &format!("/t/{TOKEN}/mcp"),
                "evil.example",
                "",
                "application/json",
                &body,
            ),
        );
        assert_eq!(status, 400);

        // a cross-origin browser request
        let (status, _, _) = raw(
            port,
            &request(
                &format!("/t/{TOKEN}/mcp"),
                &host,
                "Origin: http://evil.example\r\n",
                "application/json",
                &body,
            ),
        );
        assert_eq!(status, 403);

        let (status, _, _) = raw(
            port,
            &request(
                &format!("/t/{TOKEN}/mcp"),
                &host,
                "Sec-Fetch-Site: cross-site\r\n",
                "application/json",
                &body,
            ),
        );
        assert_eq!(status, 403);

        // not JSON
        let (status, _, _) = raw(
            port,
            &request(
                &format!("/t/{TOKEN}/mcp"),
                &host,
                "",
                "text/plain",
                &body,
            ),
        );
        assert_eq!(status, 415);

        // unparseable, batched, and oversized bodies
        let (status, _, parse_error) = raw(
            port,
            &request(&format!("/t/{TOKEN}/mcp"), &host, "", "application/json", "{"),
        );
        assert_eq!(status, 400);
        let value: Value = serde_json::from_str(&parse_error).expect("a JSON-RPC error body");
        assert_eq!(value["error"]["code"], -32700);

        let (status, _, batch_error) = raw(
            port,
            &request(
                &format!("/t/{TOKEN}/mcp"),
                &host,
                "",
                "application/json",
                "[{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"ping\"}]",
            ),
        );
        assert_eq!(status, 400);
        let value: Value = serde_json::from_str(&batch_error).expect("a JSON-RPC error body");
        assert_eq!(value["error"]["code"], -32600);

        let (status, _, _) = raw(
            port,
            &format!(
                "POST /t/{TOKEN}/mcp HTTP/1.1\r\nHost: {host}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{{",
                BODY_LIMIT + 1
            ),
        );
        assert_eq!(status, 413);

        // None of the above is a tool call, so none of them may write an audit
        // line: a probe of the token must not grow the durable log.
        assert!(
            audit_since(&kernel, 0).is_empty(),
            "{:?}",
            audit_since(&kernel, 0)
        );

        // An unauthenticated tool call *is* an attempt against the control
        // plane, and it is the one thing here that is audited.
        let (status, _, value) = rpc(port, None, serde_json::from_str(&body).unwrap());
        assert_eq!(status, 400, "{value}");
        let lines = audit_since(&kernel, 0);
        assert_eq!(lines.len(), 1, "{lines:?} response={value}");
        assert!(!lines[0].allowed);
        assert_eq!(lines[0].target, "kernel_status");

        drop(entry);
        kernel.shutdown();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_number_of_client_sessions_is_bounded() {
        let dir = temp_dir("sessions");
        let kernel = bare_kernel(&dir.join("kernel"));
        let entry = McpEntry::start(kernel.clone(), 0, TOKEN).unwrap();
        let port = entry.port();

        for _ in 0..MAX_SESSIONS {
            handshake(port);
        }
        let (status, _, value) = rpc(
            port,
            None,
            json!({
                "jsonrpc": "2.0",
                "id": 1,
                "method": "initialize",
                "params": { "protocolVersion": "2025-06-18", "capabilities": {} }
            }),
        );
        assert_eq!(status, 503, "{value}");
        assert!(value["error"]["message"]
            .as_str()
            .unwrap_or_default()
            .contains("too many MCP sessions"));

        drop(entry);
        kernel.shutdown();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn an_mcp_client_answers_a_live_host_approval_and_the_turn_settles() {
        let dir = temp_dir("approve");
        let workdir = dir.join("work");
        std::fs::create_dir_all(&workdir).unwrap();
        let target = workdir.join("a.txt");
        let source = Scripted::new(move |sink, prompter| {
            let decision = prompter.ask_scoped(
                PermissionRequest {
                    title: "Write /work/a.txt".into(),
                    options: vec![
                        PermissionOption {
                            id: "allow_once".into(),
                            label: "Allow".into(),
                            kind: "allow_once".into(),
                        },
                        PermissionOption {
                            id: "reject_once".into(),
                            label: "Reject".into(),
                            kind: "reject_once".into(),
                        },
                    ],
                },
                PermissionScope {
                    tool_class: Some("fs.write".into()),
                    path: Some(target.clone()),
                },
            );
            let _ = sink.send(AgentEvent::Delta {
                text: format!("{decision:?}"),
            });
            let _ = sink.send(AgentEvent::Finished);
        });
        let bridge = KernelBridge::open_in(
            &dir.join("kernel"),
            source,
            Arc::new(AgentRuntime::new()),
        )
        .unwrap();
        let entry = McpEntry::start(bridge.kernel().clone(), 0, TOKEN).unwrap();
        let port = entry.port();
        let session = handshake(port);

        let token = bridge.submit(TurnRequest {
            prompt: "hi".into(),
            workspace: Some(workdir.clone()),
            route: None,
            context: TurnContext::default(),
            legacy_plan: None,
            plan_item_id: None,
        });

        // The ask is a durable pending approval, and only the window can
        // normally answer it. Find it through the entry's own status tool.
        let deadline = Instant::now() + Duration::from_secs(10);
        let mut pending = None;
        while Instant::now() < deadline && pending.is_none() {
            let (is_error, payload) = call(port, &session, "kernel_status", json!({}));
            assert!(!is_error, "{payload}");
            let item = &payload["pending_approvals"]["items"][0];
            if let (Some(id), Some(dispatch)) = (item["id"].as_str(), item["dispatch"].as_str()) {
                pending = Some((id.to_string(), dispatch.to_string()));
            } else {
                std::thread::sleep(Duration::from_millis(20));
            }
        }
        let (approval, dispatch) = pending.expect("the ask must be a durable pending approval");

        // A stale version is refused by the kernel and audited like an
        // accepted answer.
        let mut outcome = None;
        let lines = lines_of_one_call(bridge.kernel(), || {
            outcome = Some(call(
                port,
                &session,
                "kernel_approve",
                json!({ "approval": approval, "verdict": "allow", "grant_version": 999 }),
            ));
        });
        let (is_error, payload) = outcome.unwrap();
        assert!(is_error, "{payload}");
        assert_eq!(lines.len(), 1, "{lines:?}");
        assert_eq!(lines[0].op, "respond_approval");
        assert!(!lines[0].allowed);

        // The allowed answer: the kernel writes the line, and the worker is
        // released with exactly what the kernel granted.
        let mut outcome = None;
        let lines = lines_of_one_call(bridge.kernel(), || {
            outcome = Some(call(
                port,
                &session,
                "kernel_approve",
                json!({ "approval": approval, "verdict": "allow" }),
            ));
        });
        let (is_error, payload) = outcome.unwrap();
        assert!(!is_error, "{payload}");
        assert_eq!(lines.len(), 1, "{lines:?}");
        assert_eq!(lines[0].op, "respond_approval");
        assert_eq!(lines[0].kind, "observer");
        assert!(lines[0].allowed);

        let events = wait_for(&bridge, token, "the turn to settle");
        assert!(
            events
                .iter()
                .any(|event| matches!(event, AgentEvent::Delta { text } if text.contains("allow_once"))),
            "the backend must receive the decision the kernel recorded: {events:?}"
        );
        assert!(
            matches!(events.last(), Some(AgentEvent::Finished)),
            "{events:?}"
        );

        // Answering the same record again is refused, and audited.
        let mut outcome = None;
        let lines = lines_of_one_call(bridge.kernel(), || {
            outcome = Some(call(
                port,
                &session,
                "kernel_approve",
                json!({ "approval": approval, "verdict": "deny" }),
            ));
        });
        let (is_error, _) = outcome.unwrap();
        assert!(is_error);
        assert_eq!(lines.len(), 1, "{lines:?}");
        assert!(!lines[0].allowed);

        // A wake on the same run is accepted and audited by the kernel. The
        // run id is reached the way a client would reach it: dispatch -> task
        // -> run, all through this entry.
        let (is_error, by_dispatch) = call(
            port,
            &session,
            "kernel_status",
            json!({ "dispatch": dispatch }),
        );
        assert!(!is_error, "{by_dispatch}");
        let task = by_dispatch["dispatch"]["task"]
            .as_str()
            .expect("a dispatch names its task")
            .to_string();
        let (is_error, by_task) = call(port, &session, "kernel_status", json!({ "task": task }));
        assert!(!is_error, "{by_task}");
        let run = by_task["task"]["run"]
            .as_str()
            .expect("a task names its run")
            .to_string();

        let mut outcome = None;
        let lines = lines_of_one_call(bridge.kernel(), || {
            outcome = Some(call(
                port,
                &session,
                "kernel_wake",
                json!({ "run": run, "reason": "mcp probe" }),
            ));
        });
        let (is_error, payload) = outcome.unwrap();
        assert!(!is_error, "{payload}");
        assert_eq!(lines.len(), 1, "{lines:?}");
        assert_eq!(lines[0].op, "wake_coordinator");
        assert!(lines[0].allowed);

        drop(entry);
        bridge.shutdown();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn kernel_cancel_reaches_cancel_dispatch_for_one_dispatch() {
        let dir = temp_dir("cancel-dispatch");
        let factory = Arc::new(eb_kernel::FakeFactory::new(eb_kernel::AgentCapabilities {
            resume_session: false,
            structured_events: true,
            workspace_constraint: true,
            permission_approval: true,
            cancel_confirm: true,
            exit_probe: true,
            max_concurrent: None,
            notes: vec![],
        }));
        factory.push_script(vec![eb_kernel::FakeStep::WaitThen {
            ms: 10_000,
            on_done: vec![eb_kernel::WorkerEvent::Exited { code: Some(0) }],
        }]);
        let kernel = Kernel::open(&dir.join("kernel"), vec![factory], KernelConfig::default()).unwrap();
        let entry = McpEntry::start(kernel.clone(), 0, TOKEN).unwrap();
        let port = entry.port();
        let session = handshake(port);

        let ctl = kernel.control_session();
        let run = kernel
            .create_run(&ctl, "cancel probe", IdempotencyKey::new("mcp-cancel-run"))
            .unwrap();
        let task = kernel
            .add_task(
                &ctl,
                &run,
                eb_kernel::TaskSpec {
                    prompt: "p".into(),
                    workdir: dir.clone(),
                    agent_factory: "fake".into(),
                    read_only: true,
                    requires_approval: false,
                    legacy_grant: None,
                    meta: Value::Null,
                },
                IdempotencyKey::new("mcp-cancel-task"),
            )
            .unwrap();
        let dispatch = kernel
            .dispatch(&ctl, &task, IdempotencyKey::new("mcp-cancel-dispatch"))
            .unwrap();

        // Cancellation is recorded synchronously as CancelRequested, but the
        // worker exit that settles it arrives asynchronously on the driver
        // thread. Subscribe before issuing it and wait for the durable
        // transition event instead of reading the status at an arbitrary
        // instant.
        let reader = kernel.subscribe();
        let cursor_before = kernel.latest_cursor().0;
        let mut outcome = None;
        let lines = lines_of_one_call(&kernel, || {
            outcome = Some(call(
                port,
                &session,
                "kernel_cancel",
                json!({ "dispatch": dispatch.as_str() }),
            ));
        });
        let (is_error, payload) = outcome.unwrap();
        assert!(!is_error, "{payload}");
        assert_eq!(lines.len(), 1, "{lines:?}");
        assert_eq!(lines[0].op, "cancel_dispatch");
        assert_eq!(lines[0].kind, "observer");
        assert!(lines[0].allowed);

        let deadline = Instant::now() + Duration::from_secs(5);
        let settled = loop {
            let remaining = deadline.saturating_duration_since(Instant::now());
            assert!(
                !remaining.is_zero(),
                "timed out waiting for dispatch {dispatch} to converge to Cancelled; events: {:?}",
                kernel
                    .events_since(EventCursor(cursor_before))
                    .into_iter()
                    .map(|persisted| persisted.event)
                    .collect::<Vec<_>>()
            );
            match reader.recv_timeout(remaining) {
                Ok(eb_kernel::LiveItem::Event(persisted)) => {
                    if let KernelEvent::DispatchTransition {
                        dispatch: settled_dispatch,
                        to: eb_kernel::DispatchStatus::Cancelled,
                        ..
                    } = &persisted.event
                    {
                        if settled_dispatch == &dispatch {
                            break persisted;
                        }
                    }
                }
                Ok(eb_kernel::LiveItem::Gap { dropped }) => {
                    // A lagging subscriber skips nothing durable: check the
                    // log from the cursor and keep waiting for the live event
                    // if the transition has not landed yet.
                    if let Some(settled) = kernel
                        .events_since(EventCursor(cursor_before))
                        .into_iter()
                        .find(|persisted| {
                            matches!(
                                &persisted.event,
                                KernelEvent::DispatchTransition {
                                    dispatch: settled_dispatch,
                                    to: eb_kernel::DispatchStatus::Cancelled,
                                    ..
                                } if settled_dispatch == &dispatch
                            )
                        })
                    {
                        break settled;
                    }
                    let _ = dropped;
                }
                Err(err) => panic!(
                    "waiting for dispatch {dispatch} Cancelled failed: {err}; output: {payload}"
                ),
            }
        };
        assert!(settled.next_cursor().0 > cursor_before);
        assert_eq!(
            kernel.get_dispatch(&dispatch).unwrap().status,
            eb_kernel::DispatchStatus::Cancelled
        );
        assert_ne!(
            kernel.run(&run).unwrap().status,
            eb_kernel::RunStatus::Cancelled,
            "cancelling one dispatch leaves the run itself alone"
        );

        drop(entry);
        drop(ctl);
        drop(kernel);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_malformed_tool_call_still_leaves_exactly_one_audit_line() {
        let dir = temp_dir("malformed");
        let kernel = bare_kernel(&dir.join("kernel"));
        let entry = McpEntry::start(kernel.clone(), 0, TOKEN).unwrap();
        let port = entry.port();
        let session = handshake(port);

        // The session a well-formed call lands on. Every malformed shape below
        // has to land on the same one: a shape the entry cannot run is not a
        // shape it may skip auditing.
        let mut audited_on = String::new();
        let lines = lines_of_one_call(&kernel, || {
            let (is_error, payload) = call(port, &session, "kernel_status", json!({}));
            assert!(!is_error, "{payload}");
        });
        assert_eq!(lines.len(), 1, "{lines:?}");
        audited_on = lines[0].session.clone();

        // (shape, message, error code, audited target)
        let shapes = [
            (
                "no params at all",
                json!({ "jsonrpc": "2.0", "id": 4, "method": "tools/call" }),
                -32602,
                "tools/call",
            ),
            (
                "params without a name",
                json!({ "jsonrpc": "2.0", "id": 4, "method": "tools/call", "params": {} }),
                -32602,
                "tools/call",
            ),
            (
                "a name that is not a string",
                json!({ "jsonrpc": "2.0", "id": 4, "method": "tools/call", "params": { "name": 42 } }),
                -32602,
                "tools/call",
            ),
            (
                "a null name",
                json!({ "jsonrpc": "2.0", "id": 4, "method": "tools/call", "params": { "name": null } }),
                -32602,
                "tools/call",
            ),
            (
                "params that are not an object",
                json!({ "jsonrpc": "2.0", "id": 4, "method": "tools/call", "params": 42 }),
                -32602,
                "tools/call",
            ),
            (
                "an id that is neither a string nor a number",
                json!({
                    "jsonrpc": "2.0",
                    "id": { "forged": true },
                    "method": "tools/call",
                    "params": { "name": "kernel_status", "arguments": {} }
                }),
                -32600,
                "kernel_status",
            ),
            (
                "no jsonrpc version",
                json!({
                    "id": 4,
                    "method": "tools/call",
                    "params": { "name": "kernel_status", "arguments": {} }
                }),
                -32600,
                "kernel_status",
            ),
        ];

        for (label, message, code, target) in shapes {
            let mut status = 0;
            let mut response = Value::Null;
            let lines = lines_of_one_call(&kernel, || {
                let (code_status, _, value) = rpc(port, Some(&session), message.clone());
                status = code_status;
                response = value;
            });
            assert_eq!(status, 400, "{label}: {response}");
            assert_eq!(response["error"]["code"], code, "{label}: {response}");
            assert_eq!(lines.len(), 1, "{label}: {lines:?}");
            assert_eq!(lines[0].op, "mcp_tool_call", "{label}: {lines:?}");
            assert_eq!(lines[0].kind, "observer", "{label}: {lines:?}");
            assert_eq!(lines[0].target, target, "{label}: {lines:?}");
            assert!(!lines[0].allowed, "{label}: {lines:?}");
            assert!(lines[0].reason.is_some(), "{label}: {lines:?}");
            assert_eq!(lines[0].session, audited_on, "{label}: {lines:?}");
        }

        // A notification is a `tools/call` too: there is no id to answer on, but
        // the attempt is still exactly one line.
        let mut status = 0;
        let lines = lines_of_one_call(&kernel, || {
            let (code, _, _) = rpc(
                port,
                Some(&session),
                json!({
                    "jsonrpc": "2.0",
                    "method": "tools/call",
                    "params": { "name": "kernel_status", "arguments": {} }
                }),
            );
            status = code;
        });
        assert_eq!(status, 202);
        assert_eq!(lines.len(), 1, "{lines:?}");
        assert!(!lines[0].allowed);
        assert_eq!(lines[0].target, "kernel_status");
        assert_eq!(lines[0].session, audited_on);

        // With no session at all the malformed call is recorded on the entry's
        // own observer session — never on a client's, and never not at all.
        let mut status = 0;
        let lines = lines_of_one_call(&kernel, || {
            let (code, _, _) = rpc(
                port,
                None,
                json!({ "jsonrpc": "2.0", "id": 5, "method": "tools/call", "params": {} }),
            );
            status = code;
        });
        assert_eq!(status, 400);
        assert_eq!(lines.len(), 1, "{lines:?}");
        assert!(!lines[0].allowed);
        assert_ne!(lines[0].session, audited_on);

        drop(entry);
        kernel.shutdown();
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A peer that drips one byte at a time and never finishes a request. It
    /// reports once it is connected, then with how long it survived before the
    /// server hung up on it.
    fn slow_peer(port: u16) -> (mpsc::Receiver<()>, mpsc::Receiver<Duration>) {
        let (connected_tx, connected_rx) = mpsc::channel();
        let (dropped_tx, dropped_rx) = mpsc::channel();
        thread::spawn(move || {
            let mut stream = TcpStream::connect(("127.0.0.1", port)).expect("connect");
            stream
                .set_write_timeout(Some(Duration::from_secs(1)))
                .unwrap();
            let started = Instant::now();
            let _ = connected_tx.send(());
            loop {
                match stream.write_all(b"P") {
                    Ok(()) => {}
                    // A write that merely stalled proves nothing; keep going.
                    Err(error)
                        if error.kind() == std::io::ErrorKind::WouldBlock
                            || error.kind() == std::io::ErrorKind::TimedOut => {}
                    Err(_) => break,
                }
                // Far inside READ_TIMEOUT: no single read gives this peer away,
                // which is exactly why a per-read timeout is not a deadline.
                thread::sleep(Duration::from_millis(100));
            }
            let _ = dropped_tx.send(started.elapsed());
        });
        (connected_rx, dropped_rx)
    }

    #[test]
    fn a_slow_unauthenticated_connection_cannot_hold_a_slot_forever() {
        // The probe runs on the production constants: an injectable deadline
        // would let it pass against a deadline nothing enforces.
        assert_eq!(AUTH_DEADLINE, Duration::from_secs(30));
        assert_eq!(PROBATION_DEADLINE, Duration::from_secs(2));
        assert!(MAX_UNAUTHENTICATED < MAX_CONNECTIONS);

        let dir = temp_dir("slowloris");
        let kernel = bare_kernel(&dir.join("kernel"));
        let entry = McpEntry::start(kernel.clone(), 0, TOKEN).unwrap();
        let port = entry.port();
        let session = handshake(port);
        let before = kernel.latest_cursor().0;

        // Fill the unauthenticated pool with peers that never finish a request.
        let mut pool = Vec::new();
        for _ in 0..MAX_UNAUTHENTICATED {
            let (connected, dropped) = slow_peer(port);
            connected
                .recv_timeout(Duration::from_secs(30))
                .expect("the slow peer connected");
            pool.push(dropped);
        }

        // A client that holds the token is still served with every
        // unauthenticated slot occupied. Its answer also proves the accept loop
        // has taken every peer above: the accept queue is first in, first out,
        // so a connection that arrived after them cannot be answered before
        // they are accepted. That is what makes the probation below exact,
        // without a sleep that only guesses at it.
        let (is_error, payload) = call(port, &session, "kernel_status", json!({}));
        assert!(
            !is_error,
            "an authenticated client must not be crowded out: {payload}"
        );

        // One more slow peer is admitted on probation and let go quickly, so the
        // pool cannot be refilled as fast as it drains.
        let (connected, probation) = slow_peer(port);
        connected
            .recv_timeout(Duration::from_secs(30))
            .expect("the slow peer connected");
        let survived = probation
            .recv_timeout(Duration::from_secs(60))
            .expect("a peer admitted on probation must be dropped");
        assert!(
            survived < AUTH_DEADLINE,
            "probation must end well inside the pool deadline: {survived:?}"
        );

        // The pool peers get the long deadline — and then they are dropped too.
        // The wait is far wider than the deadline on purpose: a loaded machine
        // can leave the drop late, and the margin must not turn that into a
        // failure of a deadline that was enforced correctly.
        for dropped in pool {
            let survived = dropped
                .recv_timeout(Duration::from_secs(120))
                .expect("a slow peer must be dropped when its deadline runs out");
            assert!(
                survived >= AUTH_DEADLINE - PROBATION_DEADLINE,
                "a pool peer must have had the long deadline: {survived:?}"
            );
        }

        // None of them ever became a request, so none of them is a tool call.
        let lines = audit_since(&kernel, before);
        assert_eq!(
            lines.len(),
            1,
            "only the authenticated call may be audited: {lines:?}"
        );
        assert!(lines[0].allowed);

        drop(entry);
        kernel.shutdown();
        let _ = std::fs::remove_dir_all(&dir);
    }
}
