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
const MAX_MESSAGE_BYTES: usize = 64 * 1024 * 1024;
const MAX_HEADER_BYTES: usize = 64 * 1024;
const WS_GUID: &str = "258EAFA5-E914-47DA-95CA-C5AB0DC85B11";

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
    let base = std::env::var_os("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| home().join(".config"));
    dirs.push(base.join("Lingma"));
    dirs.push(base.join("lingma"));
    dirs.push(home().join(".lingma"));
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
            if position > 16 * 1024 {
                return Err("handshake header too large".to_string());
            }
            let head = String::from_utf8_lossy(&buffer[..position]).to_string();
            validate_handshake(&head, &key)?;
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

fn validate_handshake(head: &str, key: &str) -> Result<(), String> {
    let mut lines = head.split("\r\n");
    let status = lines.next().unwrap_or("");
    let mut parts = status.split_whitespace();
    let version = parts.next().unwrap_or("");
    let code = parts.next().unwrap_or("");
    if !version.eq_ignore_ascii_case("HTTP/1.1") || code != "101" {
        return Err(format!("handshake rejected: {status}"));
    }
    let mut upgrade = Vec::new();
    let mut connection = Vec::new();
    let mut accept = Vec::new();
    for line in lines {
        let Some((name, value)) = line.split_once(':') else {
            return Err(format!("malformed handshake header: {line}"));
        };
        let value = value.trim();
        match name.trim().to_ascii_lowercase().as_str() {
            "upgrade" => upgrade.push(value.to_string()),
            "connection" => connection.push(value.to_string()),
            "sec-websocket-accept" => accept.push(value.to_string()),
            _ => {}
        }
    }
    if !header_has_token(&upgrade, "websocket") {
        return Err("handshake rejected: missing Upgrade: websocket".to_string());
    }
    if !header_has_token(&connection, "upgrade") {
        return Err("handshake rejected: missing Connection: Upgrade".to_string());
    }
    let expected = ws_accept(key);
    if accept.len() != 1 || accept[0] != expected {
        return Err("handshake rejected: bad Sec-WebSocket-Accept".to_string());
    }
    Ok(())
}

fn header_has_token(values: &[String], token: &str) -> bool {
    values
        .iter()
        .flat_map(|value| value.split(','))
        .any(|part| part.trim().eq_ignore_ascii_case(token))
}

fn ws_accept(key: &str) -> String {
    let mut input = key.as_bytes().to_vec();
    input.extend_from_slice(WS_GUID.as_bytes());
    base64_encode(&sha1(&input))
}

fn sha1(data: &[u8]) -> [u8; 20] {
    let mut hash: [u32; 5] = [0x67452301, 0xEFCDAB89, 0x98BADCFE, 0x10325476, 0xC3D2E1F0];
    let bit_length = (data.len() as u64) * 8;
    let mut message = data.to_vec();
    message.push(0x80);
    while message.len() % 64 != 56 {
        message.push(0);
    }
    message.extend_from_slice(&bit_length.to_be_bytes());
    for chunk in message.chunks_exact(64) {
        let mut words = [0u32; 80];
        for index in 0..16 {
            words[index] = u32::from_be_bytes([
                chunk[index * 4],
                chunk[index * 4 + 1],
                chunk[index * 4 + 2],
                chunk[index * 4 + 3],
            ]);
        }
        for index in 16..80 {
            words[index] = (words[index - 3]
                ^ words[index - 8]
                ^ words[index - 14]
                ^ words[index - 16])
                .rotate_left(1);
        }
        let (mut a, mut b, mut c, mut d, mut e) = (hash[0], hash[1], hash[2], hash[3], hash[4]);
        for (index, word) in words.iter().enumerate() {
            let (f, k) = match index {
                0..=19 => ((b & c) | ((!b) & d), 0x5A827999),
                20..=39 => (b ^ c ^ d, 0x6ED9EBA1),
                40..=59 => ((b & c) | (b & d) | (c & d), 0x8F1BBCDC),
                _ => (b ^ c ^ d, 0xCA62C1D6),
            };
            let temp = a
                .rotate_left(5)
                .wrapping_add(f)
                .wrapping_add(e)
                .wrapping_add(k)
                .wrapping_add(*word);
            e = d;
            d = c;
            c = b.rotate_left(30);
            b = a;
            a = temp;
        }
        hash[0] = hash[0].wrapping_add(a);
        hash[1] = hash[1].wrapping_add(b);
        hash[2] = hash[2].wrapping_add(c);
        hash[3] = hash[3].wrapping_add(d);
        hash[4] = hash[4].wrapping_add(e);
    }
    let mut out = [0u8; 20];
    for (index, word) in hash.iter().enumerate() {
        out[index * 4..index * 4 + 4].copy_from_slice(&word.to_be_bytes());
    }
    out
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

struct Fragments {
    opcode: Option<u8>,
    bytes: Vec<u8>,
    limit: usize,
}

impl Fragments {
    fn new() -> Self {
        Self {
            opcode: None,
            bytes: Vec::new(),
            limit: MAX_MESSAGE_BYTES,
        }
    }

    #[cfg(test)]
    fn with_limit(limit: usize) -> Self {
        Self {
            opcode: None,
            bytes: Vec::new(),
            limit,
        }
    }

    fn accept(&mut self, frame: WsFrame) -> Result<Option<Vec<u8>>, String> {
        match frame.opcode {
            0x0 => {
                if self.opcode.is_none() {
                    return Err("unexpected continuation frame".to_string());
                }
                self.append(&frame.payload)?;
                if frame.fin {
                    self.opcode = None;
                    Ok(Some(std::mem::take(&mut self.bytes)))
                } else {
                    Ok(None)
                }
            }
            0x1 | 0x2 => {
                if self.opcode.is_some() {
                    return Err("interleaved data frame during fragmented message".to_string());
                }
                if frame.fin {
                    if frame.payload.len() > self.limit {
                        return Err("WebSocket message too large".to_string());
                    }
                    Ok(Some(frame.payload))
                } else {
                    self.opcode = Some(frame.opcode);
                    self.bytes.clear();
                    self.append(&frame.payload)?;
                    Ok(None)
                }
            }
            _ => Ok(None),
        }
    }

    fn append(&mut self, payload: &[u8]) -> Result<(), String> {
        if self.bytes.len().saturating_add(payload.len()) > self.limit {
            return Err("WebSocket message too large".to_string());
        }
        self.bytes.extend_from_slice(payload);
        Ok(())
    }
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
    let mut fragments = Fragments::new();
    let mut chunk = [0u8; 8192];

    loop {
        while let Some(frame) = parse_ws_frame(&mut raw)? {
            match frame.opcode {
                0x0 | 0x1 | 0x2 => {
                    if let Some(message) = fragments.accept(frame)? {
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
            if self.buf.len() > MAX_HEADER_BYTES {
                return Err("Content-Length header too large".to_string());
            }
            return Ok(None);
        };
        if position > MAX_HEADER_BYTES {
            return Err("Content-Length header too large".to_string());
        }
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
    #[cfg(test)]
    let force_fallback = std::env::var_os("EB_LINGMA_RAND_TEST_FALLBACK").is_some();
    #[cfg(not(test))]
    let force_fallback = false;
    if !force_fallback {
        if let Some(bytes) = csprng_bytes(length) {
            return bytes;
        }
    }
    let tick = COUNTER.fetch_add(1, Ordering::Relaxed);
    fallback_bytes(fallback_seed(tick), length)
}

#[cfg(unix)]
fn csprng_bytes(length: usize) -> Option<Vec<u8>> {
    use std::io::Read;
    let mut out = vec![0u8; length];
    std::fs::File::open("/dev/urandom")
        .ok()?
        .read_exact(&mut out)
        .ok()?;
    Some(out)
}

#[cfg(windows)]
fn csprng_bytes(length: usize) -> Option<Vec<u8>> {
    let mut out = vec![0u8; length];
    extern "system" {
        fn SystemFunction036(buf: *mut u8, len: u32) -> u8;
    }
    let len = u32::try_from(out.len()).ok()?;
    let ok = unsafe { SystemFunction036(out.as_mut_ptr(), len) };
    (ok != 0).then_some(out)
}

#[cfg(not(any(unix, windows)))]
fn csprng_bytes(_length: usize) -> Option<Vec<u8>> {
    None
}

/// Fallback seed without a process id: clock, stack address and a counter.
fn fallback_seed(tick: u64) -> u64 {
    let nanos = fallback_nanos();
    let stack = fallback_stack_address();
    (nanos as u64)
        ^ ((nanos >> 64) as u64).rotate_left(29)
        ^ stack.wrapping_mul(0x9e3779b97f4a7c15)
        ^ tick.wrapping_mul(0xbf58476d1ce4e5b9)
}

fn fallback_nanos() -> u128 {
    #[cfg(test)]
    if let Some(nanos) = std::env::var("EB_LINGMA_RAND_TEST_NANOS")
        .ok()
        .and_then(|value| value.parse::<u128>().ok())
    {
        return nanos;
    }
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_nanos())
        .unwrap_or(0)
}

fn fallback_stack_address() -> u64 {
    #[cfg(test)]
    if let Some(stack) = std::env::var("EB_LINGMA_RAND_TEST_STACK")
        .ok()
        .and_then(|value| value.parse::<u64>().ok())
    {
        return stack;
    }
    let probe = 0u8;
    std::hint::black_box(&probe) as *const u8 as u64
}

/// Deterministic SplitMix64 stream for the seed; takes no process id so the
/// same seed derives the same bytes in every process.
fn fallback_bytes(mut state: u64, length: usize) -> Vec<u8> {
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
    use std::net::TcpListener;

    fn ws_response(key: &str) -> String {
        format!(
            "HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Accept: {}\r\n\r\n",
            ws_accept(key)
        )
    }

    fn fake_handshake(
        respond: impl FnOnce(&str) -> Vec<u8> + Send + 'static,
    ) -> Result<(TcpStream, Vec<u8>), String> {
        let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = std::thread::spawn(move || {
            let (mut conn, _) = listener.accept().unwrap();
            conn.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
            let mut request = Vec::new();
            let mut chunk = [0u8; 512];
            loop {
                let read = conn.read(&mut chunk).unwrap();
                if read == 0 {
                    break;
                }
                request.extend_from_slice(&chunk[..read]);
                if find_subslice(&request, b"\r\n\r\n").is_some() {
                    break;
                }
            }
            let text = String::from_utf8_lossy(&request).to_string();
            let key = text
                .lines()
                .find_map(|line| {
                    line.split_once(':').and_then(|(name, value)| {
                        name.trim()
                            .eq_ignore_ascii_case("sec-websocket-key")
                            .then(|| value.trim().to_string())
                    })
                })
                .expect("client sent Sec-WebSocket-Key");
            conn.write_all(&respond(&key)).unwrap();
            conn
        });
        let result = ws_connect(port);
        let _conn = server.join().expect("fake server panicked");
        result
    }

    fn server_frame(fin: bool, opcode: u8, payload: &[u8]) -> Vec<u8> {
        let mut frame = Vec::new();
        frame.push(if fin { 0x80 | opcode } else { opcode });
        if payload.len() < 126 {
            frame.push(payload.len() as u8);
        } else if payload.len() <= 0xffff {
            frame.push(126);
            frame.extend_from_slice(&(payload.len() as u16).to_be_bytes());
        } else {
            frame.push(127);
            frame.extend_from_slice(&(payload.len() as u64).to_be_bytes());
        }
        frame.extend_from_slice(payload);
        frame
    }

    #[test]
    fn base64_matches_known_values() {
        assert_eq!(base64_encode(b""), "");
        assert_eq!(base64_encode(b"f"), "Zg==");
        assert_eq!(base64_encode(b"fo"), "Zm8=");
        assert_eq!(base64_encode(b"foo"), "Zm9v");
        assert_eq!(base64_encode(b"foobar"), "Zm9vYmFy");
    }

    #[test]
    fn ws_accept_matches_the_rfc6455_example() {
        assert_eq!(
            ws_accept("dGhlIHNhbXBsZSBub25jZQ=="),
            "s3pPLMBiTxaQ9kYGzzhZRbK+xOo="
        );
    }

    #[test]
    fn handshake_accepts_a_valid_response_and_keeps_leftover_bytes() {
        let (stream, leftover) = fake_handshake(|key| {
            let mut response = ws_response(key).into_bytes();
            response.extend_from_slice(b"\x81\x02hi");
            response
        })
        .unwrap();
        drop(stream);
        assert_eq!(leftover, b"\x81\x02hi");
    }

    #[test]
    fn handshake_accepts_case_insensitive_headers_and_connection_tokens() {
        let (stream, leftover) = fake_handshake(|key| {
            format!(
                "HTTP/1.1 101 Switching Protocols\r\nupgrade: WebSocket\r\nconnection: keep-alive, Upgrade\r\nsec-websocket-accept: {}\r\n\r\n",
                ws_accept(key)
            )
            .into_bytes()
        })
        .unwrap();
        drop(stream);
        assert!(leftover.is_empty());
    }

    #[test]
    fn handshake_rejects_invalid_responses() {
        let error = fake_handshake(|_| b"HTTP/1.1 200 OK\r\n\r\n".to_vec()).unwrap_err();
        assert!(error.contains("handshake rejected"), "{error}");

        let error = fake_handshake(|key| {
            format!(
                "HTTP/1.1 101 Switching Protocols\r\nConnection: Upgrade\r\nSec-WebSocket-Accept: {}\r\n\r\n",
                ws_accept(key)
            )
            .into_bytes()
        })
        .unwrap_err();
        assert!(error.contains("Upgrade"), "{error}");

        let error = fake_handshake(|key| {
            format!(
                "HTTP/1.1 101 Switching Protocols\r\nUpgrade: h2c\r\nConnection: Upgrade\r\nSec-WebSocket-Accept: {}\r\n\r\n",
                ws_accept(key)
            )
            .into_bytes()
        })
        .unwrap_err();
        assert!(error.contains("Upgrade"), "{error}");

        let error = fake_handshake(|key| {
            format!(
                "HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nSec-WebSocket-Accept: {}\r\n\r\n",
                ws_accept(key)
            )
            .into_bytes()
        })
        .unwrap_err();
        assert!(error.contains("Connection"), "{error}");

        let error = fake_handshake(|key| {
            format!(
                "HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: keep-alive\r\nSec-WebSocket-Accept: {}\r\n\r\n",
                ws_accept(key)
            )
            .into_bytes()
        })
        .unwrap_err();
        assert!(error.contains("Connection"), "{error}");

        let error = fake_handshake(|_| {
            b"HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Accept: s3pPLMBiTxaQ9kYGzzhZRbK+xOo=\r\n\r\n".to_vec()
        })
        .unwrap_err();
        assert!(error.contains("Sec-WebSocket-Accept"), "{error}");

        let error = fake_handshake(|_| {
            b"HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\n\r\n"
                .to_vec()
        })
        .unwrap_err();
        assert!(error.contains("Sec-WebSocket-Accept"), "{error}");
    }

    #[test]
    fn lsp_decoder_rejects_an_oversized_header_in_one_chunk() {
        let mut header = vec![b'x'; MAX_HEADER_BYTES + 1];
        header.extend_from_slice(b"\r\n\r\n");
        let mut decoder = LspDecoder::new();
        decoder.push(&header);
        let error = decoder.next_message().unwrap_err();
        assert!(error.contains("header too large"), "{error}");
    }

    #[test]
    fn interleaved_data_frames_during_fragmentation_are_rejected() {
        for fin in [false, true] {
            let mut raw = Vec::new();
            raw.extend_from_slice(&server_frame(false, 0x1, b"part"));
            raw.extend_from_slice(&server_frame(fin, 0x2, b"other"));
            let mut fragments = Fragments::new();
            let first = parse_ws_frame(&mut raw).unwrap().unwrap();
            assert!(fragments.accept(first).unwrap().is_none());
            let second = parse_ws_frame(&mut raw).unwrap().unwrap();
            let error = fragments.accept(second).unwrap_err();
            assert!(error.contains("interleaved"), "{error}");
        }
    }

    #[test]
    fn candidate_data_dirs_include_the_declared_config_and_legacy_dirs() {
        let dirs = candidate_data_dirs(&None);
        let base = std::env::var_os("XDG_CONFIG_HOME")
            .map(PathBuf::from)
            .unwrap_or_else(|| home().join(".config"));
        assert!(dirs.contains(&base.join("Lingma")));
        assert!(dirs.contains(&base.join("lingma")));
        assert!(dirs.contains(&home().join(".lingma")));
        #[cfg(target_os = "macos")]
        {
            assert!(dirs.contains(&home().join("Library/Application Support/Lingma")));
            assert!(dirs.contains(&home().join("Library/Application Support/lingma")));
        }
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
    fn fragmented_message_within_limit_is_reassembled() {
        let mut raw = Vec::new();
        raw.extend_from_slice(&server_frame(false, 0x1, b"hello"));
        raw.extend_from_slice(&server_frame(true, 0x0, b"world"));
        let mut fragments = Fragments::with_limit(10);
        let first = parse_ws_frame(&mut raw).unwrap().unwrap();
        assert!(fragments.accept(first).unwrap().is_none());
        let second = parse_ws_frame(&mut raw).unwrap().unwrap();
        let message = fragments.accept(second).unwrap().unwrap();
        assert_eq!(message, b"helloworld");
    }

    #[test]
    fn fragmented_message_limit_counts_all_continuation_frames() {
        let chunk = vec![b'x'; 20];
        let mut raw = Vec::new();
        raw.extend_from_slice(&server_frame(false, 0x1, &chunk));
        raw.extend_from_slice(&server_frame(false, 0x0, &chunk));
        raw.extend_from_slice(&server_frame(true, 0x0, &chunk));
        let mut fragments = Fragments::with_limit(50);
        let first = parse_ws_frame(&mut raw).unwrap().unwrap();
        assert!(fragments.accept(first).unwrap().is_none());
        let second = parse_ws_frame(&mut raw).unwrap().unwrap();
        assert!(fragments.accept(second).unwrap().is_none());
        let third = parse_ws_frame(&mut raw).unwrap().unwrap();
        let error = fragments.accept(third).unwrap_err();
        assert!(error.contains("too large"), "{error}");
    }

    #[test]
    fn unfragmented_message_over_the_limit_is_rejected() {
        let mut raw = server_frame(true, 0x2, &[b'x'; 40]);
        let frame = parse_ws_frame(&mut raw).unwrap().unwrap();
        let error = Fragments::with_limit(32).accept(frame).unwrap_err();
        assert!(error.contains("too large"), "{error}");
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
    /// The production random entry must not derive from the process id.
    /// Two child processes run the real `random_bytes` -> `fallback_seed`
    /// path with the same clock/stack inputs; any pid mixed into either
    /// production function makes their outputs diverge.
    #[test]
    fn random_bytes_carries_no_process_id() {
        const TEST: &str = "lingma_bridge::tests::random_bytes_carries_no_process_id";
        const NANOS: &str = "1700000000123456789";
        const STACK: &str = "987654321";
        if std::env::var_os("EB_LINGMA_RAND_TEST_FALLBACK").is_some() {
            let bytes = random_bytes(16);
            println!("RAND_PID={}", std::process::id());
            println!(
                "RAND_BYTES={}",
                bytes.iter().map(|byte| format!("{byte:02x}")).collect::<String>()
            );
            return;
        }

        let exe = std::env::current_exe().expect("the test binary");
        let mut seen: Vec<(u32, String)> = Vec::new();
        for _ in 0..6 {
            let out = std::process::Command::new(&exe)
                .args(["--exact", TEST, "--nocapture"])
                .env("EB_LINGMA_RAND_TEST_FALLBACK", "1")
                .env("EB_LINGMA_RAND_TEST_NANOS", NANOS)
                .env("EB_LINGMA_RAND_TEST_STACK", STACK)
                .output()
                .expect("the child test binary runs");
            assert!(
                out.status.success(),
                "{}",
                String::from_utf8_lossy(&out.stderr)
            );
            let text = String::from_utf8_lossy(&out.stdout);
            let field = |key: &str| {
                text.lines()
                    .find_map(|line| line.strip_prefix(key))
                    .unwrap_or_else(|| panic!("the child printed no {key}: {text}"))
                    .to_string()
            };
            seen.push((field("RAND_PID=").parse().unwrap(), field("RAND_BYTES=")));
            if seen.iter().any(|(pid, _)| *pid != seen[0].0) {
                break;
            }
        }
        let first = seen[0].clone();
        assert!(
            seen.iter().any(|(pid, _)| *pid != first.0),
            "the probe needs two different processes: {seen:?}"
        );
        for (pid, bytes) in &seen {
            assert_eq!(bytes, &first.1, "pid {pid} derived another stream: {seen:?}");
        }

        let nanos: u128 = NANOS.parse().unwrap();
        let stack: u64 = STACK.parse().unwrap();
        let seed = (nanos as u64)
            ^ ((nanos >> 64) as u64).rotate_left(29)
            ^ stack.wrapping_mul(0x9e3779b97f4a7c15);
        let hex = |bytes: Vec<u8>| bytes.iter().map(|b| format!("{b:02x}")).collect::<String>();
        assert_eq!(
            hex(fallback_bytes(seed, 16)),
            first.1,
            "the child must have used the production fallback seed path"
        );
        assert_ne!(hex(fallback_bytes(seed.wrapping_add(1), 16)), first.1);
        assert_eq!(fallback_bytes(seed, 4).len(), 4);
        // Production bytes still differ between calls.
        assert_ne!(random_bytes(16), random_bytes(16));
    }
}
