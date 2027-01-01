//! Bounded HTTP/1.1 transport for the Controller client — plain `std` sockets,
//! one connection per exchange.
//!
//! The Controller daemon speaks HTTP/1.1 without TLS, so the transport's job
//! is to make an unencrypted exchange as narrow as possible:
//!
//! - **Where the token goes.** The base URL is parsed into an [`Endpoint`]
//!   with no room for userinfo, query or fragment. At exchange time the host
//!   is resolved, *every* resolved address is classified
//!   ([`classify`]) and checked against the host policy, and the connection
//!   is then made to that exact `SocketAddr` — there is no second lookup
//!   between check and connect for a rebinding to exploit.
//! - **How long it may take.** Connect has its own budget; every read is
//!   bounded by the smaller of the I/O timeout and what is left of the total
//!   deadline.
//! - **How much may arrive.** Headers are capped, `Content-Length` is checked
//!   before a byte of body is read, and the body is streamed in chunks under
//!   the configured ceiling. `Transfer-Encoding` is refused rather than
//!   decoded.

use std::io::{ErrorKind, Read, Write};
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr, ToSocketAddrs, TcpStream};
use std::time::{Duration, Instant};

use zeroize::Zeroizing;

use super::{ClientConfig, ClientError, HostPolicy, TransportError, TransportKind};

/// The daemon's own request-header ceiling; responses get the same.
pub(crate) const MAX_HEADER_BYTES: usize = 16 * 1024;
const MAX_URL_BYTES: usize = 2048;
const MAX_BASE_PATH_BYTES: usize = 512;
const MAX_HOSTNAME_BYTES: usize = 253;

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Endpoint {
    /// The host exactly as it is resolved or matched against the allow list:
    /// a lower-cased name, or the canonical text of an IP literal.
    pub host: String,
    pub port: u16,
    pub base_path: String,
    /// Set when the host is an IP literal, so classification needs no resolver.
    pub literal: Option<IpAddr>,
}

impl Endpoint {
    /// `Host` header value; IPv6 hosts are bracketed.
    pub fn host_header(&self) -> String {
        if self.literal.is_some_and(|address| address.is_ipv6()) {
            format!("[{}]:{}", self.host, self.port)
        } else {
            format!("{}:{}", self.host, self.port)
        }
    }
}

/// Parse `http://host[:port][/prefix]` into an [`Endpoint`]. The message is
/// meant for the person who wrote the URL.
pub(crate) fn parse_base_url(base_url: &str) -> Result<Endpoint, String> {
    if base_url.is_empty() {
        return Err("controller base_url must not be empty".into());
    }
    if base_url.len() > MAX_URL_BYTES {
        return Err(format!(
            "controller base_url exceeds {MAX_URL_BYTES} bytes"
        ));
    }
    if base_url
        .chars()
        .any(|character| character.is_whitespace() || character.is_control())
    {
        return Err(
            "controller base_url must not contain whitespace or control characters".into(),
        );
    }
    if base_url.contains('\\') {
        return Err("controller base_url must not contain backslashes".into());
    }
    let (scheme, rest) = base_url.split_once("://").ok_or_else(|| {
        "controller base_url must look like http://host[:port][/prefix]".to_string()
    })?;
    match scheme.to_ascii_lowercase().as_str() {
        "http" => {}
        "https" => {
            return Err(
                "https:// is not supported: this client speaks plain HTTP/1.1 only, so terminate TLS on a loopback or private address in front of the Controller".into(),
            )
        }
        other => {
            return Err(format!(
                "controller base_url scheme {:?} is not supported; use http://",
                preview(other)
            ))
        }
    }
    if rest.is_empty() {
        return Err("controller base_url lacks a host".into());
    }
    if rest.contains('@') || rest.contains('?') || rest.contains('#') {
        return Err(
            "controller base_url must not carry userinfo, a query or a fragment".into(),
        );
    }
    let (authority, path) = rest
        .split_once('/')
        .map_or((rest, ""), |(authority, path)| (authority, path));
    let base_path = normalize_base_path(path)?;
    let (host, port, literal) = parse_authority(authority)?;
    Ok(Endpoint {
        host,
        port,
        base_path,
        literal,
    })
}

/// At most 64 characters of caller text reach a message.
pub(crate) fn preview(value: &str) -> &str {
    match value.char_indices().nth(64) {
        Some((index, _)) => &value[..index],
        None => value,
    }
}

fn normalize_base_path(path: &str) -> Result<String, String> {
    let trimmed = path.trim_end_matches('/');
    if trimmed.is_empty() {
        return Ok(String::new());
    }
    if trimmed.len() > MAX_BASE_PATH_BYTES {
        return Err(format!(
            "controller base_url path exceeds {MAX_BASE_PATH_BYTES} bytes"
        ));
    }
    let mut segments = Vec::new();
    for segment in trimmed.split('/') {
        let plain = !segment.is_empty()
            && segment.len() <= 128
            && segment
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-' | b'.' | b'~'));
        if !plain || matches!(segment, "." | "..") {
            return Err(
                "controller base_url path must be plain '/'-separated segments of [A-Za-z0-9._~-] without '.', '..' or empty segments".into(),
            );
        }
        segments.push(segment);
    }
    if segments.last() == Some(&"v1") {
        return Err(
            "controller base_url must point at the daemon root; the client adds /v1 itself".into(),
        );
    }
    Ok(format!("/{}", segments.join("/")))
}

fn parse_port(port: Option<&str>) -> Result<u16, String> {
    let Some(port) = port else {
        return Ok(80);
    };
    if port.is_empty()
        || port.len() > 5
        || !port.bytes().all(|byte| byte.is_ascii_digit())
    {
        return Err("controller base_url has an invalid port".into());
    }
    let port: u16 = port
        .parse()
        .map_err(|_| "controller base_url port must be 1..=65535".to_string())?;
    if port == 0 {
        return Err("controller base_url port must be 1..=65535".into());
    }
    Ok(port)
}

fn parse_authority(authority: &str) -> Result<(String, u16, Option<IpAddr>), String> {
    if let Some(bracketed) = authority.strip_prefix('[') {
        let (inner, tail) = bracketed
            .split_once(']')
            .ok_or_else(|| "controller base_url has an unterminated IPv6 literal".to_string())?;
        let address: Ipv6Addr = inner
            .parse()
            .map_err(|_| "controller base_url has an invalid IPv6 literal".to_string())?;
        let port = match tail {
            "" => 80,
            tail if tail.starts_with(':') => parse_port(Some(&tail[1..]))?,
            _ => return Err("controller base_url has an invalid IPv6 authority".into()),
        };
        return Ok((address.to_string(), port, Some(IpAddr::V6(address))));
    }
    let (host, port_text) = match authority.rsplit_once(':') {
        Some((host, port)) => (host, Some(port)),
        None => (authority, None),
    };
    if host.contains(':') {
        return Err("IPv6 controller hosts need [] brackets".into());
    }
    if host.is_empty() {
        return Err("controller base_url lacks a host".into());
    }
    let port = match port_text {
        None => 80,
        Some(text) => parse_port(Some(text))?,
    };
    if host.split('.').all(is_numeric_label) {
        // A numeric host must be a strict dotted quad. `127.1`, `0177.0.0.1`,
        // `0x7f.0.0.1`, `0x7f000001` and single-number forms are refused
        // rather than left to the resolver, which accepts all of them.
        let address: Ipv4Addr = host.parse().map_err(|_| {
            format!(
                "controller base_url host {:?} is not a strict IPv4 address",
                preview(host)
            )
        })?;
        return Ok((address.to_string(), port, Some(IpAddr::V4(address))));
    }
    validate_hostname(host)?;
    Ok((host.to_ascii_lowercase(), port, None))
}

fn is_numeric_label(label: &str) -> bool {
    if label.is_empty() {
        return false;
    }
    if let Some(hex) = label
        .strip_prefix("0x")
        .or_else(|| label.strip_prefix("0X"))
    {
        return !hex.is_empty() && hex.bytes().all(|byte| byte.is_ascii_hexdigit());
    }
    label.bytes().all(|byte| byte.is_ascii_digit())
}

fn validate_hostname(host: &str) -> Result<(), String> {
    let plain = host.len() <= MAX_HOSTNAME_BYTES
        && host.is_ascii()
        && host
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.'));
    let labels_ok = host.split('.').all(|label| {
        !label.is_empty()
            && label.len() <= 63
            && !label.starts_with('-')
            && !label.ends_with('-')
    });
    if !plain || !labels_ok {
        return Err(format!(
            "controller base_url host {:?} is not a valid host name",
            preview(host)
        ));
    }
    Ok(())
}

/// Normalise one host-policy allow-list entry: a canonical IP literal or a
/// lower-cased host name.
pub(crate) fn normalize_allowlist_host(host: &str) -> Result<String, String> {
    let bare = host
        .strip_prefix('[')
        .and_then(|rest| rest.strip_suffix(']'))
        .unwrap_or(host);
    if let Ok(address) = bare.parse::<IpAddr>() {
        return Ok(address.to_string());
    }
    validate_hostname(bare)?;
    Ok(bare.to_ascii_lowercase())
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum AddressClass {
    Loopback,
    Private,
    Public,
}

/// Loopback, then the ranges a private tunnel can terminate on (RFC 1918,
/// link-local, CGNAT, IPv6 unique-local and link-local), then everything
/// else — which is "public" here, including unspecified, multicast and
/// reserved ranges: only what is named is allowed.
pub(crate) fn classify(address: IpAddr) -> AddressClass {
    match address {
        IpAddr::V4(v4) => classify_v4(v4),
        IpAddr::V6(v6) => match v6.to_ipv4_mapped() {
            Some(v4) => classify_v4(v4),
            None => {
                let segments = v6.segments();
                if v6.is_loopback() {
                    AddressClass::Loopback
                } else if segments[0] & 0xfe00 == 0xfc00 || segments[0] & 0xffc0 == 0xfe80 {
                    AddressClass::Private
                } else {
                    AddressClass::Public
                }
            }
        },
    }
}

fn classify_v4(address: Ipv4Addr) -> AddressClass {
    let octets = address.octets();
    let carrier_grade_nat = octets[0] == 100 && (64..=127).contains(&octets[1]);
    if address.is_loopback() {
        AddressClass::Loopback
    } else if address.is_private() || address.is_link_local() || carrier_grade_nat {
        AddressClass::Private
    } else {
        AddressClass::Public
    }
}

pub(crate) fn policy_allows(
    class: AddressClass,
    policy: HostPolicy,
    host: &str,
    allowed_public_hosts: &[String],
) -> bool {
    match class {
        AddressClass::Loopback => true,
        AddressClass::Private => policy == HostPolicy::LoopbackAndPrivate,
        AddressClass::Public => {
            policy == HostPolicy::LoopbackAndPrivate
                && allowed_public_hosts.iter().any(|allowed| allowed == host)
        }
    }
}

/// Resolve the endpoint and refuse it unless *every* address it names is
/// allowed. A name that resolves to both a private and a public address is
/// refused outright: that is what a rebinding looks like.
pub(crate) fn resolve_checked(
    endpoint: &Endpoint,
    policy: HostPolicy,
    allowed_public_hosts: &[String],
) -> Result<Vec<SocketAddr>, ClientError> {
    let addresses: Vec<SocketAddr> = match endpoint.literal {
        Some(address) => vec![SocketAddr::new(address, endpoint.port)],
        None => (endpoint.host.as_str(), endpoint.port)
            .to_socket_addrs()
            .map_err(|error| {
                transport(
                    TransportKind::Resolve,
                    format!(
                        "cannot resolve controller host {}: {error}",
                        endpoint.host
                    ),
                    false,
                )
            })?
            .collect(),
    };
    if addresses.is_empty() {
        return Err(transport(
            TransportKind::Resolve,
            format!("controller host {} resolved to no addresses", endpoint.host),
            false,
        ));
    }
    for address in &addresses {
        let class = classify(address.ip());
        if !policy_allows(class, policy, &endpoint.host, allowed_public_hosts) {
            return Err(ClientError::EndpointDenied {
                host: endpoint.host.clone(),
                address: Some(address.ip()),
            });
        }
    }
    Ok(addresses)
}

#[derive(Debug)]
pub(crate) struct Response {
    pub status: u16,
    pub body: Vec<u8>,
}

/// One bounded request/response exchange. `path` is built by the client from
/// validated wire ids only; it is checked again here before it reaches the
/// request line.
pub(crate) fn exchange(
    config: &ClientConfig,
    endpoint: &Endpoint,
    method: &str,
    path: &str,
    body: Option<&[u8]>,
) -> Result<Response, ClientError> {
    if path.is_empty()
        || !path.starts_with('/')
        || !path.bytes().all(|byte| {
            byte.is_ascii_alphanumeric() || matches!(byte, b'/' | b'_' | b'-' | b'.' | b':' | b'?' | b'=')
        })
    {
        return Err(ClientError::Protocol(
            "request path contains characters the transport does not send".into(),
        ));
    }
    let deadline = Instant::now() + config.total_timeout;
    let addresses = resolve_checked(endpoint, config.host_policy, &config.allowed_public_hosts)?;
    let mut stream = connect(&addresses, config.connect_timeout, deadline)?;
    let head = request_head(config, endpoint, method, path, body);
    let written = stream
        .set_write_timeout(Some(config.io_timeout))
        .and_then(|_| stream.write_all(head.as_bytes()))
        .and_then(|_| match body {
            Some(bytes) => stream.write_all(bytes),
            None => Ok(()),
        })
        .and_then(|_| stream.flush());
    // Until the whole request is on the wire the daemon has nothing to route,
    // so a failure here means "not sent". Afterwards the outcome is unknown.
    written.map_err(|error| io_error(error, false))?;
    read_response(&mut stream, config, deadline)
}

fn request_head(
    config: &ClientConfig,
    endpoint: &Endpoint,
    method: &str,
    path: &str,
    body: Option<&[u8]>,
) -> Zeroizing<String> {
    let mut head = String::with_capacity(256 + path.len());
    head.push_str(&format!(
        "{method} {}{path} HTTP/1.1\r\nHost: {}\r\nConnection: close\r\nAccept: application/json\r\n",
        endpoint.base_path,
        endpoint.host_header()
    ));
    head.push_str("Authorization: Bearer ");
    head.push_str(config.token.expose());
    head.push_str("\r\n");
    if body.is_some() {
        head.push_str("Content-Type: application/json\r\n");
    }
    head.push_str(&format!(
        "Content-Length: {}\r\n\r\n",
        body.map_or(0, <[u8]>::len)
    ));
    Zeroizing::new(head)
}

fn connect(
    addresses: &[SocketAddr],
    connect_timeout: Duration,
    deadline: Instant,
) -> Result<TcpStream, ClientError> {
    let mut last = None;
    for address in addresses {
        let Some(budget) = remaining(deadline) else {
            return Err(timed_out(false, "connect"));
        };
        match TcpStream::connect_timeout(address, budget.min(connect_timeout)) {
            Ok(stream) => {
                let _ = stream.set_nodelay(true);
                return Ok(stream);
            }
            Err(error) => {
                last = Some(match error.kind() {
                    ErrorKind::TimedOut | ErrorKind::WouldBlock => {
                        timed_out(false, "connect")
                    }
                    // Refused, unreachable, no route: nothing was sent.
                    _ => transport(
                        TransportKind::Connect,
                        format!("cannot connect to {address}: {error}"),
                        false,
                    ),
                })
            }
        }
    }
    Err(last.unwrap_or_else(|| {
        transport(TransportKind::Connect, "no addresses to connect to", false)
    }))
}

/// Time left before the deadline; `None` once it has passed. A zero budget
/// is "passed": the OS would read a zero timeout as "no timeout".
fn remaining(deadline: Instant) -> Option<Duration> {
    deadline
        .checked_duration_since(Instant::now())
        .filter(|budget| !budget.is_zero())
}

fn read_more(
    stream: &mut TcpStream,
    buffer: &mut Vec<u8>,
    config: &ClientConfig,
    deadline: Instant,
    what: &str,
) -> Result<usize, ClientError> {
    let Some(budget) = remaining(deadline) else {
        return Err(timed_out(true, what));
    };
    // A zero duration would mean "no timeout" to the OS, so the deadline is
    // checked first and the budget is never empty here.
    stream
        .set_read_timeout(Some(budget.min(config.io_timeout)))
        .map_err(|error| io_error(error, true))?;
    let mut scratch = [0u8; 8192];
    let read = stream
        .read(&mut scratch)
        .map_err(|error| io_error(error, true))?;
    buffer.extend_from_slice(&scratch[..read]);
    Ok(read)
}

fn read_response(
    stream: &mut TcpStream,
    config: &ClientConfig,
    deadline: Instant,
) -> Result<Response, ClientError> {
    let mut buffer: Vec<u8> = Vec::with_capacity(4096);
    let header_end = loop {
        if let Some(position) = buffer.windows(4).position(|w| w == b"\r\n\r\n") {
            // The terminator arriving in the same chunk as the bytes over
            // the ceiling must not let them through.
            if position > MAX_HEADER_BYTES {
                return Err(ClientError::ResponseTooLarge {
                    section: "headers",
                    limit: MAX_HEADER_BYTES,
                });
            }
            break position;
        }
        if buffer.len() > MAX_HEADER_BYTES {
            return Err(ClientError::ResponseTooLarge {
                section: "headers",
                limit: MAX_HEADER_BYTES,
            });
        }
        if read_more(stream, &mut buffer, config, deadline, "response headers")? == 0 {
            return Err(transport(
                TransportKind::Closed,
                "connection closed before response headers",
                true,
            ));
        }
    };
    let header_text = std::str::from_utf8(&buffer[..header_end])
        .map_err(|_| ClientError::Protocol("response headers are not UTF-8".into()))?;
    let (status, content_length) = parse_head(header_text)?;
    let mut body = buffer[header_end + 4..].to_vec();
    match content_length {
        Some(expected) => {
            if expected > config.max_response_bytes {
                return Err(ClientError::ResponseTooLarge {
                    section: "body",
                    limit: config.max_response_bytes,
                });
            }
            while body.len() < expected {
                if read_more(stream, &mut body, config, deadline, "response body")? == 0 {
                    return Err(transport(
                        TransportKind::Closed,
                        "connection closed before the response body was complete",
                        true,
                    ));
                }
                if body.len() > config.max_response_bytes {
                    return Err(ClientError::ResponseTooLarge {
                        section: "body",
                        limit: config.max_response_bytes,
                    });
                }
            }
            body.truncate(expected);
        }
        None => {
            // Bytes that arrived together with the headers count too: the
            // ceiling is checked before the first further read, not only
            // after one.
            while body.len() <= config.max_response_bytes {
                if read_more(stream, &mut body, config, deadline, "response body")? == 0 {
                    break;
                }
            }
            if body.len() > config.max_response_bytes {
                return Err(ClientError::ResponseTooLarge {
                    section: "body",
                    limit: config.max_response_bytes,
                });
            }
        }
    }
    Ok(Response { status, body })
}

fn parse_head(header_text: &str) -> Result<(u16, Option<usize>), ClientError> {
    let protocol = |message: String| ClientError::Protocol(message);
    let mut lines = header_text.split("\r\n");
    let status_line = lines.next().unwrap_or("");
    let mut parts = status_line.splitn(3, ' ');
    let version = parts.next().unwrap_or("");
    let code = parts.next().unwrap_or("");
    let well_formed = matches!(version, "HTTP/1.1" | "HTTP/1.0")
        && code.len() == 3
        && code.bytes().all(|byte| byte.is_ascii_digit());
    let status = well_formed
        .then(|| code.parse::<u16>().ok())
        .flatten()
        .ok_or_else(|| {
            protocol(format!(
                "malformed status line {:?}",
                preview(status_line)
            ))
        })?;
    let mut content_length: Option<usize> = None;
    for line in lines {
        let Some((name, value)) = line.split_once(':') else {
            return Err(protocol("malformed response header line".into()));
        };
        let name = name.trim();
        let value = value.trim();
        if name.eq_ignore_ascii_case("content-length") {
            let parsed = parse_content_length(value)?;
            match content_length {
                None => content_length = Some(parsed),
                Some(existing) if existing == parsed => {}
                Some(_) => {
                    return Err(protocol("conflicting Content-Length headers".into()));
                }
            }
        } else if name.eq_ignore_ascii_case("transfer-encoding") {
            return Err(protocol(
                "Transfer-Encoding responses are not supported; the Controller sends Content-Length".into(),
            ));
        }
    }
    Ok((status, content_length))
}

fn parse_content_length(value: &str) -> Result<usize, ClientError> {
    if value.is_empty()
        || value.len() > 19
        || !value.bytes().all(|byte| byte.is_ascii_digit())
    {
        return Err(ClientError::Protocol(format!(
            "malformed Content-Length {:?}",
            preview(value)
        )));
    }
    value
        .parse::<usize>()
        .map_err(|_| ClientError::Protocol("malformed Content-Length".into()))
}

/// A socket error after the connection was made. A deadline is a timeout;
/// a peer that reset or went away is a closed connection; everything else is
/// an I/O failure. The message is the OS's own — it never contains anything
/// the client wrote.
fn io_error(error: std::io::Error, request_sent: bool) -> ClientError {
    let kind = match error.kind() {
        ErrorKind::TimedOut | ErrorKind::WouldBlock => TransportKind::TimedOut,
        ErrorKind::ConnectionReset
        | ErrorKind::ConnectionAborted
        | ErrorKind::BrokenPipe
        | ErrorKind::NotConnected
        | ErrorKind::UnexpectedEof => TransportKind::Closed,
        _ => TransportKind::Io,
    };
    transport(kind, error.to_string(), request_sent)
}

fn timed_out(request_sent: bool, what: &str) -> ClientError {
    transport(
        TransportKind::TimedOut,
        format!("total deadline passed while waiting for {what}"),
        request_sent,
    )
}

fn transport(kind: TransportKind, message: impl Into<String>, request_sent: bool) -> ClientError {
    ClientError::Transport(TransportError {
        kind,
        message: message.into(),
        request_sent,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn endpoint(base_url: &str) -> Result<Endpoint, String> {
        parse_base_url(base_url)
    }

    #[test]
    fn base_url_accepts_loopback_shapes() {
        let parsed = endpoint("http://127.0.0.1:8080").unwrap();
        assert_eq!(parsed.host, "127.0.0.1");
        assert_eq!(parsed.port, 8080);
        assert_eq!(parsed.base_path, "");
        assert_eq!(parsed.literal, Some("127.0.0.1".parse().unwrap()));
        assert_eq!(parsed.host_header(), "127.0.0.1:8080");

        assert_eq!(endpoint("http://127.0.0.1").unwrap().port, 80);
        assert_eq!(endpoint("http://localhost:1/").unwrap().host, "localhost");
        assert_eq!(endpoint("http://localhost:1/tunnel///").unwrap().base_path, "/tunnel");
        assert_eq!(endpoint("HTTP://Controller.Internal:1").unwrap().host, "controller.internal");
        let v6 = endpoint("http://[::1]:9/x").unwrap();
        assert_eq!(v6.host, "::1");
        assert_eq!(v6.host_header(), "[::1]:9");
        assert_eq!(endpoint("http://[::1]").unwrap().port, 80);
        assert_eq!(endpoint("http://[fe80::1%lo0]:1"), Err("controller base_url has an invalid IPv6 literal".into()));
    }

    #[test]
    fn base_url_rejects_what_could_smuggle_a_token_elsewhere() {
        let cases = [
            ("", "controller base_url must not be empty"),
            ("https://127.0.0.1:1", "https:// is not supported"),
            ("ftp://127.0.0.1", "scheme \"ftp\" is not supported"),
            ("127.0.0.1:1", "must look like http://"),
            ("http://user:secret@127.0.0.1:1", "must not carry userinfo"),
            ("http://127.0.0.1:1/v1?x=1", "must not carry userinfo"),
            ("http://127.0.0.1:1/#frag", "must not carry userinfo"),
            ("http://127.0.0.1:1/v1", "the client adds /v1 itself"),
            ("http://127.0.0.1:1//double", "plain '/'-separated segments"),
            ("http://127.0.0.1:1/a/../b", "plain '/'-separated segments"),
            ("http://127.0.0.1:1/a%20b", "plain '/'-separated segments"),
            ("http://127.0.0.1:1/a\\b", "must not contain backslashes"),
            ("http://127.0.0.1:1 /x", "must not contain whitespace"),
            ("http://127.0.1:1", "is not a strict IPv4 address"),
            ("http://0177.0.0.1:1", "is not a strict IPv4 address"),
            ("http://0x7f.0.0.1:1", "is not a strict IPv4 address"),
            ("http://0X7F.0.0.1:1", "is not a strict IPv4 address"),
            ("http://0x7f000001:1", "is not a strict IPv4 address"),
            ("http://127.0.0x0.1:1", "is not a strict IPv4 address"),
            ("http://2130706433:1", "is not a strict IPv4 address"),
            ("http://0.0.0.0:1 ", "must not contain whitespace"),
            ("http://:1", "lacks a host"),
            ("http://127.0.0.1:0", "port must be 1..=65535"),
            ("http://127.0.0.1:65536", "port must be 1..=65535"),
            ("http://127.0.0.1:abc", "has an invalid port"),
            ("http://127.0.0.1:+1", "has an invalid port"),
            ("http://127.0.0.1:", "has an invalid port"),
            ("http://::1:1", "need [] brackets"),
            ("http://[::1:1", "unterminated IPv6 literal"),
            ("http://[::1]x", "invalid IPv6 authority"),
            ("http://[::1]:0", "port must be 1..=65535"),
            ("http://-lead:1", "is not a valid host name"),
            ("http://trail-:1", "is not a valid host name"),
            ("http://a..b:1", "is not a valid host name"),
            ("http://a b:1", "must not contain whitespace"),
            ("http://exa%mple:1", "is not a valid host name"),
            ("http://", "lacks a host"),
            ("http://例え:1", "is not a valid host name"),
        ];
        for (url, expected) in cases {
            let error = endpoint(url).err().unwrap_or_else(|| panic!("accepted {url:?}"));
            assert!(error.contains(expected), "{url:?}: {error}");
        }
        let long = format!("http://{}/x", "a".repeat(300));
        assert!(endpoint(&long).unwrap_err().contains("is not a valid host name"));
    }

    #[test]
    fn addresses_are_classified_by_allow_list_not_by_block_list() {
        use AddressClass::*;
        let v4 = |text: &str| "127.0.0.1:1".replace("127.0.0.1", text).parse::<SocketAddr>().unwrap().ip();
        for text in ["127.0.0.1", "127.255.255.254"] {
            assert_eq!(classify(v4(text)), Loopback, "{text}");
        }
        for text in [
            "10.0.0.1",
            "10.255.255.255",
            "172.16.0.1",
            "172.31.255.255",
            "192.168.0.1",
            "192.168.255.255",
            "169.254.1.1",
            "100.64.0.1",
            "100.127.255.255",
        ] {
            assert_eq!(classify(v4(text)), Private, "{text}");
        }
        for text in [
            "0.0.0.0",
            "8.8.8.8",
            "172.15.255.255",
            "172.32.0.1",
            "192.169.0.1",
            "100.63.255.255",
            "100.128.0.1",
            "224.0.0.1",
            "255.255.255.255",
            "192.0.2.1",
            "198.51.100.1",
            "203.0.113.1",
        ] {
            assert_eq!(classify(v4(text)), Public, "{text}");
        }
        let v6 = |text: &str| format!("[{text}]:1").parse::<SocketAddr>().unwrap().ip();
        assert_eq!(classify(v6("::1")), Loopback);
        assert_eq!(classify(v6("::ffff:127.0.0.1")), Loopback);
        assert_eq!(classify(v6("fc00::1")), Private);
        assert_eq!(classify(v6("fdff::1")), Private);
        assert_eq!(classify(v6("fe80::1")), Private);
        assert_eq!(classify(v6("febf::1")), Private);
        assert_eq!(classify(v6("::ffff:10.0.0.1")), Private);
        for text in [
            "::",
            "::ffff:8.8.8.8",
            "::ffff:0.0.0.0",
            "2001:db8::1",
            "2001:4860:4860::8888",
            "fb00::1",
            "fec0::1",
            "ff02::1",
            "::127.0.0.1",
        ] {
            assert_eq!(classify(v6(text)), Public, "{text}");
        }
    }

    #[test]
    fn policy_admits_loopback_then_private_then_named_public_hosts() {
        use AddressClass::*;
        let named = vec!["ctrl.example".to_string(), "8.8.8.8".to_string()];
        assert!(policy_allows(Loopback, HostPolicy::LoopbackOnly, "x", &[]));
        assert!(policy_allows(Loopback, HostPolicy::LoopbackAndPrivate, "x", &[]));
        assert!(!policy_allows(Private, HostPolicy::LoopbackOnly, "x", &[]));
        assert!(policy_allows(Private, HostPolicy::LoopbackAndPrivate, "x", &[]));
        assert!(!policy_allows(Public, HostPolicy::LoopbackAndPrivate, "ctrl.example", &[]));
        assert!(!policy_allows(Public, HostPolicy::LoopbackAndPrivate, "x.ctrl.example", &named));
        assert!(!policy_allows(Public, HostPolicy::LoopbackAndPrivate, "ctrl.example.evil", &named));
        assert!(policy_allows(Public, HostPolicy::LoopbackAndPrivate, "ctrl.example", &named));
        // Fail-closed: LoopbackOnly refuses public hosts even when allowlisted.
        assert!(!policy_allows(Public, HostPolicy::LoopbackOnly, "8.8.8.8", &named));
        assert!(!policy_allows(Public, HostPolicy::LoopbackOnly, "ctrl.example", &named));
    }

    #[test]
    fn allow_list_entries_are_normalized_but_never_guessed() {
        assert_eq!(normalize_allowlist_host("Ctrl.Example").unwrap(), "ctrl.example");
        assert_eq!(normalize_allowlist_host("[::ffff:8.8.8.8]").unwrap(), "::ffff:8.8.8.8");
        assert_eq!(normalize_allowlist_host("8.8.8.8").unwrap(), "8.8.8.8");
        for bad in ["", " 8.8.8.8", "8.8.8.8/x", "*.example.com", "ctrl.example:80", "-x"] {
            assert!(normalize_allowlist_host(bad).is_err(), "accepted {bad:?}");
        }
    }

    #[test]
    fn resolution_refuses_mixed_and_public_answers_without_connecting() {
        // Numeric hosts resolve without a resolver, so these run offline.
        let denied = resolve_checked(
            &endpoint("http://8.8.8.8:80").unwrap(),
            HostPolicy::LoopbackAndPrivate,
            &[],
        )
        .unwrap_err();
        assert_eq!(
            denied,
            ClientError::EndpointDenied {
                host: "8.8.8.8".into(),
                address: Some("8.8.8.8".parse().unwrap())
            }
        );
        let unmapped = endpoint("http://[::ffff:8.8.8.8]:80").unwrap();
        assert!(matches!(
            resolve_checked(&unmapped, HostPolicy::LoopbackAndPrivate, &[]),
            Err(ClientError::EndpointDenied { .. })
        ));
        let allowed = resolve_checked(&unmapped, HostPolicy::LoopbackAndPrivate, &["::ffff:8.8.8.8".into()]).unwrap();
        assert_eq!(allowed[0].port(), 80);
        let local = resolve_checked(
            &endpoint("http://localhost:8080").unwrap(),
            HostPolicy::LoopbackAndPrivate,
            &[],
        )
        .unwrap();
        assert!(
            local.iter().all(|address| address.ip().is_loopback()),
            "localhost must resolve to loopback on a developer machine: {local:?}"
        );
        // Loopback-only policy does not need a resolver to be enforced either.
        assert!(resolve_checked(
            &endpoint("http://192.168.1.2:80").unwrap(),
            HostPolicy::LoopbackOnly,
            &[],
        )
        .is_err());
    }

    #[test]
    fn request_path_is_confined_to_wire_characters() {
        let config = ClientConfig::new("http://127.0.0.1:9", super::super::DeviceToken::new("t").unwrap());
        let endpoint = endpoint("http://127.0.0.1:9").unwrap();
        for path in [
            "",
            "v1/observability",
            "/v1/tasks/a b/approvals",
            "/v1/tasks/a\r\nX-Injected: 1/approvals",
            "/v1/tasks/a%2Fb",
            "/v1/tasks/é",
            "/v1/tasks/a#frag",
            "/v1/tasks/a&b",
        ] {
            let error = exchange(&config, &endpoint, "GET", path, None).unwrap_err();
            assert_eq!(error, ClientError::Protocol("request path contains characters the transport does not send".into()), "{path:?}");
        }
    }

    #[test]
    fn head_and_content_length_parsing_is_strict() {
        assert_eq!(parse_head("HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: 7").unwrap(), (200, Some(7)));
        assert_eq!(parse_head("HTTP/1.1 200").unwrap(), (200, None));
        assert_eq!(parse_head("HTTP/1.0 204 No Content\r\ncontent-length: 0").unwrap(), (204, Some(0)));
        assert_eq!(parse_head("HTTP/1.1 200 OK\r\nContent-Length: 7\r\nContent-Length: 7").unwrap(), (200, Some(7)));
        // Surrounding whitespace is ordinary HTTP; anything inside the digits
        // is not.
        assert_eq!(parse_head("HTTP/1.1 200 OK\r\nContent-Length:  7 ").unwrap(), (200, Some(7)));
        for (head, expected) in [
            ("HTTP/1.1 200 OK\r\nContent-Length: 7\r\nContent-Length: 8", "conflicting Content-Length"),
            ("HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked", "Transfer-Encoding"),
            ("HTTP/1.1 200 OK\r\nContent-Length: 7\r\nTransfer-Encoding: identity", "Transfer-Encoding"),
            ("HTTP/1.1 200 OK\r\nContent-Length: 7 7", "malformed Content-Length"),
            ("HTTP/1.1 200 OK\r\nContent-Length: +7", "malformed Content-Length"),
            ("HTTP/1.1 200 OK\r\nContent-Length: 7, 7", "malformed Content-Length"),
            ("HTTP/1.1 200 OK\r\nContent-Length: -1", "malformed Content-Length"),
            ("HTTP/1.1 200 OK\r\nContent-Length: 99999999999999999999", "malformed Content-Length"),
            ("HTTP/1.1 200 OK\r\nContent-Length:", "malformed Content-Length"),
            ("HTTP/1.1  200 OK", "malformed status line"),
            ("HTTP/2 200 OK", "malformed status line"),
            ("HTTP/1.1 20 OK", "malformed status line"),
            ("HTTP/1.1 2a0 OK", "malformed status line"),
            ("garbage", "malformed status line"),
            ("HTTP/1.1 200 OK\r\nX-Folded-Header", "malformed response header line"),
        ] {
            let error = parse_head(head).unwrap_err();
            assert!(
                matches!(&error, ClientError::Protocol(message) if message.contains(expected)),
                "{head:?}: {error:?}"
            );
        }
    }
}
