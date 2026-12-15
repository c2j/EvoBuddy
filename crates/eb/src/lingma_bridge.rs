//! ACP-over-stdio bridge to a running Lingma IDE agent.
//!
//! The Lingma IDE 0.11's `aicoding-agent` extension speaks ACP-shaped
//! JSON-RPC to the `Lingma` (Cosy) process over a loopback WebSocket. Each
//! WebSocket text frame carries an LSP-style `Content-Length: N\r\n\r\n{json}`
//! payload. The endpoint is published in
//! `<userData>/SharedClientCache/.info.json` as `websocketPort`.
//!
//! This bridge exposes that channel to EvoBuddy as newline-delimited ACP over
//! stdio, which is what `eb-plugin-acp-agent` launches. Two quirks of the
//! backend are handled here:
//!
//! - `initialize` on the shared WebSocket is the language client's LSP
//!   initialize, not ACP's; the bridge answers ACP `initialize` itself and
//!   forwards the `session/*` methods to the backend.
//! - `session/prompt` needs `_meta["ai-coding/request-id"]`; the bridge fills
//!   it in when the ACP client did not. Server-to-client requests that belong
//!   to the IDE UI (`chat/*`, `snapshot/*`, `extension/register`) are answered
//!   locally with `null`; forwarded server requests get high proxy ids so
//!   they cannot collide with the client's own sequence.
//!
//! Discovery is stat-only: no Lingma process is spawned and nothing is
//! installed. The IDE must already be running and signed in.

use std::collections::HashMap;
use std::io::{BufRead, Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc;
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde::Deserialize;
use serde_json::{json, Value};

const REQUEST_ID_KEY: &str = "ai-coding/request-id";
const SHELL_TYPE_KEY: &str = "ai-coding/shell-type";
const PROXY_ID_BASE: u64 = 9_000_000;
const MAX_FRAME_BYTES: usize = 64 * 1024 * 1024;

#[derive(Default, Debug)]
struct Options {
    work_dir: Option<PathBuf>,
    port: Option<u16>,
}

impl Options {
    fn parse(args: &[String]) -> Result<Self, String> {
        let mut options = Options::default();
        let mut index = 0;
        while index < args.len() {
            match args[index].as_str() {
                "--work-dir" => {
                    index += 1;
                    let value = args.get(index).ok_or("--work-dir needs a path")?;
                    options.work_dir = Some(PathBuf::from(value));
                }
                "--port" => {
                    index += 1;
                    let value = args.get(index).ok_or("--port needs a number")?;
                    let port = value
                        .parse::<u16>()
                        .map_err(|_| format!("invalid port '{value}'"))?;
                    options.port = Some(port);
                }
                other => return Err(format!("unknown argument '{other}'")),
            }
            index += 1;
        }
        Ok(options)
    }
}

#[derive(Debug, Deserialize)]
struct LingmaInfo {
    #[serde(rename = "websocketPort")]
    websocket_port: Option<u16>,
}

/// Entry point for `evobuddy lingma-bridge`. Returns the process exit code.
pub fn run(args: &[String]) -> i32 {
    let options = match Options::parse(args) {
        Ok(options) => options,
        Err(error) => {
            eprintln!("lingma-bridge: {error}");
            return 2;
        }
    };
    let (stream, initial) = match connect(&options) {
        Ok(connection) => connection,
        Err(error) => {
            eprintln!("lingma-bridge: {error}");
            return 1;
        }
    };
    match serve(stream, initial) {
        Ok(()) => 0,
        Err(error) => {
            eprintln!("lingma-bridge: {error}");
            1
        }
    }
}

fn home() -> PathBuf {
    std::env::var_os("HOME")
        .or_else(|| std::env::var_os("USERPROFILE"))
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("."))
}

fn candidate_data_dirs(work_dir: &Option<PathBuf>) -> Vec<PathBuf> {
    let mut dirs = Vec::new();
    if let Some(dir) = work_dir {
        dirs.push(dir.clone());
    }
    #[cfg(target_os = "linux")]
    {
        let base = std::env::var_os("XDG_CONFIG_HOME")
            .map(PathBuf::from)
            .unwrap_or_else(|| home().join(".config"));
        dirs.push(base.join("Lingma"));
        dirs.push(base.join("lingma"));
        dirs.push(home().join(".lingma"));
    }
    #[cfg(target_os = "macos")]
    {
        dirs.push(home().join("Library/Application Support/Lingma"));
        dirs.push(home().join("Library/Application Support/lingma"));
    }
    #[cfg(target_os = "windows")]
    {
        if let Some(appdata) = std::env::var_os("APPDATA") {
            dirs.push(PathBuf::from(appdata).join("Lingma"));
        }
    }
    dirs
}

/// The extension's `getCosyDataPath()` is `<ideDataPath>/SharedClientCache`;
/// accept that directory or its parent.
fn info_file_in(dir: &Path) -> Option<PathBuf> {
    let direct = dir.join(".info.json");
    if direct.is_file() {
        return Some(direct);
    }
    let nested = dir.join("SharedClientCache").join(".info.json");
    nested.is_file().then_some(nested)
}

fn connect(options: &Options) -> Result<(TcpStream, Vec<u8>), String> {
    if let Some(port) = options.port {
        return ws_connect(port).map_err(|error| format!("Lingma agent port {port}: {error}"));
    }
    let dirs = candidate_data_dirs(&options.work_dir);
    let mut attempts = Vec::new();
    let mut tried = Vec::new();
    for dir in &dirs {
        if tried.contains(dir) {
            continue;
        }
        tried.push(dir.clone());
        let Some(path) = info_file_in(dir) else {
            continue;
        };
        let text = match std::fs::read_to_string(&path) {
            Ok(text) => text,
            Err(error) => {
                attempts.push(format!("{}: {error}", path.display()));
                continue;
            }
        };
        let info: LingmaInfo = match serde_json::from_str(&text) {
            Ok(info) => info,
            Err(error) => {
                attempts.push(format!("{}: {error}", path.display()));
                continue;
            }
        };
        let Some(port) = info.websocket_port.filter(|port| *port > 0) else {
            attempts.push(format!("{}: no websocketPort", path.display()));
            continue;
        };
        match ws_connect(port) {
            Ok((stream, initial)) => return Ok((stream, initial)),
            Err(error) => attempts.push(format!("{} (port {port}): {error}", path.display())),
        }
    }
    let looked = tried
        .iter()
        .map(|path| path.display().to_string())
        .collect::<Vec<_>>()
        .join(", ");
    let detail = if attempts.is_empty() {
        String::new()
    } else {
        format!("; tried: {}", attempts.join(" | "))
    };
    Err(format!(
        "no running Lingma agent found — start the Lingma IDE first (looked under {looked}){detail}"
    ))
}

fn ws_connect(port: u16) -> Result<(TcpStream, Vec<u8>), String> {
    let address = SocketAddr::from(([127, 0, 0, 1], port));
    let mut stream = TcpStream::connect_timeout(&address, Duration::from_secs(2))
        .map_err(|error| format!("cannot connect: {error}"))?;
    stream
        .set_read_timeout(Some(Duration::from_secs(5)))
        .map_err(|error| error.to_string())?;
    stream
        .set_write_timeout(Some(Duration::from_secs(5)))
        .map_err(|error| error.to_string())?;

    let key = base64_encode(&random_bytes(16));
    let request = format!(
        "GET / HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Key: {key}\r\nSec-WebSocket-Version: 13\r\n\r\n"
    );
    stream
        .write_all(request.as_bytes())
        .and_then(|_| stream.flush())
        .map_err(|error| format!("handshake write failed: {error}"))?;

    let mut buffer = Vec::new();
    let mut chunk = [0u8; 1024];
    loop {
        if let Some(position) = find_subslice(&buffer, b"\r\n\r\n") {
            let head = String::from_utf8_lossy(&buffer[..position]).to_string();
            let status = head.lines().next().unwrap_or("");
            if !status.contains(" 101 ") {
                return Err(format!("handshake rejected: {status}"));
            }
            let leftover = buffer[position + 4..].to_vec();
            stream
                .set_read_timeout(None)
                .map_err(|error| error.to_string())?;
            return Ok((stream, leftover));
        }
        if buffer.len() > 16 * 1024 {
            return Err("handshake header too large".to_string());
        }
        let read = stream
            .read(&mut chunk)
            .map_err(|error| format!("handshake read failed: {error}"))?;
        if read == 0 {
            return Err("connection closed during handshake".to_string());
        }
        buffer.extend_from_slice(&chunk[..read]);
    }
}

fn serve(stream: TcpStream, initial: Vec<u8>) -> Result<(), String> {
    let writer_stream = stream.try_clone().map_err(|error| error.to_string())?;
    let writer = Arc::new(Mutex::new(writer_stream));
    let out = Arc::new(Mutex::new(std::io::stdout()));
    let proxy_ids = Arc::new(Mutex::new((PROXY_ID_BASE, HashMap::<u64, Value>::new())));
    let waiters: Arc<Mutex<HashMap<u64, mpsc::Sender<Value>>>> =
        Arc::new(Mutex::new(HashMap::new()));
    let next_internal_id = Arc::new(AtomicU64::new(8_000_000));

    let reader_writer = writer.clone();
    let reader_out = out.clone();
    let reader_proxy = proxy_ids.clone();
    let reader_waiters = waiters.clone();
    std::thread::Builder::new()
        .name("lingma-bridge-read".to_string())
        .spawn(move || {
            if let Err(error) = read_backend(
                stream,
                initial,
                reader_writer.clone(),
                reader_out,
                reader_proxy,
                reader_waiters,
            ) {
                eprintln!("lingma-bridge: backend closed: {error}");
                std::process::exit(1);
            }
            std::process::exit(0);
        })
        .map_err(|error| error.to_string())?;

    let stdin = std::io::stdin();
    let mut line = String::new();
    let mut request_ids: HashMap<String, String> = HashMap::new();
    let mut backend_workspace: Option<String> = None;
    loop {
        line.clear();
        let read = stdin
            .lock()
            .read_line(&mut line)
            .map_err(|error| error.to_string())?;
        if read == 0 {
            return Ok(());
        }
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let mut value: Value = match serde_json::from_str(trimmed) {
            Ok(value) => value,
            Err(error) => {
                eprintln!("lingma-bridge: ignoring invalid JSON from client: {error}");
                continue;
            }
        };

        if value.get("method").and_then(Value::as_str) == Some("initialize")
            && value.get("id").is_some()
        {
            let response = json!({
                "jsonrpc": "2.0",
                "id": value["id"].clone(),
                "result": acp_initialize_result(),
            });
            emit(&out, &response)?;
            continue;
        }

        let has_method = value.get("method").and_then(Value::as_str).is_some();
        let has_id = value.get("id").is_some();
        if !has_method && has_id {
            if let Some(proxy_id) = value.get("id").and_then(Value::as_u64) {
                let original = proxy_ids.lock().unwrap().1.remove(&proxy_id);
                if let Some(original) = original {
                    value["id"] = original;
                }
            }
            send_to_backend(&writer, &value)?;
            continue;
        }

        if let Some(method) = value.get("method").and_then(Value::as_str).map(str::to_string) {
            match method.as_str() {
                "session/new" => {
                    let cwd = value
                        .pointer("/params/cwd")
                        .and_then(Value::as_str)
                        .filter(|cwd| !cwd.is_empty())
                        .map(str::to_string);
                    if let Some(cwd) = cwd {
                        if backend_workspace.as_deref() != Some(cwd.as_str()) {
                            if let Err(error) = ensure_backend_workspace(
                                &writer,
                                &waiters,
                                &next_internal_id,
                                &cwd,
                            ) {
                                let id = value.get("id").cloned().unwrap_or(Value::Null);
                                let response = json!({
                                    "jsonrpc": "2.0",
                                    "id": id,
                                    "error": { "code": -32603, "message": error },
                                });
                                emit(&out, &response)?;
                                continue;
                            }
                            backend_workspace = Some(cwd);
                        }
                    }
                }
                "session/prompt" => {
                    let rpc_id = value.get("id").cloned().unwrap_or(Value::Null);
                    let request_id = format!("evobuddy-{}-{}", std::process::id(), rpc_id);
                    if let Some(params) = value.get_mut("params").and_then(Value::as_object_mut) {
                        let meta = params.entry("_meta").or_insert_with(|| json!({}));
                        if !meta.is_object() {
                            *meta = json!({});
                        }
                        let meta = meta.as_object_mut().unwrap();
                        let needs_request_id = meta
                            .get(REQUEST_ID_KEY)
                            .and_then(Value::as_str)
                            .map_or(true, str::is_empty);
                        if needs_request_id {
                            meta.insert(REQUEST_ID_KEY.to_string(), Value::String(request_id));
                        }
                        meta.entry(SHELL_TYPE_KEY.to_string())
                            .or_insert_with(|| Value::String(String::new()));
                        let actual_request_id = meta
                            .get(REQUEST_ID_KEY)
                            .and_then(Value::as_str)
                            .map(str::to_string);
                        if let (Some(session_id), Some(actual)) = (
                            params.get("sessionId").and_then(Value::as_str).map(str::to_string),
                            actual_request_id,
                        ) {
                            request_ids.insert(session_id, actual);
                        }
                    }
                }
                "session/cancel" => {
                    let session_id = value
                        .pointer("/params/sessionId")
                        .and_then(Value::as_str)
                        .map(str::to_string);
                    if let Some(params) = value.get_mut("params").and_then(Value::as_object_mut) {
                        let meta = params.entry("_meta").or_insert_with(|| json!({}));
                        if !meta.is_object() {
                            *meta = json!({});
                        }
                        let meta = meta.as_object_mut().unwrap();
                        let has_request_id = meta
                            .get(REQUEST_ID_KEY)
                            .and_then(Value::as_str)
                            .is_some_and(|value| !value.is_empty());
                        if !has_request_id {
                            if let Some(request_id) =
                                session_id.as_ref().and_then(|id| request_ids.get(id))
                            {
                                meta.insert(
                                    REQUEST_ID_KEY.to_string(),
                                    Value::String(request_id.clone()),
                                );
                            }
                        }
                    }
                }
                _ => {}
            }
        }

        send_to_backend(&writer, &value)?;
    }
}

fn acp_initialize_result() -> Value {
    json!({
        "protocolVersion": 1,
        "agentCapabilities": {
            "loadSession": false,
            "promptCapabilities": {
                "image": false,
                "embeddedContext": false,
            },
        },
        "agentInfo": {
            "name": "lingma-agent",
            "title": "通义灵码 (Lingma)",
            "version": env!("CARGO_PKG_VERSION"),
        },
        "authMethods": [],
    })
}

fn backend_initialize_params(cwd: &str) -> Value {
    let name = Path::new(cwd)
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("workspace");
    json!({
        "processId": std::process::id(),
        "clientInfo": {
            "name": "evobuddy",
            "version": env!("CARGO_PKG_VERSION"),
        },
        "rootUri": Value::Null,
        "capabilities": {},
        "workspaceFolders": [{ "uri": cwd, "name": name }],
        "initializationOptions": Value::Null,
        "ideSeries": "Lingma IDE",
        "idePlatform": "Lingma IDE",
        "ideVersion": "0.11.4",
        "pluginVersion": "1.0.0",
        "pluginPublisher": "Lingma",
        "pluginName": "Lingma",
        "appRoot": "",
        "allowStatistics": false,
        "preferredLanguage": "en",
        "isEnableAutoMemory": false,
    })
}

fn ensure_backend_workspace(
    writer: &Arc<Mutex<TcpStream>>,
    waiters: &Arc<Mutex<HashMap<u64, mpsc::Sender<Value>>>>,
    next_internal_id: &AtomicU64,
    cwd: &str,
) -> Result<(), String> {
    let id = next_internal_id.fetch_add(1, Ordering::Relaxed);
    let (sender, receiver) = mpsc::channel();
    waiters.lock().unwrap().insert(id, sender);
    let request = json!({
        "jsonrpc": "2.0",
        "id": id,
        "method": "initialize",
        "params": backend_initialize_params(cwd),
    });
    if let Err(error) = send_to_backend(writer, &request) {
        waiters.lock().unwrap().remove(&id);
        return Err(error);
    }
    let response = match receiver.recv_timeout(Duration::from_secs(5)) {
        Ok(response) => response,
        Err(_) => {
            waiters.lock().unwrap().remove(&id);
            return Err("Lingma initialize timed out".to_string());
        }
    };
    if let Some(error) = response.get("error") {
        return Err(format!("Lingma initialize failed: {error}"));
    }
    Ok(())
}

fn read_backend(
    mut stream: TcpStream,
    initial: Vec<u8>,
    writer: Arc<Mutex<TcpStream>>,
    out: Arc<Mutex<std::io::Stdout>>,
    proxy_ids: Arc<Mutex<(u64, HashMap<u64, Value>)>>,
    waiters: Arc<Mutex<HashMap<u64, mpsc::Sender<Value>>>>,
) -> Result<(), String> {
    let mut raw = initial;
    let mut decoder = LspDecoder::new();
    let mut fragment: Vec<u8> = Vec::new();
    let mut fragment_opcode: Option<u8> = None;
    let mut chunk = [0u8; 8192];

    loop {
        while let Some(frame) = parse_ws_frame(&mut raw)? {
            match frame.opcode {
                0x0 => {
                    if fragment_opcode.is_none() {
                        return Err("unexpected continuation frame".to_string());
                    }
                    fragment.extend_from_slice(&frame.payload);
                    if frame.fin {
                        let opcode = fragment_opcode.take().unwrap_or(0x1);
                        let message = std::mem::take(&mut fragment);
                        if opcode == 0x1 || opcode == 0x2 {
                            handle_backend_message(
                                &message,
                                &mut decoder,
                                &writer,
                                &out,
                                &proxy_ids,
                                &waiters,
                            )?;
                        }
                    }
                }
                0x1 | 0x2 => {
                    if frame.fin {
                        handle_backend_message(
                            &frame.payload,
                            &mut decoder,
                            &writer,
                            &out,
                            &proxy_ids,
                            &waiters,
                        )?;
                    } else {
                        fragment_opcode = Some(frame.opcode);
                        fragment.clear();
                        fragment.extend_from_slice(&frame.payload);
                    }
                }
                0x8 => return Err("backend sent close".to_string()),
                0x9 => {
                    send_ws_frame(&mut *writer.lock().unwrap(), 0xA, &frame.payload)
                        .map_err(|error| format!("pong failed: {error}"))?;
                }
                0xA => {}
                _ => {}
            }
        }
        let read = stream
            .read(&mut chunk)
            .map_err(|error| format!("read failed: {error}"))?;
        if read == 0 {
            return Err("EOF".to_string());
        }
        raw.extend_from_slice(&chunk[..read]);
    }
}

fn handle_backend_message(
    message: &[u8],
    decoder: &mut LspDecoder,
    writer: &Arc<Mutex<TcpStream>>,
    out: &Arc<Mutex<std::io::Stdout>>,
    proxy_ids: &Arc<Mutex<(u64, HashMap<u64, Value>)>>,
    waiters: &Arc<Mutex<HashMap<u64, mpsc::Sender<Value>>>>,
) -> Result<(), String> {
    decoder.push(message);
    while let Some(value) = decoder.next_message()? {
        if value.get("method").is_none() {
            if let Some(id) = value.get("id").and_then(Value::as_u64) {
                let waiter = waiters.lock().unwrap().remove(&id);
                if let Some(waiter) = waiter {
                    let _ = waiter.send(value);
                    continue;
                }
            }
        }
        let method = value.get("method").and_then(Value::as_str);
        if let Some(method) = method {
            if is_local_backend_request(method) {
                if let Some(id) = value.get("id").cloned() {
                    let reply = json!({ "jsonrpc": "2.0", "id": id, "result": null });
                    send_to_backend(writer, &reply)?;
                }
                continue;
            }
            if value.get("id").is_some() {
                let mut state = proxy_ids.lock().unwrap();
                let proxy_id = state.0;
                state.0 += 1;
                let original = value["id"].clone();
                state.1.insert(proxy_id, original);
                let mut forwarded = value.clone();
                forwarded["id"] = json!(proxy_id);
                emit(out, &forwarded)?;
                continue;
            }
        }
        emit(out, &value)?;
    }
    Ok(())
}

fn is_local_backend_request(method: &str) -> bool {
    method.starts_with("chat/") || method.starts_with("snapshot/") || method == "extension/register"
}

fn send_to_backend(writer: &Arc<Mutex<TcpStream>>, value: &Value) -> Result<(), String> {
    let body = encode_lsp_message(value);
    let mut stream = writer.lock().unwrap();
    send_ws_frame(&mut stream, 0x1, &body).map_err(|error| format!("backend write failed: {error}"))
}

fn emit(out: &Arc<Mutex<std::io::Stdout>>, value: &Value) -> Result<(), String> {
    let line = serde_json::to_string(value).map_err(|error| error.to_string())?;
    let mut handle = out.lock().unwrap();
    writeln!(handle, "{line}")
        .and_then(|_| handle.flush())
        .map_err(|error| error.to_string())
}

fn encode_lsp_message(value: &Value) -> Vec<u8> {
    let body = serde_json::to_vec(value).unwrap_or_default();
    let mut framed = format!("Content-Length: {}\r\n\r\n", body.len()).into_bytes();
    framed.extend_from_slice(&body);
    framed
}

/// Incremental parser for `Content-Length`-framed JSON messages carried inside
/// WebSocket text frames.
struct LspDecoder {
    buf: Vec<u8>,
}

impl LspDecoder {
    fn new() -> Self {
        Self { buf: Vec::new() }
    }

    fn push(&mut self, bytes: &[u8]) {
        self.buf.extend_from_slice(bytes);
    }

    fn next_message(&mut self) -> Result<Option<Value>, String> {
        let Some(position) = find_subslice(&self.buf, b"\r\n\r\n") else {
            if self.buf.len() > 64 * 1024 {
                return Err("Content-Length header too large".to_string());
            }
            return Ok(None);
        };
        let header = String::from_utf8_lossy(&self.buf[..position]).to_string();
        let mut length = None;
        for line in header.split("\r\n") {
            if let Some((name, value)) = line.split_once(':') {
                if name.trim().eq_ignore_ascii_case("content-length") {
                    length = value.trim().parse::<usize>().ok();
                }
            }
        }
        let Some(length) = length else {
            return Err(format!("missing Content-Length header: {header}"));
        };
        if length > MAX_FRAME_BYTES {
            return Err("Content-Length too large".to_string());
        }
        let body_start = position + 4;
        if self.buf.len() < body_start + length {
            return Ok(None);
        }
        let body = self.buf[body_start..body_start + length].to_vec();
        self.buf.drain(..body_start + length);
        let value = serde_json::from_slice(&body)
            .map_err(|error| format!("invalid JSON from Lingma agent: {error}"))?;
        Ok(Some(value))
    }
}

struct WsFrame {
    fin: bool,
    opcode: u8,
    payload: Vec<u8>,
}

fn parse_ws_frame(buffer: &mut Vec<u8>) -> Result<Option<WsFrame>, String> {
    if buffer.len() < 2 {
        return Ok(None);
    }
    let first = buffer[0];
    let second = buffer[1];
    let fin = first & 0x80 != 0;
    let opcode = first & 0x0f;
    let masked = second & 0x80 != 0;
    let mut length = (second & 0x7f) as usize;
    let mut offset = 2;
    if length == 126 {
        if buffer.len() < 4 {
            return Ok(None);
        }
        length = u16::from_be_bytes([buffer[2], buffer[3]]) as usize;
        offset = 4;
    } else if length == 127 {
        if buffer.len() < 10 {
            return Ok(None);
        }
        let mut bytes = [0u8; 8];
        bytes.copy_from_slice(&buffer[2..10]);
        let value = u64::from_be_bytes(bytes);
        if value > MAX_FRAME_BYTES as u64 {
            return Err("WebSocket frame too large".to_string());
        }
        length = value as usize;
        offset = 10;
    }
    if length > MAX_FRAME_BYTES {
        return Err("WebSocket frame too large".to_string());
    }
    let mask = if masked {
        if buffer.len() < offset + 4 {
            return Ok(None);
        }
        let mask = [
            buffer[offset],
            buffer[offset + 1],
            buffer[offset + 2],
            buffer[offset + 3],
        ];
        offset += 4;
        Some(mask)
    } else {
        None
    };
    if buffer.len() < offset + length {
        return Ok(None);
    }
    let mut payload = buffer[offset..offset + length].to_vec();
    if let Some(mask) = mask {
        for (index, byte) in payload.iter_mut().enumerate() {
            *byte ^= mask[index % 4];
        }
    }
    buffer.drain(..offset + length);
    Ok(Some(WsFrame {
        fin,
        opcode,
        payload,
    }))
}

fn send_ws_frame(stream: &mut TcpStream, opcode: u8, payload: &[u8]) -> std::io::Result<()> {
    let mut frame = Vec::with_capacity(payload.len() + 14);
    frame.push(0x80 | (opcode & 0x0f));
    let length = payload.len();
    if length < 126 {
        frame.push(0x80 | length as u8);
    } else if length <= 0xffff {
        frame.push(0x80 | 126);
        frame.extend_from_slice(&(length as u16).to_be_bytes());
    } else {
        frame.push(0x80 | 127);
        frame.extend_from_slice(&(length as u64).to_be_bytes());
    }
    let mask = random_bytes(4);
    frame.extend_from_slice(&mask);
    for (index, byte) in payload.iter().enumerate() {
        frame.push(byte ^ mask[index % 4]);
    }
    stream.write_all(&frame)?;
    stream.flush()
}

fn find_subslice(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    if needle.is_empty() || haystack.len() < needle.len() {
        return None;
    }
    haystack
        .windows(needle.len())
        .position(|window| window == needle)
}

fn base64_encode(data: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity((data.len() + 2) / 3 * 4);
    for chunk in data.chunks(3) {
        let b0 = chunk[0] as u32;
        let b1 = chunk.get(1).copied().unwrap_or(0) as u32;
        let b2 = chunk.get(2).copied().unwrap_or(0) as u32;
        let combined = (b0 << 16) | (b1 << 8) | b2;
        out.push(TABLE[((combined >> 18) & 0x3f) as usize] as char);
        out.push(TABLE[((combined >> 12) & 0x3f) as usize] as char);
        if chunk.len() > 1 {
            out.push(TABLE[((combined >> 6) & 0x3f) as usize] as char);
        } else {
            out.push('=');
        }
        if chunk.len() > 2 {
            out.push(TABLE[(combined & 0x3f) as usize] as char);
        } else {
            out.push('=');
        }
    }
    out
}

fn random_bytes(length: usize) -> Vec<u8> {
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_nanos() as u64)
        .unwrap_or(0);
    let mut state = nanos ^ ((std::process::id() as u64) << 32) ^ COUNTER.fetch_add(1, Ordering::Relaxed);
    let mut out = Vec::with_capacity(length);
    while out.len() < length {
        state = state.wrapping_add(0x9e3779b97f4a7c15);
        let mut z = state;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58476d1ce4e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d049bb133111eb);
        z ^= z >> 31;
        for byte in z.to_le_bytes() {
            if out.len() == length {
                break;
            }
            out.push(byte);
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn base64_matches_known_values() {
        assert_eq!(base64_encode(b""), "");
        assert_eq!(base64_encode(b"f"), "Zg==");
        assert_eq!(base64_encode(b"fo"), "Zm8=");
        assert_eq!(base64_encode(b"foo"), "Zm9v");
        assert_eq!(base64_encode(b"foobar"), "Zm9vYmFy");
    }

    #[test]
    fn lsp_decoder_handles_split_and_batched_messages() {
        let first = encode_lsp_message(&json!({"id": 1, "result": {"ok": true}}));
        let second = encode_lsp_message(&json!({"id": 2, "result": null}));
        let mut decoder = LspDecoder::new();
        let split = first.len() / 2;
        decoder.push(&first[..split]);
        assert!(decoder.next_message().unwrap().is_none());
        decoder.push(&first[split..]);
        decoder.push(&second);
        assert_eq!(
            decoder.next_message().unwrap().unwrap()["id"],
            json!(1)
        );
        assert_eq!(
            decoder.next_message().unwrap().unwrap()["id"],
            json!(2)
        );
        assert!(decoder.next_message().unwrap().is_none());
    }

    #[test]
    fn ws_frame_roundtrip_supports_extended_lengths_and_mask() {
        let payload = vec![b'x'; 200];
        let mut frame = Vec::new();
        frame.push(0x81);
        frame.push(0x80 | 126);
        frame.extend_from_slice(&(payload.len() as u16).to_be_bytes());
        let mask = [1u8, 2, 3, 4];
        frame.extend_from_slice(&mask);
        for (index, byte) in payload.iter().enumerate() {
            frame.push(byte ^ mask[index % 4]);
        }
        let mut buffer = frame;
        let parsed = parse_ws_frame(&mut buffer).unwrap().unwrap();
        assert!(parsed.fin);
        assert_eq!(parsed.opcode, 1);
        assert_eq!(parsed.payload, payload);
        assert!(buffer.is_empty());
    }

    #[test]
    fn internal_backend_methods_are_answered_locally() {
        assert!(is_local_backend_request("chat/process_step_callback"));
        assert!(is_local_backend_request("snapshot/syncAll"));
        assert!(is_local_backend_request("extension/register"));
        assert!(!is_local_backend_request("session/request_permission"));
        assert!(!is_local_backend_request("fs/read_text_file"));
    }

    #[test]
    fn options_reject_unknown_flags() {
        assert!(Options::parse(&["--work-dir".to_string(), "/tmp/x".to_string()]).is_ok());
        assert!(Options::parse(&["--port".to_string(), "36510".to_string()]).is_ok());
        assert!(Options::parse(&["--bogus".to_string()]).is_err());
    }
}
