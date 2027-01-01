//! The EvoRemote Controller client end to end, against a loopback mock daemon:
//! real sockets and real HTTP/1.1 framing, no Controller process and no
//! network beyond `127.0.0.1`. Everything here goes through the public API.
//!
//! The mock speaks enough of the daemon's dialect to be honest about it: the
//! `Authorization: Bearer …` check, the JSON error envelope
//! `{code, message, operation_id, authoritative_state_required, details,
//! status}`, `Connection: close`, and — when a test asks for it — the ways a
//! reply can go wrong (stall, truncate, hang up, lie about its length).

use std::io::{Read, Write};
use std::net::{Shutdown, TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use eb_api::evoremote::{
    ApiErrorKind, ApprovalId, AttemptId, BatchAnswerItem, BatchItemResult, ClientConfig,
    ClientError, ControllerClient, DeviceToken, HostPolicy, IdempotencyKey, Severity, TaskId,
    TransportKind, MAX_BATCH_APPROVAL_ANSWERS,
};
use serde_json::{Value, json};

const TOKEN: &str = "s3cr3t-device-token-7f3a9c-DO-NOT-PRINT";

/// `GET /v1/observability` as the Controller writes it for a tenant with two
/// pending approvals.
const OBSERVABILITY: &str = r#"{"schema_version":1,"generated_at_unix_ms":1700000000000,"tenant_id":"tenant-a","service":{"incarnation":"inc-1","service_blocked":false},"counters":{"migrations_total":2,"active_migrations":1,"active_tasks":1,"active_executions":1,"migrations_by_phase":{"preparing":1,"resumed":1},"active_uploads":0,"unconsumed_ready_credentials":1,"pending_approvals":2,"unknown_effect_reviews":0,"active_fences":0,"frozen_runners":0,"pending_cancels":0,"dispatches_total":5,"events_total":40,"audits_total":12,"idempotency_records":3,"approval_idempotency_records":1,"tenant_storage_bytes":4096},"quotas":{"active_migrations":{"used":1,"limit":64,"remaining":63,"warn_percent":80},"active_tasks":{"used":1,"limit":64,"remaining":63,"warn_percent":80},"storage_bytes":{"used":4096,"warn_bytes":1048576,"critical_bytes":10485760}},"alerts":[{"code":"approvals_pending","severity":"info","detail":"2 approval(s) waiting for a decision"}]}"#;

const EMPTY_QUEUE: &str = r#"{"task_id":"task-1","attempt_id":null,"count":0,"pending":[]}"#;

fn queue_with(attempt: Option<&str>, ids: &[&str]) -> String {
    let pending: Vec<Value> = ids
        .iter()
        .map(|id| {
            json!({
                "approval_id": id,
                "task_id": "task-1",
                "attempt_id": "attempt-1",
                "execution_epoch": 2,
                "grant_version": 3,
                "scope": {"tool_class": "terminal", "logical_path_prefix": null},
                "description": "run tests",
                "options": [
                    {"option_id": "allow_once", "label": "Allow once", "kind": "allow_once"},
                    {"option_id": "reject_once", "label": "Reject", "kind": "reject_once"}
                ],
                "state": "pending",
                "expires_at_unix_ms": 1700000600000_u64,
                "expired": false,
                "policy_version": 4,
                "policy_digest": null
            })
        })
        .collect();
    json!({
        "task_id": "task-1",
        "attempt_id": attempt,
        "count": pending.len(),
        "pending": pending
    })
    .to_string()
}

fn envelope(status: u16, code: &str, message: &str, authoritative: bool, details: Value) -> String {
    json!({
        "code": code,
        "message": message,
        "operation_id": null,
        "authoritative_state_required": authoritative,
        "details": details,
        "status": status
    })
    .to_string()
}

fn answered(index: usize, approval_id: &str, option_id: &str) -> Value {
    json!({
        "index": index,
        "approval_id": approval_id,
        "ok": true,
        "status": 200,
        "response": {
            "approval_id": approval_id,
            "answered": true,
            "option_id": option_id,
            "state": "approved",
            "decision_kind": "human_answered",
            "lease": null,
            "replayed": false
        }
    })
}

fn rejected(index: usize, approval_id: &str, status: u16, reason: &str) -> Value {
    json!({
        "index": index,
        "approval_id": approval_id,
        "ok": false,
        "status": status,
        "code": "approval_rejected",
        "message": format!("approval answer rejected: reason={reason}"),
        "details": {"reason": reason, "details": null}
    })
}

// ---------------------------------------------------------------------------
// The mock daemon
// ---------------------------------------------------------------------------

#[derive(Clone, Debug)]
struct Recorded {
    method: String,
    target: String,
    headers: Vec<(String, String)>,
    body: Vec<u8>,
}

impl Recorded {
    fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(key, _)| key.eq_ignore_ascii_case(name))
            .map(|(_, value)| value.as_str())
    }

    fn json(&self) -> Value {
        serde_json::from_slice(&self.body).expect("request body is JSON")
    }
}

/// How the mock answers one connection.
#[derive(Clone)]
struct Scripted {
    status: u16,
    extra_headers: String,
    body: Vec<u8>,
    /// Sleep after reading the request, before answering.
    stall: Duration,
    /// Read the request, then close without answering.
    hang_up: bool,
    omit_content_length: bool,
    /// Declare the full body but send only this many bytes, then close.
    truncate_body_to: Option<usize>,
    /// Write these bytes instead of a response.
    raw: Option<Vec<u8>>,
}

impl Scripted {
    fn json(status: u16, body: impl Into<Vec<u8>>) -> Self {
        Self {
            status,
            extra_headers: String::new(),
            body: body.into(),
            stall: Duration::ZERO,
            hang_up: false,
            omit_content_length: false,
            truncate_body_to: None,
            raw: None,
        }
    }

    fn stalled(duration: Duration) -> Self {
        Self {
            status: 200,
            extra_headers: String::new(),
            body: Vec::new(),
            stall: duration,
            hang_up: true,
            omit_content_length: false,
            truncate_body_to: None,
            raw: None,
        }
    }

    fn hanging_up() -> Self {
        Self::stalled(Duration::ZERO)
    }

    fn raw(raw: &[u8]) -> Self {
        Self {
            raw: Some(raw.to_vec()),
            ..Self::json(200, Vec::new())
        }
    }
}

type Responder = Arc<Mutex<Box<dyn FnMut(&Recorded) -> Scripted + Send>>>;

struct Mock {
    base_url: String,
    requests: Arc<Mutex<Vec<Recorded>>>,
    stop: Arc<AtomicBool>,
    handle: Option<JoinHandle<()>>,
}

impl Mock {
    fn start_on(
        bind: &str,
        responder: impl FnMut(&Recorded) -> Scripted + Send + 'static,
    ) -> std::io::Result<Self> {
        let listener = TcpListener::bind(bind)?;
        let address = listener.local_addr()?;
        let requests = Arc::new(Mutex::new(Vec::new()));
        let responder: Responder = Arc::new(Mutex::new(Box::new(responder)));
        let stop = Arc::new(AtomicBool::new(false));
        let thread_requests = requests.clone();
        let thread_responder = responder.clone();
        let thread_stop = stop.clone();
        let handle = thread::spawn(move || {
            while !thread_stop.load(Ordering::SeqCst) {
                let (stream, _) = match listener.accept() {
                    Ok(accepted) => accepted,
                    Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
                    Err(_) => break,
                };
                let _ = stream.set_nonblocking(false);
                let _ = stream.set_nodelay(true);
                // One thread per connection, so a stalled reply never holds
                // up the next request.
                let requests = thread_requests.clone();
                let responder = thread_responder.clone();
                thread::spawn(move || serve(stream, responder, requests));
            }
        });
        Ok(Self {
            base_url: format!("http://{address}"),
            requests,
            stop,
            handle: Some(handle),
        })
    }

    fn start(responder: impl FnMut(&Recorded) -> Scripted + Send + 'static) -> Self {
        Self::start_on("127.0.0.1:0", responder).expect("bind mock daemon")
    }

    /// A mock that answers `observability` when the bearer token is right and
    /// the daemon's own 401 envelope when it is not.
    fn authenticating() -> Self {
        Self::start(move |request| {
            if request.header("authorization") != Some(&format!("Bearer {TOKEN}")) {
                Scripted::json(
                    401,
                    envelope(
                        401,
                        "unauthenticated",
                        "unknown device credential",
                        false,
                        json!({}),
                    ),
                )
            } else {
                Scripted::json(200, OBSERVABILITY)
            }
        })
    }

    fn address(&self) -> String {
        self.base_url.trim_start_matches("http://").to_string()
    }

    fn request_count(&self) -> usize {
        self.requests.lock().unwrap().len()
    }

    fn request(&self, index: usize) -> Recorded {
        self.requests.lock().unwrap()[index].clone()
    }
}

impl Drop for Mock {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        // Unblock the accept loop; the loop checks the stop flag first and
        // never serves this ping.
        let _ = TcpStream::connect(self.address());
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

fn serve(mut stream: TcpStream, responder: Responder, requests: Arc<Mutex<Vec<Recorded>>>) {
    let _ = stream.set_read_timeout(Some(Duration::from_secs(10)));
    let _ = stream.set_write_timeout(Some(Duration::from_secs(10)));
    let request = match read_request(&mut stream) {
        Ok(request) => request,
        Err(_) => return,
    };
    let scripted = {
        let mut responder = responder.lock().unwrap();
        responder(&request)
    };
    requests.lock().unwrap().push(request);
    if !scripted.stall.is_zero() {
        thread::sleep(scripted.stall);
    }
    if scripted.hang_up {
        let _ = stream.shutdown(Shutdown::Both);
        return;
    }
    if let Some(raw) = scripted.raw {
        let _ = stream.write_all(&raw);
        let _ = stream.shutdown(Shutdown::Both);
        return;
    }
    let declared = scripted.body.len();
    let mut body = scripted.body;
    if let Some(keep) = scripted.truncate_body_to {
        body.truncate(keep);
    }
    let mut head = format!(
        "HTTP/1.1 {} {}\r\nContent-Type: application/json\r\n{}",
        scripted.status,
        reason(scripted.status),
        scripted.extra_headers
    );
    if !scripted.omit_content_length {
        head.push_str(&format!("Content-Length: {declared}\r\n"));
    }
    head.push_str("Connection: close\r\n\r\n");
    let _ = stream.write_all(head.as_bytes());
    let _ = stream.write_all(&body);
    let _ = stream.flush();
    let _ = stream.shutdown(Shutdown::Both);
}

fn reason(status: u16) -> &'static str {
    match status {
        200 => "OK",
        302 => "Found",
        400 => "Bad Request",
        401 => "Unauthorized",
        403 => "Forbidden",
        404 => "Not Found",
        409 => "Conflict",
        429 => "Too Many Requests",
        503 => "Service Unavailable",
        _ => "Error",
    }
}

fn read_request(stream: &mut TcpStream) -> std::io::Result<Recorded> {
    let mut buffer = Vec::new();
    let mut scratch = [0u8; 4096];
    let header_end = loop {
        if let Some(position) = buffer.windows(4).position(|w| w == b"\r\n\r\n") {
            break position;
        }
        if buffer.len() > 64 * 1024 {
            return Err(std::io::Error::new(std::io::ErrorKind::InvalidData, "headers"));
        }
        let read = stream.read(&mut scratch)?;
        if read == 0 {
            return Err(std::io::Error::new(std::io::ErrorKind::UnexpectedEof, "headers"));
        }
        buffer.extend_from_slice(&scratch[..read]);
    };
    let text = String::from_utf8(buffer[..header_end].to_vec())
        .map_err(|_| std::io::Error::new(std::io::ErrorKind::InvalidData, "headers are not UTF-8"))?;
    let mut lines = text.split("\r\n");
    let mut request_line = lines.next().unwrap_or("").split_whitespace();
    let method = request_line.next().unwrap_or("").to_string();
    let target = request_line.next().unwrap_or("").to_string();
    let headers: Vec<(String, String)> = lines
        .filter_map(|line| line.split_once(':'))
        .map(|(name, value)| (name.trim().to_string(), value.trim().to_string()))
        .collect();
    let content_length: usize = headers
        .iter()
        .find(|(name, _)| name.eq_ignore_ascii_case("content-length"))
        .and_then(|(_, value)| value.parse().ok())
        .unwrap_or(0);
    let mut body = buffer[header_end + 4..].to_vec();
    while body.len() < content_length {
        let read = stream.read(&mut scratch)?;
        if read == 0 {
            return Err(std::io::Error::new(std::io::ErrorKind::UnexpectedEof, "body"));
        }
        body.extend_from_slice(&scratch[..read]);
    }
    body.truncate(content_length);
    Ok(Recorded {
        method,
        target,
        headers,
        body,
    })
}

// ---------------------------------------------------------------------------
// Helpers
// ---------------------------------------------------------------------------

fn make_client(base_url: &str) -> ControllerClient {
    ControllerClient::new(ClientConfig::new(base_url, DeviceToken::new(TOKEN).unwrap()))
        .expect("client")
}

fn answer(approval_id: &str, option_id: &str, key: &str) -> BatchAnswerItem {
    BatchAnswerItem::new(
        ApprovalId::new(approval_id).unwrap(),
        option_id,
        2,
        AttemptId::new("attempt-1").unwrap(),
        3,
        IdempotencyKey::new(key).unwrap(),
    )
    .unwrap()
}

/// A loopback address that accepted connections a moment ago and now refuses.
fn dead_endpoint() -> String {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let address = listener.local_addr().unwrap();
    drop(listener);
    format!("http://{address}")
}

fn assert_no_token(error: &ClientError) {
    for shown in [format!("{error}"), format!("{error:?}"), error.code().into()] {
        assert!(!shown.contains(TOKEN), "token leaked: {shown}");
        assert!(!shown.contains("s3cr3t"), "token leaked: {shown}");
    }
}

fn assert_transport(error: ClientError, kind: TransportKind, request_sent: bool) {
    let ClientError::Transport(transport) = &error else {
        panic!("unexpected error {error:?}")
    };
    assert_eq!(transport.kind, kind, "{error:?}");
    assert_eq!(transport.request_sent, request_sent, "{error:?}");
    assert_eq!(error.outcome_unknown(), request_sent, "{error:?}");
    assert_eq!(error.code(), "transport_error");
    assert_no_token(&error);
}

// ---------------------------------------------------------------------------
// Observability
// ---------------------------------------------------------------------------

#[test]
fn observability_round_trips_against_a_loopback_mock() {
    let mock = Mock::authenticating();
    let client = make_client(&mock.base_url);
    let snapshot = client.observability().expect("snapshot");
    assert_eq!(snapshot.schema_version, 1);
    assert_eq!(snapshot.tenant_id.as_str(), "tenant-a");
    assert_eq!(snapshot.counters.pending_approvals, 2);
    assert_eq!(snapshot.quotas.active_tasks.remaining, 63);
    assert_eq!(snapshot.alerts[0].severity, Severity::Info);

    let request = mock.request(0);
    assert_eq!(mock.request_count(), 1);
    assert_eq!(request.method, "GET");
    assert_eq!(request.target, "/v1/observability");
    assert_eq!(request.header("authorization"), Some(&format!("Bearer {TOKEN}")[..]));
    assert_eq!(request.header("host"), Some(&mock.address()[..]));
    assert_eq!(request.header("connection"), Some("close"));
    assert_eq!(request.header("accept"), Some("application/json"));
    assert_eq!(request.header("content-length"), Some("0"));
    assert!(request.body.is_empty());
    // One bearer credential, one place: no cookie, no query, no userinfo.
    assert_eq!(
        request.headers.iter().filter(|(name, _)| name.eq_ignore_ascii_case("authorization")).count(),
        1
    );
    assert!(!request.target.contains(TOKEN));
}

#[test]
fn observability_maps_http_statuses_to_structured_errors() {
    let cases: Vec<(u16, &str, String, ApiErrorKind, bool)> = vec![
        (
            401,
            "unauthenticated",
            envelope(401, "unauthenticated", "unknown device credential", false, json!({})),
            ApiErrorKind::Unauthenticated,
            false,
        ),
        (
            403,
            "forbidden",
            envelope(403, "forbidden", "device is not permitted to read observability", false, json!({})),
            ApiErrorKind::Forbidden,
            false,
        ),
        (
            404,
            "route_not_found",
            envelope(404, "route_not_found", "no route for GET /v1/observability", false, json!({})),
            ApiErrorKind::NotFound,
            false,
        ),
        (
            429,
            "quota_exceeded",
            envelope(
                429,
                "quota_exceeded",
                "tenant active migration quota exceeded (4/4)",
                false,
                json!({"scope": "active_migrations", "used": 4, "limit": 4}),
            ),
            ApiErrorKind::RateLimited,
            false,
        ),
        (
            500,
            "internal",
            envelope(500, "internal", "unexpected failure", false, json!({})),
            ApiErrorKind::ServerError,
            false,
        ),
        (
            503,
            "service_blocked",
            envelope(503, "service_blocked", "controller is explicitly blocked", true, json!({"blocked": true})),
            ApiErrorKind::Blocked,
            true,
        ),
    ];
    for (status, code, body, kind, unknown) in &cases {
        let scripted = body.clone();
        let status = *status;
        let mock = Mock::start(move |_| Scripted::json(status, scripted.clone()));
        let error = make_client(&mock.base_url).observability().err().unwrap_or_else(|| panic!("accepted {status}"));
        let ClientError::Api(api) = &error else { panic!("{error:?}") };
        assert_eq!(api.http_status, status, "{error}");
        assert_eq!(api.code, *code, "{error}");
        assert!(api.envelope_is_valid(), "{error}");
        assert_eq!(api.kind(), *kind, "{error}");
        assert_eq!(error.outcome_unknown(), *unknown, "{error}");
        assert_eq!(error.code(), "api_error");
        assert_no_token(&error);
    }
    // The quota details survive, so the caller can say which quota is full.
    let quota = cases[3].2.clone();
    let mock = Mock::start(move |_| Scripted::json(429, quota.clone()));
    let error = make_client(&mock.base_url).observability().unwrap_err();
    assert_eq!(error.api().unwrap().details["scope"], "active_migrations");
    assert_eq!(error.api().unwrap().details["used"], 4);
    // A non-envelope 5xx (a proxy's HTML page) is the bare status, and for a
    // 5xx that leaves the state in question.
    let mock = Mock::start(|_| Scripted::json(502, "<html>Bad gateway</html>"));
    let error = make_client(&mock.base_url).observability().unwrap_err();
    let api = error.api().unwrap();
    assert_eq!(api.http_status, 502);
    assert_eq!(api.kind(), ApiErrorKind::ServerError);
    assert!(!api.envelope_is_valid());
    assert!(error.outcome_unknown());
    assert!(error.to_string().contains("without a Controller error envelope"), "{error}");
    assert_no_token(&error);
}

#[test]
fn redirects_are_never_followed_so_the_token_stays_home() {
    let decoy = Mock::start(|_| Scripted::json(200, OBSERVABILITY));
    let decoy_address = decoy.address();
    let mock = Mock::start(move |_| Scripted {
        extra_headers: format!("Location: http://{decoy_address}/v1/observability\r\n"),
        ..Scripted::json(302, "")
    });
    let error = make_client(&mock.base_url).observability().unwrap_err();
    assert_eq!(error.api().unwrap().kind(), ApiErrorKind::Redirected);
    assert_eq!(error.api().unwrap().http_status, 302);
    assert_eq!(mock.request_count(), 1);
    // The redirect target never saw the device — nor its credential.
    thread::sleep(Duration::from_millis(100));
    assert_eq!(decoy.request_count(), 0);
    assert_no_token(&error);
}

#[test]
fn observability_refuses_malformed_and_oversized_responses() {
    struct Case {
        name: &'static str,
        scripted: Scripted,
        limit: Option<usize>,
        check: Box<dyn Fn(&ClientError)>,
    }
    let protocol = |expected: &'static str| {
        Box::new(move |error: &ClientError| {
            assert!(
                matches!(error, ClientError::Protocol(message) if message.contains(expected)),
                "{error:?}"
            );
            assert!(error.outcome_unknown(), "{error:?}");
        }) as Box<dyn Fn(&ClientError)>
    };
    let too_large = |section: &'static str, limit: usize| {
        Box::new(move |error: &ClientError| {
            assert_eq!(
                error,
                &ClientError::ResponseTooLarge { section, limit },
                "{error:?}"
            );
            assert!(error.outcome_unknown(), "{error:?}");
        }) as Box<dyn Fn(&ClientError)>
    };
    let cases = vec![
        Case {
            name: "empty body",
            scripted: Scripted::json(200, ""),
            limit: None,
            check: protocol("malformed at byte 0"),
        },
        Case {
            name: "not JSON",
            scripted: Scripted::json(200, "<html>login</html>"),
            limit: None,
            check: protocol("malformed"),
        },
        Case {
            name: "truncated JSON",
            scripted: Scripted::json(200, &OBSERVABILITY[..OBSERVABILITY.len() / 2]),
            limit: None,
            check: protocol("malformed"),
        },
        Case {
            name: "trailing document",
            scripted: Scripted::json(200, format!("{OBSERVABILITY} null")),
            limit: None,
            check: protocol("trailing data"),
        },
        Case {
            name: "unknown field",
            scripted: Scripted::json(200, OBSERVABILITY.replacen(r#""alerts":[{"code":"approvals_pending","severity":"info""#, r#""alerts":[{"code":"approvals_pending","host":"10.0.0.5","severity":"info""#, 1)),
            limit: None,
            check: protocol("unknown field `host`"),
        },
        Case {
            name: "missing field",
            scripted: Scripted::json(200, OBSERVABILITY.replacen(r#""service":{"incarnation":"inc-1","service_blocked":false},"#, "", 1)),
            limit: None,
            check: protocol("missing field `service`"),
        },
        Case {
            name: "wrong type for a known field",
            scripted: Scripted::json(200, OBSERVABILITY.replacen(r#""pending_approvals":2"#, r#""pending_approvals":"2""#, 1)),
            limit: None,
            check: protocol("invalid type"),
        },
        Case {
            name: "negative counter",
            scripted: Scripted::json(200, OBSERVABILITY.replacen(r#""active_tasks":1,"active_executions""#, r#""active_tasks":-1,"active_executions""#, 1)),
            limit: None,
            check: protocol("invalid value"),
        },
        Case {
            name: "repeated key",
            scripted: Scripted::json(200, OBSERVABILITY.replacen(r#""service_blocked":false}"#, r#""service_blocked":false,"service_blocked":true}"#, 1)),
            limit: None,
            check: protocol("repeats the object key \"service_blocked\""),
        },
        Case {
            name: "future schema",
            scripted: Scripted::json(200, OBSERVABILITY.replacen(r#""schema_version":1,"generated_at"#, r#""schema_version":2,"generated_at"#, 1)),
            limit: None,
            check: Box::new(|error: &ClientError| {
                assert_eq!(
                    error,
                    &ClientError::UnsupportedSchema {
                        document: "observability",
                        observed: 2
                    }
                );
            }),
        },
        Case {
            name: "declared body over the ceiling",
            scripted: Scripted::json(200, vec![b' '; 4096]),
            limit: Some(1024),
            check: too_large("body", 1024),
        },
        Case {
            name: "streamed body over the ceiling",
            scripted: Scripted {
                omit_content_length: true,
                ..Scripted::json(200, vec![b' '; 4096])
            },
            limit: Some(1024),
            check: too_large("body", 1024),
        },
        Case {
            name: "headers over the ceiling",
            scripted: Scripted {
                extra_headers: format!("X-Pad: {}\r\n", "a".repeat(20_000)),
                ..Scripted::json(200, OBSERVABILITY)
            },
            limit: None,
            check: too_large("headers", 16 * 1024),
        },
        Case {
            name: "a body that lies about its length",
            scripted: Scripted {
                truncate_body_to: Some(10),
                ..Scripted::json(200, OBSERVABILITY)
            },
            limit: None,
            check: Box::new(|error: &ClientError| {
                assert_transport(error.clone(), TransportKind::Closed, true);
            }),
        },
    ];
    for case in cases {
        let scripted = case.scripted;
        let mock = Mock::start(move |_| scripted.clone());
        let mut config = ClientConfig::new(&mock.base_url, DeviceToken::new(TOKEN).unwrap());
        if let Some(limit) = case.limit {
            config = config.with_max_response_bytes(limit);
        }
        let client = ControllerClient::new(config).unwrap();
        let error = client
            .observability()
            .err()
            .unwrap_or_else(|| panic!("{}: accepted", case.name));
        (case.check)(&error);
        assert_no_token(&error);
    }
    // A body exactly at the ceiling is fine.
    let body = OBSERVABILITY.to_string();
    let ceiling = body.len();
    let mock = Mock::start(move |_| Scripted::json(200, body.clone()));
    let client = ControllerClient::new(
        ClientConfig::new(&mock.base_url, DeviceToken::new(TOKEN).unwrap())
            .with_max_response_bytes(ceiling),
    )
    .unwrap();
    assert!(client.observability().is_ok());
}

#[test]
fn bad_http_framing_is_a_protocol_error_not_a_guess() {
    struct Case {
        name: &'static str,
        scripted: Scripted,
        expected: &'static str,
    }
    let cases = vec![
        Case {
            name: "chunked",
            scripted: Scripted {
                extra_headers: "Transfer-Encoding: chunked\r\n".into(),
                ..Scripted::json(200, OBSERVABILITY)
            },
            expected: "Transfer-Encoding",
        },
        Case {
            name: "conflicting lengths",
            scripted: Scripted {
                extra_headers: "Content-Length: 7\r\n".into(),
                ..Scripted::json(200, OBSERVABILITY)
            },
            expected: "conflicting Content-Length",
        },
        Case {
            name: "garbage status line",
            scripted: Scripted::raw(b"HTTP/1.1 twenty OK\r\nContent-Length: 2\r\n\r\n{}"),
            expected: "malformed status line",
        },
        Case {
            name: "HTTP/2 status line",
            scripted: Scripted::raw(b"HTTP/2 200\r\nContent-Length: 2\r\n\r\n{}"),
            expected: "malformed status line",
        },
        Case {
            name: "non-numeric length",
            scripted: Scripted::raw(b"HTTP/1.1 200 OK\r\nContent-Length: +2\r\n\r\n{}"),
            expected: "malformed Content-Length",
        },
        Case {
            name: "header without a colon",
            scripted: Scripted::raw(b"HTTP/1.1 200 OK\r\nX-Broken\r\nContent-Length: 2\r\n\r\n{}"),
            expected: "malformed response header line",
        },
    ];
    for case in cases {
        let scripted = case.scripted;
        let mock = Mock::start(move |_| scripted.clone());
        let error = make_client(&mock.base_url)
            .observability()
            .err()
            .unwrap_or_else(|| panic!("{}: accepted", case.name));
        assert!(
            matches!(&error, ClientError::Protocol(message) if message.contains(case.expected)),
            "{}: {error:?}",
            case.name
        );
        assert_no_token(&error);
    }
}

#[test]
fn timeouts_and_dead_connections_are_bounded_and_reported() {
    // An I/O timeout: the daemon reads the request and stalls.
    let mock = Mock::start(|_| Scripted::stalled(Duration::from_secs(5)));
    let client = ControllerClient::new(
        ClientConfig::new(&mock.base_url, DeviceToken::new(TOKEN).unwrap())
            .with_io_timeout(Duration::from_millis(300)),
    )
    .unwrap();
    let started = Instant::now();
    let error = client.observability().unwrap_err();
    assert_transport(error, TransportKind::TimedOut, true);
    assert!(started.elapsed() < Duration::from_secs(3), "{:?}", started.elapsed());

    // The total deadline binds even when the I/O timeout is generous: every
    // read gets the smaller of the two.
    let mock = Mock::start(|_| Scripted::stalled(Duration::from_secs(5)));
    let client = ControllerClient::new(
        ClientConfig::new(&mock.base_url, DeviceToken::new(TOKEN).unwrap())
            .with_io_timeout(Duration::from_secs(10))
            .with_total_timeout(Duration::from_millis(400)),
    )
    .unwrap();
    let started = Instant::now();
    let error = client.observability().unwrap_err();
    assert_transport(error, TransportKind::TimedOut, true);
    assert!(started.elapsed() < Duration::from_secs(3), "{:?}", started.elapsed());

    // The daemon hangs up after reading the request: the outcome of a write
    // would be unknown.
    let mock = Mock::start(|_| Scripted::hanging_up());
    let error = make_client(&mock.base_url).observability().unwrap_err();
    assert_transport(error, TransportKind::Closed, true);
    assert_eq!(mock.request_count(), 1);

    // Nothing listening: refused before anything was sent.
    let error = make_client(&dead_endpoint()).observability().unwrap_err();
    assert_transport(error, TransportKind::Connect, false);

    // A name that does not resolve is reported before anything is sent.
    // (A resolver that hijacks NXDOMAIN can only turn this into an
    // endpoint-denied refusal or a connection failure — never a request.)
    let error = make_client("http://evobuddy-nonexistent-controller.invalid:1")
        .observability()
        .unwrap_err();
    assert!(!error.outcome_unknown(), "{error:?}");
    assert!(matches!(
        error,
        ClientError::Transport(eb_api::evoremote::TransportError { request_sent: false, .. })
            | ClientError::EndpointDenied { .. }
    ));
    assert_no_token(&error);
}

// ---------------------------------------------------------------------------
// Pending approvals
// ---------------------------------------------------------------------------

#[test]
fn pending_approvals_distinguish_empty_filtered_missing_and_malformed() {
    // An empty queue is a queue.
    let mock = Mock::start(move |request: &Recorded| {
        if request.target.contains("attempt-1") {
            Scripted::json(200, queue_with(Some("attempt-1"), &["ap-1", "ap-2"]))
        } else if request.target.contains("attempt-9") {
            Scripted::json(200, queue_with(Some("attempt-9"), &[]))
        } else {
            Scripted::json(200, EMPTY_QUEUE)
        }
    });
    let client = make_client(&mock.base_url);
    let task = TaskId::new("task-1").unwrap();

    let queue = client.pending_approvals(&task, None).unwrap();
    assert!(queue.is_empty());
    assert_eq!(queue.count, 0);
    assert_eq!(mock.request(0).target, "/v1/tasks/task-1/approvals");
    assert_eq!(mock.request(0).method, "GET");

    // The attempt filter goes on the query string, byte for byte.
    let attempt = AttemptId::new("attempt-1").unwrap();
    let queue = client.pending_approvals(&task, Some(&attempt)).unwrap();
    assert_eq!(mock.request(1).target, "/v1/tasks/task-1/approvals?attempt_id=attempt-1");
    assert_eq!(queue.count, 2);
    assert_eq!(queue.attempt_id.as_ref(), Some(&attempt));
    assert_eq!(queue.pending[1].approval_id.as_str(), "ap-2");
    assert_eq!(queue.pending[0].execution_epoch, 2);
    assert_eq!(queue.pending[0].grant_version, 3);
    assert_eq!(queue.pending[0].options[1].option_id, "reject_once");
    assert_eq!(queue.pending[0].policy_version, Some(4));

    let other = AttemptId::new("attempt-9").unwrap();
    let queue = client.pending_approvals(&task, Some(&other)).unwrap();
    assert!(queue.is_empty());
    assert_eq!(queue.attempt_id, Some(other));

    // Wire ids cannot carry a path, a space or a query. Such a value cannot
    // be made into a `TaskId`, so it cannot reach the call site at all.
    for bad in ["../audit", "task-1?attempt_id=x", "task 1", "", "task\n1"] {
        let before = mock.request_count();
        let error = TaskId::new(bad).unwrap_err();
        assert!(matches!(error, ClientError::InvalidInput(_)), "{error:?}");
        assert_eq!(mock.request_count(), before, "{bad:?} reached the wire");
    }

    // Another tenant's task is 404 — an error, never an empty queue.
    let missing = Mock::start(|_| {
        Scripted::json(
            404,
            envelope(404, "task_not_found", "task not found", false, json!({})),
        )
    });
    let error = make_client(&missing.base_url).pending_approvals(&task, None).unwrap_err();
    assert_eq!(error.api().unwrap().kind(), ApiErrorKind::NotFound);
    assert_eq!(error.api().unwrap().code, "task_not_found");
    assert!(!error.outcome_unknown());
    assert_no_token(&error);

    // A 401 is 401.
    let unauthorized = Mock::start(|_| {
        Scripted::json(
            401,
            envelope(401, "unauthenticated", "missing bearer credential", false, json!({})),
        )
    });
    let error = make_client(&unauthorized.base_url).pending_approvals(&task, None).unwrap_err();
    assert_eq!(error.api().unwrap().kind(), ApiErrorKind::Unauthenticated);

    // Malformed queues are errors, not empty queues either.
    struct Case {
        name: &'static str,
        body: String,
        expected: &'static str,
    }
    let cases = vec![
        Case { name: "empty body", body: String::new(), expected: "malformed" },
        Case { name: "not JSON", body: "<html>".into(), expected: "malformed" },
        Case {
            name: "count disagrees",
            body: queue_with(None, &["ap-1"]).replacen(r#""count":1"#, r#""count":2"#, 1),
            expected: "count 2 disagrees with 1 entries",
        },
        Case {
            name: "another task",
            body: {
                let mut value: Value = serde_json::from_str(&queue_with(None, &["ap-1"])).unwrap();
                value["task_id"] = json!("task-9");
                value.to_string()
            },
            expected: "not the requested",
        },
        Case {
            name: "unrequested filter",
            body: queue_with(Some("attempt-1"), &["ap-1"]),
            expected: "different attempt",
        },
        Case {
            name: "unknown field",
            body: EMPTY_QUEUE.replacen("{", r#"{"tenant_id":"tenant-a","#, 1),
            expected: "unknown field `tenant_id`",
        },
        Case {
            name: "repeated key",
            body: EMPTY_QUEUE.replacen(r#""count":0"#, r#""count":0,"count":0"#, 1),
            expected: "repeats the object key",
        },
        Case {
            name: "entry not pending",
            body: queue_with(None, &["ap-1"]).replacen(r#""state":"pending""#, r#""state":"approved""#, 1),
            expected: "in state",
        },
        Case {
            name: "bad approval id",
            body: queue_with(None, &["bad/id"]),
            expected: "does not match",
        },
    ];
    for case in cases {
        let body = case.body;
        let mock = Mock::start(move |_| Scripted::json(200, body.clone()));
        let error = make_client(&mock.base_url)
            .pending_approvals(&task, None)
            .err()
            .unwrap_or_else(|| panic!("{}: accepted", case.name));
        assert!(
            matches!(&error, ClientError::Protocol(message) if message.contains(case.expected)),
            "{}: {error:?}",
            case.name
        );
        assert_no_token(&error);
    }
}

// ---------------------------------------------------------------------------
// Batch answer
// ---------------------------------------------------------------------------

#[test]
fn batch_answer_keeps_partial_failures_and_passes_every_field_through() {
    let mock = Mock::start(move |_| {
        Scripted::json(
            200,
            json!({
                "task_id": "task-1",
                "total": 3,
                "succeeded": 2,
                "failed": 1,
                "results": [
                    answered(0, "ap-1", "allow_once"),
                    rejected(1, "ap-2", 409, "stale_epoch"),
                    answered(2, "ap-3", "reject_once")
                ]
            })
            .to_string(),
        )
    });
    let client = make_client(&mock.base_url);
    let task = TaskId::new("task-1").unwrap();
    let outcome = client
        .batch_answer_approvals(
            &task,
            vec![
                answer("ap-1", "allow_once", "batch-k1"),
                answer("ap-2", "allow_once", "batch-k2"),
                answer("ap-3", "reject_once", "batch-k3"),
            ],
        )
        .expect("batch outcome");

    // Two applied, one refused — and the refusal is kept, in order.
    assert_eq!(outcome.total(), 3);
    assert_eq!(outcome.succeeded(), 2);
    assert_eq!(outcome.failed(), 1);
    assert!(!outcome.is_fully_succeeded());
    assert!(matches!(outcome.result(0), Some(BatchItemResult::Answered { index: 0, .. })));
    match outcome.result(1) {
        Some(BatchItemResult::Rejected { index, approval_id, error }) => {
            assert_eq!(*index, 1);
            assert_eq!(approval_id.as_str(), "ap-2");
            assert_eq!(error.status, 409);
            assert_eq!(error.code, "approval_rejected");
            assert_eq!(error.reason(), Some("stale_epoch"));
            assert_eq!(error.details["reason"], "stale_epoch");
        }
        other => panic!("unexpected {other:?}"),
    }
    assert!(matches!(outcome.result(2), Some(BatchItemResult::Answered { .. })));
    // Only `ap-2` is still worth deciding.
    let still_open: Vec<_> = outcome.rejected().map(|(_, approval_id, _)| approval_id.as_str()).collect();
    assert_eq!(still_open, vec!["ap-2"]);

    // The wire request: envelope bound to the path's task, no batch-level
    // key, every item field passed through exactly as submitted.
    assert_eq!(mock.request_count(), 1);
    let request = mock.request(0);
    assert_eq!(request.method, "POST");
    assert_eq!(request.target, "/v1/tasks/task-1/approvals/batch-answer");
    assert_eq!(request.header("authorization"), Some(&format!("Bearer {TOKEN}")[..]));
    assert_eq!(request.header("content-type"), Some("application/json"));
    let content_length = request.body.len().to_string();
    assert_eq!(request.header("content-length"), Some(content_length.as_str()));
    let body = request.json();
    let object = body.as_object().unwrap();
    assert_eq!(object.len(), 9, "{body}");
    assert_eq!(body["protocol_version"], 1);
    assert_eq!(body["task_id"], "task-1");
    assert_eq!(body["idempotency_key"], Value::Null);
    assert_eq!(body["execution_id"], Value::Null);
    assert_eq!(body["migration_id"], Value::Null);
    assert_eq!(body["execution_epoch"], Value::Null);
    assert_eq!(body["expected_state_version"], Value::Null);
    assert!(eb_api::evoremote::is_valid_wire_id(body["request_id"].as_str().unwrap()));
    assert_eq!(
        body["body"],
        json!({"answers": [
            {"approval_id": "ap-1", "option_id": "allow_once", "execution_epoch": 2, "attempt_id": "attempt-1", "grant_version": 3, "idempotency_key": "batch-k1"},
            {"approval_id": "ap-2", "option_id": "allow_once", "execution_epoch": 2, "attempt_id": "attempt-1", "grant_version": 3, "idempotency_key": "batch-k2"},
            {"approval_id": "ap-3", "option_id": "reject_once", "execution_epoch": 2, "attempt_id": "attempt-1", "grant_version": 3, "idempotency_key": "batch-k3"}
        ]})
    );
}

#[test]
fn batch_answer_replays_report_the_replayed_decision() {
    // An exact replay (same keys) comes back with the same per-item outcomes;
    // the client reads it like any other batch.
    let mock = Mock::start(|_| {
        Scripted::json(
            200,
            json!({
                "task_id": "task-1",
                "total": 2,
                "succeeded": 2,
                "failed": 0,
                "results": [
                    answered(0, "ap-1", "allow_once"),
                    answered(1, "ap-2", "reject_once")
                ]
            })
            .to_string(),
        )
    });
    let client = make_client(&mock.base_url);
    let task = TaskId::new("task-1").unwrap();
    let answers = || vec![answer("ap-1", "allow_once", "k-1"), answer("ap-2", "reject_once", "k-2")];
    let first = client.batch_answer_approvals(&task, answers()).unwrap();
    let replay = client.batch_answer_approvals(&task, answers()).unwrap();
    assert!(first.is_fully_succeeded());
    assert_eq!(replay, first);
    assert_eq!(mock.request_count(), 2);
    // The answers are byte-for-byte the same; only the tracing id differs,
    // because a request id is not a dedup key — the items' keys are.
    assert_eq!(mock.request(0).json()["body"], mock.request(1).json()["body"]);
    assert_ne!(mock.request(0).json()["request_id"], mock.request(1).json()["request_id"]);
}

#[test]
fn batch_answer_refuses_oversized_batches_before_sending_anything() {
    let mock = Mock::authenticating();
    let client = make_client(&mock.base_url);
    let task = TaskId::new("task-1").unwrap();
    let many: Vec<BatchAnswerItem> = (0..=MAX_BATCH_APPROVAL_ANSWERS)
        .map(|index| answer("ap-1", "allow_once", &format!("k-{index}")))
        .collect();
    assert_eq!(many.len(), 65);
    let error = client
        .batch_answer_approvals(&task, many.clone())
        .unwrap_err();
    assert_eq!(
        error,
        ClientError::BatchTooLarge {
            count: 65,
            max: MAX_BATCH_APPROVAL_ANSWERS
        }
    );
    assert_eq!(error.code(), "batch_too_large");
    assert!(!error.outcome_unknown());
    assert!(error.api().is_none());
    assert_eq!(mock.request_count(), 0, "an oversized batch reached the wire");
    assert_no_token(&error);

    // 64 is the ceiling and goes through (the mock answers observability
    // JSON for a good token, which is not a batch response — so the call
    // fails as a protocol error *after* one request, which is the point).
    let exactly: Vec<BatchAnswerItem> = many[..MAX_BATCH_APPROVAL_ANSWERS].to_vec();
    let error = client.batch_answer_approvals(&task, exactly).unwrap_err();
    assert!(matches!(error, ClientError::Protocol(_)), "{error:?}");
    assert_eq!(mock.request_count(), 1);
    let sent = mock.request(0).json();
    assert_eq!(sent["body"]["answers"].as_array().unwrap().len(), 64);
    assert_eq!(sent["body"]["answers"][64 - 1]["idempotency_key"], "k-63");
}

#[test]
fn batch_answer_maps_batch_level_failures() {
    let task = TaskId::new("task-1").unwrap();
    let answers = || vec![answer("ap-1", "allow_once", "k-1"), answer("ap-2", "allow_once", "k-2")];

    // The Controller's own size check (a lower ceiling than ours, one day).
    let mock = Mock::start(|_| {
        Scripted::json(
            400,
            envelope(
                400,
                "batch_too_large",
                "batch contains 65 answers, maximum is 64",
                false,
                json!({"count": 65, "max_batch_size": 64}),
            ),
        )
    });
    let error = make_client(&mock.base_url).batch_answer_approvals(&task, answers()).unwrap_err();
    assert_eq!(error.api().unwrap().kind(), ApiErrorKind::BatchTooLarge);
    assert!(!error.outcome_unknown());
    assert_eq!(error.api().unwrap().details["max_batch_size"], 64);

    // Another tenant's task.
    let mock = Mock::start(|_| {
        Scripted::json(404, envelope(404, "task_not_found", "task not found", false, json!({})))
    });
    let error = make_client(&mock.base_url).batch_answer_approvals(&task, answers()).unwrap_err();
    assert_eq!(error.api().unwrap().kind(), ApiErrorKind::NotFound);
    assert!(!error.outcome_unknown());

    // Rate limited.
    let mock = Mock::start(|_| {
        Scripted::json(429, envelope(429, "rate_limited", "slow down", false, json!({"retry_after_ms": 1000})))
    });
    let error = make_client(&mock.base_url).batch_answer_approvals(&task, answers()).unwrap_err();
    assert_eq!(error.api().unwrap().kind(), ApiErrorKind::RateLimited);
    assert!(!error.outcome_unknown());

    // The envelope's scope check: a body for another task.
    let mock = Mock::start(|_| {
        Scripted::json(400, envelope(400, "scope_mismatch", "envelope task_id differs from path", false, json!({})))
    });
    let error = make_client(&mock.base_url).batch_answer_approvals(&task, answers()).unwrap_err();
    assert_eq!(error.api().unwrap().kind(), ApiErrorKind::ClientError);
    assert_eq!(error.api().unwrap().code, "scope_mismatch");

    // Unauthenticated, and a bare 5xx from a proxy.
    let mock = Mock::start(|_| Scripted::json(401, envelope(401, "unauthenticated", "unknown device credential", false, json!({}))));
    let error = make_client(&mock.base_url).batch_answer_approvals(&task, answers()).unwrap_err();
    assert_eq!(error.api().unwrap().kind(), ApiErrorKind::Unauthenticated);
    let mock = Mock::start(|_| Scripted::json(504, "<html>Gateway timeout</html>"));
    let error = make_client(&mock.base_url).batch_answer_approvals(&task, answers()).unwrap_err();
    assert_eq!(error.api().unwrap().http_status, 504);
    assert!(!error.api().unwrap().envelope_is_valid());
    assert!(error.outcome_unknown(), "a 5xx leaves a batch's outcome in question");
}

#[test]
fn batch_answer_blocked_mid_batch_leaves_the_outcome_unknown_and_the_queue_decides() {
    // Phase 0: the daemon latches blocked during the batch, which is cut
    // short without per-item results. Phase 1: it is back, and the same
    // batch is sent again with the same keys.
    let phase = Arc::new(AtomicUsize::new(0));
    let mock = Mock::start({
        let phase = phase.clone();
        move |request: &Recorded| {
            let batch = !request.target.ends_with("/approvals");
            if !batch {
                let queue = if phase.load(Ordering::SeqCst) == 0 {
                    queue_with(None, &["ap-2"])
                } else {
                    EMPTY_QUEUE.to_string()
                };
                return Scripted::json(200, queue);
            }
            if phase.load(Ordering::SeqCst) == 0 {
                Scripted::json(
                    503,
                    envelope(
                        503,
                        "persistence_failed",
                        "authoritative persistence failed: disk full",
                        true,
                        json!({"blocked": true}),
                    ),
                )
            } else {
                Scripted::json(
                    200,
                    json!({
                        "task_id": "task-1",
                        "total": 2,
                        "succeeded": 2,
                        "failed": 0,
                        "results": [
                            // The recorded outcome of the item applied
                            // before the latch, replayed from its key.
                            answered(0, "ap-1", "allow_once").tap("replayed", true),
                            answered(1, "ap-2", "allow_once")
                        ]
                    })
                    .to_string(),
                )
            }
        }
    });
    let client = make_client(&mock.base_url);
    let task = TaskId::new("task-1").unwrap();
    let answers = || vec![answer("ap-1", "allow_once", "k-1"), answer("ap-2", "allow_once", "k-2")];
    let error = client.batch_answer_approvals(&task, answers()).unwrap_err();
    assert_eq!(error.api().unwrap().kind(), ApiErrorKind::Blocked);
    assert_eq!(error.api().unwrap().code, "persistence_failed");
    assert!(error.api().unwrap().authoritative_state_required);
    // The client must not pretend nothing was applied: the outcome is
    // unknown, not "failed".
    assert!(error.outcome_unknown(), "{error:?}");
    assert_no_token(&error);

    // The documented recovery: the pending queue is the authority on what
    // still needs a decision. `ap-1` is gone — it was applied before the
    // latch — and only `ap-2` remains.
    let queue = client.pending_approvals(&task, None).unwrap();
    let open: Vec<&str> = queue.pending.iter().map(|entry| entry.approval_id.as_str()).collect();
    assert_eq!(open, vec!["ap-2"]);

    // Re-sending the whole batch with the same keys is safe: `ap-1` replays
    // its recorded outcome and `ap-2` is applied now. Nothing is answered
    // twice, and the queue ends up empty.
    phase.store(1, Ordering::SeqCst);
    let outcome = client.batch_answer_approvals(&task, answers()).unwrap();
    assert!(outcome.is_fully_succeeded(), "{outcome:?}");
    assert_eq!(outcome.succeeded(), 2);
    assert!(matches!(
        outcome.result(0),
        Some(BatchItemResult::Answered { response, .. }) if response["replayed"] == json!(true)
    ));
    assert!(client.pending_approvals(&task, None).unwrap().is_empty());
}

/// Sets one field of a wire result, the way the Controller would spell it.
trait Tap {
    fn tap(self, key: &str, value: bool) -> Self;
}

impl Tap for Value {
    fn tap(mut self, key: &str, value: bool) -> Self {
        self["response"][key] = json!(value);
        self
    }
}

#[test]
fn batch_answer_malformed_results_are_errors_with_an_unknown_outcome() {
    let task = TaskId::new("task-1").unwrap();
    let answers = || vec![answer("ap-1", "allow_once", "k-1"), answer("ap-2", "allow_once", "k-2")];
    fn full_batch() -> String {
        json!({
            "task_id": "task-1",
            "total": 2,
            "succeeded": 2,
            "failed": 0,
            "results": [answered(0, "ap-1", "allow_once"), answered(1, "ap-2", "allow_once")]
        })
        .to_string()
    }
    struct Case {
        name: &'static str,
        body: String,
        expected: &'static str,
    }
    let cases = vec![
        Case { name: "empty body", body: String::new(), expected: "malformed" },
        Case {
            name: "not JSON",
            body: "<html>".into(),
            expected: "malformed",
        },
        Case {
            name: "one result short",
            body: json!({"task_id": "task-1", "total": 1, "succeeded": 1, "failed": 0, "results": [answered(0, "ap-1", "allow_once")]}).to_string(),
            expected: "returned 1 results for 2 answers",
        },
        Case {
            name: "success for another approval",
            body: full_batch().replacen(r#""approval_id":"ap-2""#, r#""approval_id":"ap-9""#, 1),
            expected: "names approval ap-9",
        },
        Case {
            name: "success for another option",
            body: full_batch().replacen(r#""option_id":"allow_once""#, r#""option_id":"reject_once""#, 1),
            expected: "other than the one submitted",
        },
        Case {
            name: "success that was not answered",
            body: full_batch().replacen(r#""answered":true"#, r#""answered":false"#, 1),
            expected: "other than the one submitted",
        },
        Case {
            name: "result out of order",
            body: full_batch().replacen(r#""index":1,"#, r#""index":0,"#, 1),
            expected: "repeat index 0",
        },
        Case {
            name: "counts disagree",
            body: full_batch().replacen(r#""succeeded":2"#, r#""succeeded":1"#, 1),
            expected: "counts disagree",
        },
        Case {
            name: "succeeded count overflow",
            body: full_batch()
                .replacen(r#""succeeded":2"#, &format!(r#""succeeded":{}"#, usize::MAX), 1)
                .replacen(r#""failed":0"#, r#""failed":1"#, 1),
            expected: "counts disagree",
        },
        Case {
            name: "failed count overflow",
            body: full_batch()
                .replacen(r#""succeeded":2"#, r#""succeeded":1"#, 1)
                .replacen(r#""failed":0"#, &format!(r#""failed":{}"#, usize::MAX), 1),
            expected: "counts disagree",
        },
        Case {
            name: "total count wraps in release",
            body: full_batch()
                .replacen(r#""succeeded":2"#, &format!(r#""succeeded":{}"#, usize::MAX), 1)
                .replacen(r#""failed":0"#, r#""failed":2"#, 1),
            expected: "counts disagree",
        },
        Case {
            name: "total count max",
            body: full_batch()
                .replacen(r#""total":2"#, &format!(r#""total":{}"#, usize::MAX), 1)
                .replacen(r#""succeeded":2"#, &format!(r#""succeeded":{}"#, usize::MAX), 1),
            expected: "counts disagree",
        },
        Case {
            name: "ok item carrying failure fields",
            body: full_batch().replacen(r#""ok":true,"#, r#""ok":true,"code":"x","#, 1),
            expected: "carries failure fields",
        },
        Case {
            name: "another task",
            body: full_batch().replacen(r#""task_id":"task-1","total""#, r#""task_id":"task-9","total""#, 1),
            expected: "not the requested",
        },
        Case {
            name: "unknown field",
            body: full_batch().replacen(r#""ok":true,"#, r#""ok":true,"lease":null,"#, 1),
            expected: "unknown field `lease`",
        },
        Case {
            name: "repeated key",
            body: full_batch().replacen('{', r#"{"total":2,"#, 1),
            expected: "repeats the object key",
        },
    ];
    for case in cases {
        let body = case.body;
        let mock = Mock::start(move |_| Scripted::json(200, body.clone()));
        let error = make_client(&mock.base_url)
            .batch_answer_approvals(&task, answers())
            .err()
            .unwrap_or_else(|| panic!("{}: accepted", case.name));
        assert!(
            matches!(&error, ClientError::Protocol(message) if message.contains(case.expected)),
            "{}: {error:?}",
            case.name
        );
        assert!(error.outcome_unknown(), "{}: {error:?}", case.name);
        assert_no_token(&error);
    }
    // A lost reply to a batch is likewise an unknown outcome, never "failed".
    let mock = Mock::start(|_| Scripted::stalled(Duration::from_secs(3)));
    let error = ControllerClient::new(
        ClientConfig::new(&mock.base_url, DeviceToken::new(TOKEN).unwrap())
            .with_io_timeout(Duration::from_millis(300)),
    )
    .unwrap()
    .batch_answer_approvals(&task, answers())
    .unwrap_err();
    assert_transport(error, TransportKind::TimedOut, true);
}

#[test]
fn batch_answer_validates_items_before_sending_anything() {
    let mock = Mock::authenticating();
    let client = make_client(&mock.base_url);
    let task = TaskId::new("task-1").unwrap();
    let bad = TaskId::new("task 1");
    assert!(bad.is_err());

    // An item read from JSON (the host's --answers file) is validated again.
    let hollow: BatchAnswerItem = serde_json::from_str(
        r#"{"approval_id":"ap-1","option_id":"","execution_epoch":2,"attempt_id":"attempt-1","grant_version":3,"idempotency_key":"k"}"#,
    )
    .unwrap();
    let error = client.batch_answer_approvals(&task, vec![hollow]).unwrap_err();
    assert_eq!(error.code(), "invalid_input");
    assert!(!error.outcome_unknown());
    assert_eq!(mock.request_count(), 0);

    // An unknown field in an item is refused at the file, not on the wire.
    assert!(serde_json::from_str::<BatchAnswerItem>(
        r#"{"approval_id":"ap-1","option_id":"allow_once","execution_epoch":2,"attempt_id":"attempt-1","grant_version":3,"idempotency_key":"k","auto":true}"#
    )
    .is_err());
    assert_eq!(mock.request_count(), 0);
}

// ---------------------------------------------------------------------------
// Endpoint policy and token custody
// ---------------------------------------------------------------------------

#[test]
fn the_device_token_only_ever_reaches_the_validated_endpoint() {
    let token = DeviceToken::new(TOKEN).unwrap();
    let denied = |config: ClientConfig| ControllerClient::new(config).unwrap_err();
    // Public plain-text endpoints are refused without a single packet.
    for (public, host) in [
        ("http://8.8.8.8:80", "8.8.8.8"),
        ("http://1.1.1.1", "1.1.1.1"),
        ("http://[2606:4700:4700::1111]:1", "2606:4700:4700::1111"),
    ] {
        assert_eq!(
            denied(ClientConfig::new(public, token.clone())),
            ClientError::EndpointDenied {
                host: host.into(),
                address: Some(host.parse().unwrap())
            },
            "{public}"
        );
    }
    // …until the exact host is named.
    let allowed = ClientConfig::new("http://8.8.8.8:80", token.clone())
        .allow_public_host("8.8.8.8")
        .unwrap();
    assert_eq!(allowed.allowed_public_hosts(), &["8.8.8.8".to_string()]);
    assert!(ControllerClient::new(allowed).is_ok());
    // A look-alike is not the same host.
    assert!(ControllerClient::new(
        ClientConfig::new("http://8.8.8.8:80", token.clone())
            .allow_public_host("8.8.8.9")
            .unwrap()
    )
    .is_err());
    // Unspecified addresses are nobody's endpoint.
    for nobody in ["http://0.0.0.0:1", "http://[::]:1"] {
        assert!(matches!(
            denied(ClientConfig::new(nobody, token.clone())),
            ClientError::EndpointDenied { .. }
        ));
    }
    // Private ranges need the default policy.
    assert!(ControllerClient::new(ClientConfig::new("http://192.168.1.2:1", token.clone())).is_ok());
    assert!(matches!(
        denied(
            ClientConfig::new("http://192.168.1.2:1", token.clone())
                .with_host_policy(HostPolicy::LoopbackOnly)
        ),
        ClientError::EndpointDenied { .. }
    ));
    // No TLS, no userinfo, no query, no /v1 — all refused before a socket.
    for (url, expected) in [
        ("https://127.0.0.1:1", "https:// is not supported"),
        ("http://user:secret@127.0.0.1:1", "must not carry userinfo"),
        ("http://127.0.0.1:1/v1", "the client adds /v1 itself"),
        ("http://127.0.0.1:1?token=x", "must not carry userinfo"),
        ("ftp://127.0.0.1", "is not supported"),
    ] {
        let error = denied(ClientConfig::new(url, token.clone()));
        assert!(matches!(&error, ClientError::Config(message) if message.contains(expected)), "{url}: {error:?}");
        assert!(!error.outcome_unknown());
    }
    // Timeouts must be usable.
    assert!(matches!(
        denied(ClientConfig::new("http://127.0.0.1:1", token).with_total_timeout(Duration::ZERO)),
        ClientError::Config(_)
    ));
}

#[test]
fn the_device_token_cannot_be_printed_serialised_or_smuggled_into_a_header() {
    let token = DeviceToken::new(TOKEN).unwrap();
    assert_eq!(format!("{token}"), "<redacted>");
    assert_eq!(format!("{token:?}"), "DeviceToken(<redacted>)");
    let config = ClientConfig::new("http://127.0.0.1:1", token.clone());
    assert!(!format!("{config:?}").contains(TOKEN));
    let client = ControllerClient::new(config).unwrap();
    assert!(!format!("{client:?}").contains(TOKEN));

    // Header injection through the credential is impossible: CR, LF and
    // every other non-visible byte are refused at construction.
    for injected in [
        "abc\r\nX-Injected: 1",
        "abc\n",
        "abc def",
        "abc\tdef",
        "abc\u{0}def",
        " abc",
        "",
    ] {
        let error = DeviceToken::new(injected).unwrap_err();
        assert!(matches!(error, ClientError::InvalidInput(_)), "{injected:?}");
        assert!(!format!("{error}").contains("abc"), "{error}");
    }
    // And through the base URL: a query or userinfo is refused, so the
    // request line and `Host` header are built from validated parts only.
    for url in [
        "http://127.0.0.1:1/\r\nX-Injected: 1",
        "http://127.0.0.1:1/ x",
        "http://127.0.0.1:1/v1?x=1",
        "http://127.0.0.1:1/#x",
        "http://127.0.0.1\r\n:1",
    ] {
        assert!(ControllerClient::new(ClientConfig::new(url, token.clone())).is_err(), "{url:?}");
    }
}

#[test]
fn errors_never_carry_the_device_token() {
    let mock = Mock::start(|_| Scripted::raw(b"garbage\r\n\r\n"));
    let client = make_client(&mock.base_url);
    let task = TaskId::new("task-1").unwrap();
    let dead = make_client(&dead_endpoint());
    let envelope_mock = Mock::start(|_| {
        Scripted::json(
            401,
            envelope(401, "unauthenticated", "unknown device credential", false, json!({})),
        )
    });
    let errors = vec![
        // A Controller envelope.
        make_client(&envelope_mock.base_url).observability().unwrap_err(),
        // Malformed framing.
        client.observability().unwrap_err(),
        client.pending_approvals(&task, None).unwrap_err(),
        client
            .batch_answer_approvals(&task, vec![answer("ap-1", "allow_once", "k")])
            .unwrap_err(),
        // Nobody listening.
        dead.observability().unwrap_err(),
        // Refused before a socket.
        ControllerClient::new(ClientConfig::new("http://8.8.8.8", DeviceToken::new(TOKEN).unwrap()))
            .unwrap_err(),
        ControllerClient::new(ClientConfig::new("https://127.0.0.1", DeviceToken::new(TOKEN).unwrap()))
            .unwrap_err(),
        client
            .batch_answer_approvals(
                &task,
                (0..65).map(|index| answer("ap-1", "allow_once", &format!("k{index}"))).collect(),
            )
            .unwrap_err(),
    ];
    for error in &errors {
        assert_no_token(error);
        assert!(std::error::Error::source(error).is_none());
    }
}

#[test]
fn a_loopback_only_policy_and_ipv6_loopback_both_work() {
    let mock = Mock::authenticating();
    let strict = ControllerClient::new(
        ClientConfig::new(&mock.base_url, DeviceToken::new(TOKEN).unwrap())
            .with_host_policy(HostPolicy::LoopbackOnly),
    )
    .unwrap();
    assert!(strict.observability().is_ok());

    let v6 = match Mock::start_on("[::1]:0", |_| Scripted::json(200, OBSERVABILITY)) {
        Ok(mock) => mock,
        Err(error) => {
            eprintln!("skipping: no IPv6 loopback on this machine ({error})");
            return;
        }
    };
    assert!(v6.base_url.starts_with("http://[::1]:"));
    let request0 = v6.request_count();
    assert_eq!(request0, 0);
    let client = ControllerClient::new(
        ClientConfig::new(&v6.base_url, DeviceToken::new(TOKEN).unwrap())
            .with_host_policy(HostPolicy::LoopbackOnly),
    )
    .unwrap();
    assert!(client.observability().is_ok());
    assert_eq!(v6.request(0).header("host"), Some(&v6.address()[..]));
    assert!(v6.request(0).header("host").unwrap().starts_with("[::1]:"));
    // An IPv4-mapped loopback address is still loopback.
    let mapped = v6.base_url.replace("[::1]", "[::ffff:127.0.0.1]");
    let client = ControllerClient::new(
        ClientConfig::new(mapped, DeviceToken::new(TOKEN).unwrap())
            .with_host_policy(HostPolicy::LoopbackOnly),
    )
    .unwrap();
    // Whether the mapped address is reachable is the OS's business; what
    // matters is that the policy admitted it and the Host header is sane.
    let _ = client.observability();
}

#[test]
fn one_client_is_shared_across_threads() {
    let mock = Mock::authenticating();
    let client = Arc::new(make_client(&mock.base_url));
    let mut handles = Vec::new();
    for _ in 0..8 {
        let client = client.clone();
        handles.push(thread::spawn(move || {
            for _ in 0..5 {
                let snapshot = client.observability().expect("snapshot from a worker thread");
                assert_eq!(snapshot.tenant_id.as_str(), "tenant-a");
            }
        }));
    }
    for handle in handles {
        handle.join().expect("worker");
    }
    assert_eq!(mock.request_count(), 40);
}
