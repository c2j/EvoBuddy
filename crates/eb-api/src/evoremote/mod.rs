//! Client for the EvoRemote Controller's device-facing v1 API: the read-only
//! observability snapshot (M3), the pending approval queue and next-day batch
//! answering (M2).
//!
//! Like [`crate::schedule`] this is a host-internal contract — plain `std`
//! sockets, no GTK and no runtime beyond `serde_json` — so the logic is
//! unit-testable against a loopback mock and the host can call it from any
//! thread. The wire shapes follow EvoRemote `docs/02-protocol.md`,
//! `docs/20-m3-production-expansion.md` and `docs/23-m2-controller-hardening.md`
//! as merged in EvoRemote PR#27.
//!
//! # What this client refuses
//!
//! - **Public plain-text endpoints.** The Controller speaks HTTP/1.1 without
//!   TLS, so a base URL may only point at loopback (or, by policy, private)
//!   addresses. Every address a host name resolves to is classified *after*
//!   resolution and right before connecting, so a name cannot be rebound to a
//!   public address between check and connect. A public host is reached only
//!   when its exact name is on an explicit allow list. `https://` is refused
//!   rather than silently downgraded, and redirects are never followed: the
//!   device token is only ever written to the validated endpoint.
//! - **Unbounded reads.** Headers, body, connect time and total time each
//!   have a ceiling; the body is streamed in chunks and the exchange is
//!   abandoned the moment a ceiling is crossed.
//! - **Ambiguous documents.** Every response passes a structural pre-scan
//!   (UTF-8, depth, duplicate keys, trailing data) and is then decoded with
//!   `deny_unknown_fields` into the exact wire schema. An unknown field, a
//!   wrong type for a known field, a foreign `schema_version`, a count that
//!   disagrees with the array next to it or a result that names a different
//!   approval than the one submitted is a protocol error, never a guess.
//! - **Batches over [`MAX_BATCH_APPROVAL_ANSWERS`] answers** are rejected
//!   before anything is sent, and a 200 that carries `ok: false` items comes
//!   back as exactly that: one result per submitted answer, rejections kept,
//!   never flattened into success.
//!
//! # Outcomes that are not known
//!
//! `batch-answer` is a mutation. [`ClientError::outcome_unknown`] says whether
//! an error leaves the Controller's state in question (the request was sent
//! and the reply was lost or unreadable, or the Controller latched blocked
//! mid-batch). In that case the caller re-queries
//! [`ControllerClient::pending_approvals`] before deciding anything; a retry
//! with the *same* per-item idempotency keys is always safe, because each
//! item replays its own recorded outcome.
//!
//! # One thing without a deadline
//!
//! Name resolution goes through the system resolver, which `std` offers no
//! way to time out; every step after it is bounded. A base URL that names an
//! IP literal skips the resolver entirely.
//!
//! # Token custody
//!
//! [`DeviceToken`] never prints itself: `Debug`, `Display` and every error
//! type in this module render it as `<redacted>`, the request head is the
//! only place the bytes appear, and both buffers are zeroed on drop.

mod http;
mod json;

use std::collections::BTreeMap;
use std::fmt;
use std::net::IpAddr;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use zeroize::Zeroizing;

/// EvoRemote's single-batch ceiling. A larger batch is refused here before it
/// reaches the wire; the Controller would refuse it with `batch_too_large`.
pub const MAX_BATCH_APPROVAL_ANSWERS: usize = 64;
/// The only observability schema this client can read.
pub const OBSERVABILITY_SCHEMA_VERSION: u32 = 1;
/// Longest Controller wire identifier, in bytes.
pub const MAX_WIRE_ID_BYTES: usize = 128;
/// Longest `option_id` the client will put on the wire.
pub const MAX_OPTION_ID_BYTES: usize = 256;

pub const DEFAULT_CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
pub const DEFAULT_IO_TIMEOUT: Duration = Duration::from_secs(10);
pub const DEFAULT_TOTAL_TIMEOUT: Duration = Duration::from_secs(30);
/// One MiB: the Controller's JSON documents are a few KiB; `details` and
/// `response` objects are the only open-ended parts.
pub const DEFAULT_MAX_RESPONSE_BYTES: usize = 1024 * 1024;
/// A configured ceiling may not be raised past this.
pub const HARD_MAX_RESPONSE_BYTES: usize = 8 * 1024 * 1024;

// ---------------------------------------------------------------------------
// Errors
// ---------------------------------------------------------------------------

/// What went wrong below HTTP.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TransportKind {
    /// The host name could not be resolved.
    Resolve,
    /// No connection could be established — refused, unreachable or no
    /// route. Nothing was sent.
    Connect,
    /// The connect, I/O or total deadline passed.
    TimedOut,
    /// The peer closed or reset the connection before a complete response
    /// arrived.
    Closed,
    /// Any other socket error.
    Io,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TransportError {
    pub kind: TransportKind,
    pub message: String,
    /// Whether the whole request had been written when the failure happened.
    pub request_sent: bool,
}

impl fmt::Display for TransportError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "{:?} (request {}): {}",
            self.kind,
            if self.request_sent { "sent" } else { "not sent" },
            self.message
        )
    }
}

/// The coarse class of a Controller error envelope, for callers that branch
/// on "what do I tell the user" rather than on a status code.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ApiErrorKind {
    /// 401: the device token is missing, unknown or wrong.
    Unauthenticated,
    /// 403.
    Forbidden,
    /// 404 — including another tenant's task, which the Controller also
    /// reports as "not found" on purpose.
    NotFound,
    /// 429.
    RateLimited,
    /// 3xx. Never followed.
    Redirected,
    /// 400 `batch_too_large`: refused before any item was evaluated.
    BatchTooLarge,
    /// 503 `service_blocked` / `persistence_failed`: writes fail closed and
    /// the authoritative state must be re-read.
    Blocked,
    /// Any other 4xx.
    ClientError,
    /// Any other 5xx.
    ServerError,
    /// Anything else.
    Other,
}

/// A non-2xx answer. `http_status` is the transport's own reading; the other
/// fields are the Controller's error envelope when the body was a valid one
/// (then `code` is the envelope's code) and a conservative reading of the
/// status when it was not (then `code` is [`ApiError::RAW_CODE`]).
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct ApiError {
    pub http_status: u16,
    pub code: String,
    pub message: String,
    pub operation_id: Option<String>,
    pub authoritative_state_required: bool,
    pub details: Value,
}

impl ApiError {
    /// `code` of an error whose body was not a Controller error envelope.
    pub const RAW_CODE: &'static str = "http_error";

    /// Whether `code`/`message`/`details` came from a Controller envelope.
    pub fn envelope_is_valid(&self) -> bool {
        self.code != Self::RAW_CODE
    }

    pub fn kind(&self) -> ApiErrorKind {
        match self.code.as_str() {
            "batch_too_large" => return ApiErrorKind::BatchTooLarge,
            "service_blocked" | "persistence_failed" => return ApiErrorKind::Blocked,
            _ => {}
        }
        match self.http_status {
            401 => ApiErrorKind::Unauthenticated,
            403 => ApiErrorKind::Forbidden,
            404 => ApiErrorKind::NotFound,
            429 => ApiErrorKind::RateLimited,
            300..=399 => ApiErrorKind::Redirected,
            400..=499 => ApiErrorKind::ClientError,
            500..=599 => ApiErrorKind::ServerError,
            _ => ApiErrorKind::Other,
        }
    }
}

impl fmt::Display for ApiError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.envelope_is_valid() {
            write!(f, "HTTP {} {}: {}", self.http_status, self.code, self.message)
        } else {
            write!(
                f,
                "HTTP {} without a Controller error envelope",
                self.http_status
            )
        }
    }
}

/// Everything a call can fail with. No variant carries the device token.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ClientError {
    /// The base URL or another setting is unusable. Nothing was sent.
    Config(String),
    /// The endpoint is outside the host policy. Nothing was sent.
    EndpointDenied {
        host: String,
        address: Option<IpAddr>,
    },
    /// A caller-supplied argument is invalid. Nothing was sent.
    InvalidInput(String),
    /// The batch is larger than [`MAX_BATCH_APPROVAL_ANSWERS`]. Nothing was
    /// sent and no item was evaluated.
    BatchTooLarge { count: usize, max: usize },
    /// A schema-versioned document is not the version this client reads.
    UnsupportedSchema {
        document: &'static str,
        observed: u32,
    },
    /// Failure below HTTP.
    Transport(TransportError),
    /// A response section crossed the configured byte ceiling.
    ResponseTooLarge {
        section: &'static str,
        limit: usize,
    },
    /// Malformed HTTP framing or a JSON document that does not match the
    /// wire schema.
    Protocol(String),
    /// The Controller answered with a non-2xx status.
    Api(ApiError),
}

impl ClientError {
    /// Stable code for logs and tests.
    pub fn code(&self) -> &'static str {
        match self {
            Self::Config(_) => "config_invalid",
            Self::EndpointDenied { .. } => "endpoint_denied",
            Self::InvalidInput(_) => "invalid_input",
            Self::BatchTooLarge { .. } => "batch_too_large",
            Self::UnsupportedSchema { .. } => "unsupported_schema",
            Self::Transport(_) => "transport_error",
            Self::ResponseTooLarge { .. } => "response_too_large",
            Self::Protocol(_) => "protocol_error",
            Self::Api(_) => "api_error",
        }
    }

    /// Whether the Controller's state may have changed despite the error.
    ///
    /// False means the request never left ([`Self::Config`],
    /// [`Self::EndpointDenied`], [`Self::InvalidInput`],
    /// [`Self::BatchTooLarge`], a failure to resolve or connect) or the
    /// Controller itself reports that nothing was applied
    /// (`authoritative_state_required == false`). True means the request was
    /// sent and the reply was lost, unreadable or cut short — or the
    /// Controller stopped mid-batch with its state latched.
    pub fn outcome_unknown(&self) -> bool {
        match self {
            Self::Config(_)
            | Self::EndpointDenied { .. }
            | Self::InvalidInput(_)
            | Self::BatchTooLarge { .. } => false,
            Self::Transport(error) => error.request_sent,
            Self::ResponseTooLarge { .. } | Self::Protocol(_) | Self::UnsupportedSchema { .. } => {
                true
            }
            Self::Api(error) => error.authoritative_state_required,
        }
    }

    /// The Controller's error, when the call got as far as one.
    pub fn api(&self) -> Option<&ApiError> {
        match self {
            Self::Api(error) => Some(error),
            _ => None,
        }
    }
}

impl fmt::Display for ClientError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Config(message) => write!(f, "controller configuration: {message}"),
            Self::EndpointDenied { host, address } => match address {
                Some(address) => write!(
                    f,
                    "controller host {host} resolves to {address}, which is outside the loopback/private policy; plain HTTP to a public host needs an explicit allow-list entry"
                ),
                None => write!(
                    f,
                    "controller host {host} is outside the loopback/private policy"
                ),
            },
            Self::InvalidInput(message) => write!(f, "invalid input: {message}"),
            Self::BatchTooLarge { count, max } => write!(
                f,
                "a batch may carry at most {max} answers, got {count}; nothing was sent"
            ),
            Self::UnsupportedSchema { document, observed } => write!(
                f,
                "{document} response is schema version {observed}; this client reads version {OBSERVABILITY_SCHEMA_VERSION}"
            ),
            Self::Transport(error) => write!(f, "controller transport: {error}"),
            Self::ResponseTooLarge { section, limit } => write!(
                f,
                "controller response {section} crossed the {limit}-byte limit"
            ),
            Self::Protocol(message) => write!(f, "controller protocol error: {message}"),
            Self::Api(error) => write!(f, "controller returned {error}"),
        }
    }
}

impl std::error::Error for ClientError {}

// ---------------------------------------------------------------------------
// Wire identifiers and the device token
// ---------------------------------------------------------------------------

/// Controller wire identifiers: 1..=128 bytes of `[A-Za-z0-9_.:-]` — the same
/// rule the Controller enforces, so nothing that would be refused there is
/// ever put on the wire.
pub fn is_valid_wire_id(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= MAX_WIRE_ID_BYTES
        && value
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-' | b'.' | b':'))
}

/// At most 64 characters of caller text reach a message.
fn preview(value: &str) -> &str {
    match value.char_indices().nth(64) {
        Some((index, _)) => &value[..index],
        None => value,
    }
}

macro_rules! wire_id {
    ($name:ident, $kind:literal) => {
        #[derive(Clone, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
        #[serde(try_from = "String", into = "String")]
        pub struct $name(String);

        impl $name {
            pub fn new(value: impl Into<String>) -> Result<Self, ClientError> {
                let value = value.into();
                if !is_valid_wire_id(&value) {
                    return Err(ClientError::InvalidInput(format!(
                        concat!($kind, " {:?} is not a valid wire id (1..=128 bytes of [A-Za-z0-9_.:-])"),
                        preview(&value)
                    )));
                }
                Ok(Self(value))
            }

            pub fn as_str(&self) -> &str {
                &self.0
            }
        }

        impl TryFrom<String> for $name {
            type Error = serde_json::Error;

            fn try_from(value: String) -> Result<Self, Self::Error> {
                Self::new(value).map_err(<serde_json::Error as serde::de::Error>::custom)
            }
        }

        impl From<$name> for String {
            fn from(value: $name) -> String {
                value.0
            }
        }

        impl fmt::Display for $name {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str(&self.0)
            }
        }

        impl fmt::Debug for $name {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                write!(f, "{}({})", stringify!($name), self.0)
            }
        }
    };
}

wire_id!(TaskId, "task_id");
wire_id!(AttemptId, "attempt_id");
wire_id!(ApprovalId, "approval_id");
wire_id!(IdempotencyKey, "idempotency_key");
wire_id!(TenantId, "tenant_id");

/// The device bearer credential. Printable only as `<redacted>`; zeroed on
/// drop; never serialised.
#[derive(Clone)]
pub struct DeviceToken(Zeroizing<String>);

impl DeviceToken {
    /// Longest token accepted on construction.
    pub const MAX_BYTES: usize = 4096;

    /// A token must be visible ASCII without whitespace: it travels in one
    /// `Authorization: Bearer …` header, and anything else is either a
    /// header-injection attempt or a value the Controller would trim.
    pub fn new(value: impl Into<String>) -> Result<Self, ClientError> {
        let value = value.into();
        if value.is_empty() {
            return Err(ClientError::InvalidInput(
                "device token must not be empty".into(),
            ));
        }
        if value.len() > Self::MAX_BYTES {
            return Err(ClientError::InvalidInput(format!(
                "device token exceeds {} bytes",
                Self::MAX_BYTES
            )));
        }
        if !value.bytes().all(|byte| (0x21..=0x7e).contains(&byte)) {
            return Err(ClientError::InvalidInput(
                "device token must be visible ASCII without whitespace".into(),
            ));
        }
        Ok(Self(Zeroizing::new(value)))
    }

    /// The credential itself. Crate-private on purpose: the transport is the
    /// only code that ever needs the bytes, right before it writes the
    /// request head — no other crate can read a token back out.
    pub(crate) fn expose(&self) -> &str {
        &self.0
    }
}

impl fmt::Debug for DeviceToken {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("DeviceToken(<redacted>)")
    }
}

impl fmt::Display for DeviceToken {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("<redacted>")
    }
}

// ---------------------------------------------------------------------------
// Configuration and the client
// ---------------------------------------------------------------------------

/// Which addresses a base URL may point at.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum HostPolicy {
    /// Loopback and private ranges (RFC 1918, link-local, CGNAT, IPv6
    /// unique-local and link-local) — what a `private_tunnel` exposure
    /// terminates on.
    #[default]
    LoopbackAndPrivate,
    /// `127.0.0.0/8` and `::1` only.
    LoopbackOnly,
}

/// Everything the client needs; validate-by-use through
/// [`ControllerClient::new`].
#[derive(Clone)]
pub struct ClientConfig {
    base_url: String,
    token: DeviceToken,
    host_policy: HostPolicy,
    allowed_public_hosts: Vec<String>,
    connect_timeout: Duration,
    io_timeout: Duration,
    total_timeout: Duration,
    max_response_bytes: usize,
}

impl ClientConfig {
    /// Defaults: [`HostPolicy::LoopbackAndPrivate`], the three default
    /// timeouts and a one-MiB response ceiling.
    pub fn new(base_url: impl Into<String>, token: DeviceToken) -> Self {
        Self {
            base_url: base_url.into(),
            token,
            host_policy: HostPolicy::LoopbackAndPrivate,
            allowed_public_hosts: Vec::new(),
            connect_timeout: DEFAULT_CONNECT_TIMEOUT,
            io_timeout: DEFAULT_IO_TIMEOUT,
            total_timeout: DEFAULT_TOTAL_TIMEOUT,
            max_response_bytes: DEFAULT_MAX_RESPONSE_BYTES,
        }
    }

    pub fn base_url(&self) -> &str {
        &self.base_url
    }

    pub fn host_policy(&self) -> HostPolicy {
        self.host_policy
    }

    pub fn allowed_public_hosts(&self) -> &[String] {
        &self.allowed_public_hosts
    }

    pub fn connect_timeout(&self) -> Duration {
        self.connect_timeout
    }

    pub fn io_timeout(&self) -> Duration {
        self.io_timeout
    }

    pub fn total_timeout(&self) -> Duration {
        self.total_timeout
    }

    pub fn max_response_bytes(&self) -> usize {
        self.max_response_bytes
    }

    /// Tighten the address policy to loopback only.
    pub fn with_host_policy(mut self, policy: HostPolicy) -> Self {
        self.host_policy = policy;
        self
    }

    /// Name one public host that may be reached over plain HTTP. The entry is
    /// a canonical IP literal or a host name and must match the base URL's
    /// host exactly — `ctrl.example` does not admit `x.ctrl.example`. The
    /// device token then travels unencrypted to that host; this is the
    /// explicit opt-in the policy exists to require.
    pub fn allow_public_host(mut self, host: impl AsRef<str>) -> Result<Self, ClientError> {
        let normalized = http::normalize_allowlist_host(host.as_ref())
            .map_err(ClientError::InvalidInput)?;
        self.allowed_public_hosts.push(normalized);
        Ok(self)
    }

    pub fn with_connect_timeout(mut self, timeout: Duration) -> Self {
        self.connect_timeout = timeout;
        self
    }

    pub fn with_io_timeout(mut self, timeout: Duration) -> Self {
        self.io_timeout = timeout;
        self
    }

    pub fn with_total_timeout(mut self, timeout: Duration) -> Self {
        self.total_timeout = timeout;
        self
    }

    /// Raise or lower the response ceiling within `1..=HARD_MAX_RESPONSE_BYTES`.
    pub fn with_max_response_bytes(mut self, limit: usize) -> Self {
        self.max_response_bytes = limit;
        self
    }

    fn validate(&self) -> Result<(), ClientError> {
        for (name, value) in [
            ("connect", self.connect_timeout),
            ("I/O", self.io_timeout),
            ("total", self.total_timeout),
        ] {
            if value.is_zero() {
                return Err(ClientError::Config(format!(
                    "controller {name} timeout must be greater than zero"
                )));
            }
        }
        // The total deadline may sit below the connect or I/O timeout: every
        // step then simply gets the smaller of the two budgets.
        if self.max_response_bytes == 0 || self.max_response_bytes > HARD_MAX_RESPONSE_BYTES {
            return Err(ClientError::Config(format!(
                "controller response limit must be 1..={HARD_MAX_RESPONSE_BYTES} bytes"
            )));
        }
        Ok(())
    }
}

impl fmt::Debug for ClientConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ClientConfig")
            .field("base_url", &self.base_url)
            .field("token", &self.token)
            .field("host_policy", &self.host_policy)
            .field("allowed_public_hosts", &self.allowed_public_hosts)
            .field("connect_timeout", &self.connect_timeout)
            .field("io_timeout", &self.io_timeout)
            .field("total_timeout", &self.total_timeout)
            .field("max_response_bytes", &self.max_response_bytes)
            .finish()
    }
}

/// The Controller client. Immutable and `Sync`: one instance may be shared
/// across threads, and every call opens its own connection.
pub struct ControllerClient {
    config: ClientConfig,
    endpoint: http::Endpoint,
}

impl fmt::Debug for ControllerClient {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ControllerClient")
            .field("config", &self.config)
            .finish()
    }
}

impl ControllerClient {
    /// Validate the configuration. An IP-literal host is classified here, so
    /// a misconfigured public address fails before the first request; a host
    /// name is classified after resolution, at request time.
    pub fn new(config: ClientConfig) -> Result<Self, ClientError> {
        config.validate()?;
        let endpoint = http::parse_base_url(&config.base_url).map_err(ClientError::Config)?;
        if let Some(address) = endpoint.literal {
            if !http::policy_allows(
                http::classify(address),
                config.host_policy,
                &endpoint.host,
                &config.allowed_public_hosts,
            ) {
                return Err(ClientError::EndpointDenied {
                    host: endpoint.host,
                    address: Some(address),
                });
            }
        }
        Ok(Self { config, endpoint })
    }

    pub fn config(&self) -> &ClientConfig {
        &self.config
    }

    /// `GET /v1/observability` — the calling device's tenant snapshot:
    /// counters, quota usage and alerts. Read-only on the Controller.
    pub fn observability(&self) -> Result<ObservabilitySnapshot, ClientError> {
        let body = self.get("/v1/observability")?;
        self.decode_observability(&body)
    }

    /// `GET /v1/tasks/{id}/approvals` — the task's unresolved pending
    /// approvals, optionally only one attempt's. A task that is unknown *or
    /// belongs to another tenant* is a 404 error, never an empty queue.
    pub fn pending_approvals(
        &self,
        task_id: &TaskId,
        attempt_id: Option<&AttemptId>,
    ) -> Result<PendingApprovals, ClientError> {
        let mut path = format!("/v1/tasks/{}/approvals", task_id.as_str());
        if let Some(attempt) = attempt_id {
            // Wire ids need no escaping, and the Controller compares the
            // query value byte for byte.
            path.push_str("?attempt_id=");
            path.push_str(attempt.as_str());
        }
        let body = self.get(&path)?;
        self.decode_pending_approvals(task_id, attempt_id, &body)
    }

    /// `POST /v1/tasks/{id}/approvals/batch-answer` — answer up to
    /// [`MAX_BATCH_APPROVAL_ANSWERS`] pending approvals in one request.
    ///
    /// Each item is evaluated by the Controller on its own, with its own
    /// idempotency key, so the outcome is per item: [`BatchAnswerOutcome`]
    /// always carries exactly one result per submitted answer, in submission
    /// order, and a rejected item is reported as
    /// [`BatchItemResult::Rejected`] rather than hidden. Only a batch-level
    /// failure (wrong task, oversized batch, the Controller latched blocked)
    /// is an `Err`; see [`ClientError::outcome_unknown`] for what it means.
    pub fn batch_answer_approvals(
        &self,
        task_id: &TaskId,
        answers: Vec<BatchAnswerItem>,
    ) -> Result<BatchAnswerOutcome, ClientError> {
        if answers.len() > MAX_BATCH_APPROVAL_ANSWERS {
            return Err(ClientError::BatchTooLarge {
                count: answers.len(),
                max: MAX_BATCH_APPROVAL_ANSWERS,
            });
        }
        for answer in &answers {
            answer.validate()?;
        }
        let envelope = self.envelope(task_id, json!({ "answers": &answers }));
        let body = self.post(
            &format!("/v1/tasks/{}/approvals/batch-answer", task_id.as_str()),
            serde_json::to_vec(&envelope).map_err(|error| {
                ClientError::Protocol(format!("cannot encode the batch request: {error}"))
            })?,
        )?;
        self.decode_batch(task_id, &answers, &body)
    }

    fn get(&self, path: &str) -> Result<Vec<u8>, ClientError> {
        let response = self.exchange("GET", path, None)?;
        self.ok_body(response)
    }

    fn post(&self, path: &str, body: Vec<u8>) -> Result<Vec<u8>, ClientError> {
        let response = self.exchange("POST", path, Some(&body))?;
        self.ok_body(response)
    }

    fn exchange(
        &self,
        method: &str,
        path: &str,
        body: Option<&[u8]>,
    ) -> Result<http::Response, ClientError> {
        http::exchange(&self.config, &self.endpoint, method, path, body)
    }

    fn ok_body(&self, response: http::Response) -> Result<Vec<u8>, ClientError> {
        if (200..300).contains(&response.status) {
            Ok(response.body)
        } else {
            Err(self.api_error(response))
        }
    }

    /// Turn a non-2xx response into an [`ApiError`]. The envelope is trusted
    /// only when it is a well-formed document whose `status` agrees with the
    /// status line; anything else is read as the bare status.
    fn api_error(&self, response: http::Response) -> ClientError {
        let envelope = json::pre_scan(&response.body)
            .ok()
            .and_then(|_| serde_json::from_slice::<ErrorEnvelope>(&response.body).ok())
            .filter(|envelope| {
                envelope.status == response.status
                    && !envelope.code.is_empty()
                    && envelope.code.len() <= MAX_WIRE_ID_BYTES
                    && envelope.message.len() <= 4096
            });
        let api = match envelope {
            Some(envelope) => ApiError {
                http_status: response.status,
                code: envelope.code,
                message: envelope.message,
                operation_id: envelope.operation_id,
                authoritative_state_required: envelope.authoritative_state_required,
                details: envelope.details,
            },
            None => ApiError {
                http_status: response.status,
                code: ApiError::RAW_CODE.into(),
                message: String::new(),
                operation_id: None,
                // A 5xx with an unreadable body says nothing about what was
                // applied; everything else is a refusal by status.
                authoritative_state_required: (500..=599).contains(&response.status),
                details: Value::Null,
            },
        };
        ClientError::Api(api)
    }

    /// The `ControlRequest` envelope. Every field is sent, even when null:
    /// the Controller rejects unknown fields, not absent ones, and an
    /// explicit `null` cannot be confused with an omitted one.
    fn envelope(&self, task_id: &TaskId, body: Value) -> Value {
        json!({
            "protocol_version": 1,
            "request_id": next_request_id(),
            // The batch itself has no key: each answer carries its own.
            "idempotency_key": Value::Null,
            // Same binding as the path, so the Controller's own scope check
            // has something to compare against.
            "task_id": task_id,
            "execution_id": Value::Null,
            "migration_id": Value::Null,
            "execution_epoch": Value::Null,
            "expected_state_version": Value::Null,
            "body": body,
        })
    }

    fn pre_scan(&self, body: &[u8], document: &str) -> Result<(), ClientError> {
        json::pre_scan(body)
            .map_err(|error| ClientError::Protocol(format!("{document}: {error}")))
    }

    fn decode<'de, T: serde::de::Deserialize<'de>>(
        &self,
        body: &'de [u8],
        document: &str,
    ) -> Result<T, ClientError> {
        serde_json::from_slice(body).map_err(|error| {
            ClientError::Protocol(format!(
                "{document} does not match the expected schema: {}",
                preview(&error.to_string())
            ))
        })
    }

    fn decode_observability(&self, body: &[u8]) -> Result<ObservabilitySnapshot, ClientError> {
        self.pre_scan(body, "observability")?;
        // The version is read first and leniently, so a document from another
        // schema version is reported as that — not as an unknown field.
        #[derive(Deserialize)]
        struct Version {
            schema_version: u32,
        }
        let version: Version = self.decode(body, "observability")?;
        if version.schema_version != OBSERVABILITY_SCHEMA_VERSION {
            return Err(ClientError::UnsupportedSchema {
                document: "observability",
                observed: version.schema_version,
            });
        }
        self.decode(body, "observability")
    }

    fn decode_pending_approvals(
        &self,
        task_id: &TaskId,
        attempt_id: Option<&AttemptId>,
        body: &[u8],
    ) -> Result<PendingApprovals, ClientError> {
        self.pre_scan(body, "pending approvals")?;
        let queue: PendingApprovals = self.decode(body, "pending approvals")?;
        let protocol = |message: String| ClientError::Protocol(message);
        if queue.task_id != *task_id {
            return Err(protocol(format!(
                "pending approvals response is for task {}, not the requested {}",
                queue.task_id, task_id
            )));
        }
        if queue.attempt_id.as_ref() != attempt_id {
            return Err(protocol(
                "pending approvals response is filtered on a different attempt than requested".into(),
            ));
        }
        if queue.count != queue.pending.len() {
            return Err(protocol(format!(
                "pending approvals count {} disagrees with {} entries",
                queue.count,
                queue.pending.len()
            )));
        }
        let mut seen = std::collections::HashSet::new();
        for approval in &queue.pending {
            if approval.task_id != *task_id {
                return Err(protocol(format!(
                    "pending approval {} belongs to task {}, not the requested {}",
                    approval.approval_id, approval.task_id, task_id
                )));
            }
            if !seen.insert(approval.approval_id.as_str()) {
                return Err(protocol(format!(
                    "pending approvals list repeats {}",
                    approval.approval_id
                )));
            }
            if approval.state != "pending" {
                return Err(protocol(format!(
                    "pending approvals entry {} is in state {:?}",
                    approval.approval_id, approval.state
                )));
            }
            if !is_valid_wire_id(&approval.scope.tool_class) {
                return Err(protocol(format!(
                    "pending approval {} has a malformed scope tool_class",
                    approval.approval_id
                )));
            }
            approval.validate_options().map_err(|message| {
                protocol(format!(
                    "pending approval {} has {}",
                    approval.approval_id, message
                ))
            })?;
        }
        Ok(queue)
    }

    fn decode_batch(
        &self,
        task_id: &TaskId,
        answers: &[BatchAnswerItem],
        body: &[u8],
    ) -> Result<BatchAnswerOutcome, ClientError> {
        self.pre_scan(body, "batch answer")?;
        let wire: BatchResponseWire = self.decode(body, "batch answer")?;
        let protocol = |message: String| ClientError::Protocol(format!("batch answer {message}"));
        if wire.task_id != *task_id {
            return Err(protocol(format!(
                "response is for task {}, not the requested {}",
                wire.task_id, task_id
            )));
        }
        if wire.results.len() != answers.len() {
            return Err(protocol(format!(
                "returned {} results for {} answers; the outcome of every answer must be reported",
                wire.results.len(),
                answers.len()
            )));
        }
        if wire.total != wire.results.len()
            || wire.succeeded.checked_add(wire.failed) != Some(wire.total)
        {
            return Err(protocol(
                "counts disagree with the number of results".into(),
            ));
        }
        let mut slots: Vec<Option<BatchItemResult>> = answers.iter().map(|_| None).collect();
        let mut succeeded = 0usize;
        for result in wire.results {
            let submitted = answers.get(result.index).ok_or_else(|| {
                protocol(format!(
                    "result names index {}, but only {} answers were submitted",
                    result.index,
                    answers.len()
                ))
            })?;
            if slots[result.index].is_some() {
                return Err(protocol(format!("results repeat index {}", result.index)));
            }
            if result.approval_id != submitted.approval_id {
                return Err(protocol(format!(
                    "result at index {} names approval {}, but the answer submitted there was for {}",
                    result.index, result.approval_id, submitted.approval_id
                )));
            }
            let index = result.index;
            let approval_id = submitted.approval_id.clone();
            let item = if result.ok {
                if result.status != 200 {
                    return Err(protocol(format!(
                        "result at index {index} is ok but carries status {}",
                        result.status
                    )));
                }
                if result.code.is_some() || result.message.is_some() || result.details.is_some() {
                    return Err(protocol(format!(
                        "result at index {index} is ok but carries failure fields"
                    )));
                }
                let response = result
                    .response
                    .ok_or_else(|| protocol(format!("result at index {index} is ok but lacks its response")))?
                    .as_object()
                    .cloned()
                    .ok_or_else(|| {
                        protocol(format!(
                            "result at index {index} has a response that is not an object"
                        ))
                    })?;
                // The Controller must report the decision that was submitted,
                // for the approval it was submitted for — nothing else counts
                // as an answer.
                let answered = response.get("answered").and_then(Value::as_bool) == Some(true);
                let same_approval = response.get("approval_id").and_then(Value::as_str)
                    == Some(approval_id.as_str());
                let same_option = response.get("option_id").and_then(Value::as_str)
                    == Some(submitted.option_id.as_str());
                if !(answered && same_approval && same_option) {
                    return Err(protocol(format!(
                        "result at index {index} reports success for a decision other than the one submitted"
                    )));
                }
                succeeded += 1;
                BatchItemResult::Answered {
                    index,
                    approval_id,
                    option_id: submitted.option_id.clone(),
                    response: Value::Object(response),
                }
            } else {
                if result.response.is_some() {
                    return Err(protocol(format!(
                        "result at index {index} is rejected but carries a response"
                    )));
                }
                if !(400..=599).contains(&result.status) {
                    return Err(protocol(format!(
                        "result at index {index} is rejected but carries status {}",
                        result.status
                    )));
                }
                let code = result.code.ok_or_else(|| {
                    protocol(format!("result at index {index} is rejected but lacks its code"))
                })?;
                let message = result.message.ok_or_else(|| {
                    protocol(format!(
                        "result at index {index} is rejected but lacks its message"
                    ))
                })?;
                BatchItemResult::Rejected {
                    index,
                    approval_id,
                    error: ItemRejection {
                        status: result.status,
                        code,
                        message,
                        details: result.details.unwrap_or(Value::Null),
                    },
                }
            };
            slots[index] = Some(item);
        }
        if wire.succeeded != succeeded {
            return Err(protocol(
                "succeeded count disagrees with the results".into(),
            ));
        }
        let results = slots
            .into_iter()
            .zip(answers)
            .enumerate()
            .map(|(index, (slot, _))| {
                slot.ok_or_else(|| protocol(format!("no result for the answer at index {index}")))
            })
            .collect::<Result<Vec<_>, _>>()?;
        Ok(BatchAnswerOutcome {
            task_id: task_id.clone(),
            results,
        })
    }
}

/// Tracing identity only — never a retry key. Time-ordered and unique within
/// a process without pulling in a random source.
fn next_request_id() -> String {
    static SEQUENCE: AtomicU64 = AtomicU64::new(1);
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|passed| passed.as_nanos())
        .unwrap_or(0);
    format!(
        "req-eb-{nanos:x}-{:x}",
        SEQUENCE.fetch_add(1, Ordering::Relaxed)
    )
}

// ---------------------------------------------------------------------------
// Wire documents
// ---------------------------------------------------------------------------

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ErrorEnvelope {
    code: String,
    message: String,
    operation_id: Option<String>,
    authoritative_state_required: bool,
    details: Value,
    status: u16,
}

/// `GET /v1/observability` for the authenticated device's tenant. Every field
/// of schema version 1 is required and nothing else is accepted.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ObservabilitySnapshot {
    pub schema_version: u32,
    pub generated_at_unix_ms: u64,
    pub tenant_id: TenantId,
    pub service: ServiceStatus,
    pub counters: TenantCounters,
    pub quotas: Quotas,
    pub alerts: Vec<ObservabilityAlert>,
}

impl ObservabilitySnapshot {
    pub fn is_service_blocked(&self) -> bool {
        self.service.service_blocked
    }

    pub fn critical_alerts(&self) -> impl Iterator<Item = &ObservabilityAlert> {
        self.alerts
            .iter()
            .filter(|alert| alert.severity == Severity::Critical)
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ServiceStatus {
    /// Changes on every Controller start; a different value from one call to
    /// the next means the service restarted in between.
    pub incarnation: String,
    /// Latched after a persistence failure: writes fail closed until reopened.
    pub service_blocked: bool,
}

/// Per-tenant counters. `tenant_storage_bytes` is the serialised length of
/// the tenant's authoritative records, not a disk quota.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TenantCounters {
    pub migrations_total: u64,
    pub active_migrations: u64,
    pub active_tasks: u64,
    pub active_executions: u64,
    /// Migration count per phase name. Keys are the Controller's phase
    /// names, so a phase this client has not heard of is still counted.
    pub migrations_by_phase: BTreeMap<String, u64>,
    pub active_uploads: u64,
    pub unconsumed_ready_credentials: u64,
    pub pending_approvals: u64,
    pub unknown_effect_reviews: u64,
    pub active_fences: u64,
    pub frozen_runners: u64,
    pub pending_cancels: u64,
    pub dispatches_total: u64,
    pub events_total: u64,
    pub audits_total: u64,
    pub idempotency_records: u64,
    pub approval_idempotency_records: u64,
    pub tenant_storage_bytes: u64,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct QuotaUsage {
    pub used: u64,
    pub limit: u64,
    pub remaining: u64,
    pub warn_percent: u64,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct StorageQuota {
    pub used: u64,
    pub warn_bytes: u64,
    pub critical_bytes: u64,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Quotas {
    pub active_migrations: QuotaUsage,
    pub active_tasks: QuotaUsage,
    pub storage_bytes: StorageQuota,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ObservabilityAlert {
    pub code: String,
    pub severity: Severity,
    pub detail: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Severity {
    Info,
    Warning,
    Critical,
}

/// `GET /v1/tasks/{id}/approvals`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PendingApprovals {
    pub task_id: TaskId,
    /// The attempt filter that was applied, or `None` for the whole task.
    pub attempt_id: Option<AttemptId>,
    pub count: usize,
    pub pending: Vec<PendingApproval>,
}

impl PendingApprovals {
    pub fn is_empty(&self) -> bool {
        self.pending.is_empty()
    }

    pub fn approval(&self, approval_id: &ApprovalId) -> Option<&PendingApproval> {
        self.pending
            .iter()
            .find(|approval| approval.approval_id == *approval_id)
    }
}

/// One unresolved approval: everything a later answer must bind — epoch,
/// attempt, grant version — plus the options the Controller will accept.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PendingApproval {
    pub approval_id: ApprovalId,
    pub task_id: TaskId,
    pub attempt_id: AttemptId,
    pub execution_epoch: u64,
    pub grant_version: u64,
    pub scope: ApprovalScope,
    pub description: String,
    pub options: Vec<ApprovalOption>,
    /// Always `"pending"` in this listing; an entry in any other state is a
    /// protocol error rather than an entry to answer.
    pub state: String,
    pub expires_at_unix_ms: u64,
    /// The Controller's own reading of expiry at listing time. An expired
    /// entry is still listed — only closing it removes it — and an answer to
    /// it is refused with reason `expired`.
    pub expired: bool,
    pub policy_version: Option<u64>,
    pub policy_digest: Option<String>,
}

impl PendingApproval {
    pub fn is_expired(&self) -> bool {
        self.expired
    }

    pub fn option(&self, option_id: &str) -> Option<&ApprovalOption> {
        self.options
            .iter()
            .find(|option| option.option_id == option_id)
    }

    /// Options must be distinguishable: each id is a wire-safe token and no
    /// id appears twice, otherwise an answer could mean two things.
    fn validate_options(&self) -> Result<(), String> {
        let mut seen = std::collections::HashSet::new();
        for option in &self.options {
            if option.option_id.is_empty() || option.option_id.len() > MAX_OPTION_ID_BYTES {
                return Err(format!(
                    "an option whose id is empty or longer than {MAX_OPTION_ID_BYTES} bytes"
                ));
            }
            if !seen.insert(option.option_id.as_str()) {
                return Err(format!("two options with the id {:?}", option.option_id));
            }
        }
        Ok(())
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ApprovalScope {
    pub tool_class: String,
    pub logical_path_prefix: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ApprovalOption {
    pub option_id: String,
    pub label: String,
    /// The provider's option kind when it declared one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kind: Option<String>,
}

/// One answer of a batch: the binding fields of a single answer plus its own
/// idempotency key. Construct it with [`BatchAnswerItem::new`] or
/// [`BatchAnswerItem::for_pending`]; it can also be read from JSON (the
/// host's `--answers` file), which is why every item is validated again
/// before it is sent.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BatchAnswerItem {
    approval_id: ApprovalId,
    option_id: String,
    execution_epoch: u64,
    attempt_id: AttemptId,
    grant_version: u64,
    idempotency_key: IdempotencyKey,
}

impl BatchAnswerItem {
    pub fn new(
        approval_id: ApprovalId,
        option_id: impl Into<String>,
        execution_epoch: u64,
        attempt_id: AttemptId,
        grant_version: u64,
        idempotency_key: IdempotencyKey,
    ) -> Result<Self, ClientError> {
        let item = Self {
            approval_id,
            option_id: option_id.into(),
            execution_epoch,
            attempt_id,
            grant_version,
            idempotency_key,
        };
        item.validate()?;
        Ok(item)
    }

    /// Answer a listed approval with one of its own options, binding the
    /// epoch, attempt and grant version exactly as listed. The Controller
    /// re-checks all of them; a listing that has gone stale since is refused
    /// there per item, with reason `stale_epoch` / `stale_attempt` /
    /// `stale_grant_version`.
    pub fn for_pending(
        approval: &PendingApproval,
        option_id: &str,
        idempotency_key: IdempotencyKey,
    ) -> Result<Self, ClientError> {
        if approval.option(option_id).is_none() {
            return Err(ClientError::InvalidInput(format!(
                "option {:?} is not offered by approval {}",
                preview(option_id),
                approval.approval_id
            )));
        }
        Self::new(
            approval.approval_id.clone(),
            option_id,
            approval.execution_epoch,
            approval.attempt_id.clone(),
            approval.grant_version,
            idempotency_key,
        )
    }

    pub fn approval_id(&self) -> &ApprovalId {
        &self.approval_id
    }

    pub fn option_id(&self) -> &str {
        &self.option_id
    }

    pub fn execution_epoch(&self) -> u64 {
        self.execution_epoch
    }

    pub fn attempt_id(&self) -> &AttemptId {
        &self.attempt_id
    }

    pub fn grant_version(&self) -> u64 {
        self.grant_version
    }

    pub fn idempotency_key(&self) -> &IdempotencyKey {
        &self.idempotency_key
    }

    fn validate(&self) -> Result<(), ClientError> {
        if self.option_id.is_empty() || self.option_id.len() > MAX_OPTION_ID_BYTES {
            return Err(ClientError::InvalidInput(format!(
                "option_id {:?} must be 1..={MAX_OPTION_ID_BYTES} bytes",
                preview(&self.option_id)
            )));
        }
        Ok(())
    }
}

/// The per-item outcome of a batch. Every submitted answer has exactly one
/// result, in submission order; [`BatchAnswerOutcome::failed`] is how many
/// were rejected.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct BatchAnswerOutcome {
    pub task_id: TaskId,
    pub results: Vec<BatchItemResult>,
}

impl BatchAnswerOutcome {
    pub fn total(&self) -> usize {
        self.results.len()
    }

    pub fn succeeded(&self) -> usize {
        self.results
            .iter()
            .filter(|result| matches!(result, BatchItemResult::Answered { .. }))
            .count()
    }

    pub fn failed(&self) -> usize {
        self.results
            .iter()
            .filter(|result| matches!(result, BatchItemResult::Rejected { .. }))
            .count()
    }

    pub fn is_fully_succeeded(&self) -> bool {
        self.results.iter().all(|result| matches!(result, BatchItemResult::Answered { .. }))
    }

    pub fn result(&self, index: usize) -> Option<&BatchItemResult> {
        self.results.get(index)
    }

    /// The rejected answers with their submission index.
    pub fn rejected(&self) -> impl Iterator<Item = (usize, &ApprovalId, &ItemRejection)> {
        self.results.iter().filter_map(|result| match result {
            BatchItemResult::Rejected {
                index,
                approval_id,
                error,
            } => Some((*index, approval_id, error)),
            BatchItemResult::Answered { .. } => None,
        })
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(tag = "outcome", rename_all = "snake_case")]
pub enum BatchItemResult {
    /// The Controller applied the answer (or replayed an earlier identical
    /// one). `response` is its own answer document.
    Answered {
        index: usize,
        approval_id: ApprovalId,
        option_id: String,
        response: Value,
    },
    /// The Controller refused this answer and changed nothing for it.
    Rejected {
        index: usize,
        approval_id: ApprovalId,
        error: ItemRejection,
    },
}

impl BatchItemResult {
    pub fn index(&self) -> usize {
        match self {
            Self::Answered { index, .. } | Self::Rejected { index, .. } => *index,
        }
    }
}

/// Why one answer was refused, verbatim from the Controller: for a gate
/// refusal the code is `approval_rejected` and `details.reason` is one of
/// `already_answered`, `revoked`, `expired`, `invalid_state`, `stale_epoch`,
/// `stale_attempt`, `stale_grant_version`, `unknown_option`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct ItemRejection {
    pub status: u16,
    pub code: String,
    pub message: String,
    pub details: Value,
}

impl ItemRejection {
    /// `details.reason` when the Controller sent one.
    pub fn reason(&self) -> Option<&str> {
        self.details.get("reason").and_then(Value::as_str)
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct BatchResponseWire {
    task_id: TaskId,
    total: usize,
    succeeded: usize,
    failed: usize,
    results: Vec<BatchResultWire>,
}

/// A successful item is `{index, approval_id, ok, status, response}` and a
/// rejected one `{index, approval_id, ok, status, code, message, details}`;
/// the optional fields let one strict shape read both, and the decoder then
/// insists on exactly the fields that belong with `ok`.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct BatchResultWire {
    index: usize,
    approval_id: ApprovalId,
    ok: bool,
    status: u16,
    #[serde(default)]
    response: Option<Value>,
    #[serde(default)]
    code: Option<String>,
    #[serde(default)]
    message: Option<String>,
    #[serde(default)]
    details: Option<Value>,
}

#[cfg(test)]
mod tests {
    use super::*;

    const TOKEN: &str = "unit-token-7f3a9c";

    fn token() -> DeviceToken {
        DeviceToken::new(TOKEN).unwrap()
    }

    fn client(base_url: &str) -> ControllerClient {
        ControllerClient::new(ClientConfig::new(base_url, token())).expect("client")
    }

    /// A loopback address that accepted connections a moment ago and now
    /// refuses them: bind, read the port, drop the listener.
    fn dead_endpoint() -> String {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        drop(listener);
        format!("http://{address}")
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

    fn try_answer(
        approval_id: &str,
        option_id: &str,
        key: &str,
    ) -> Result<BatchAnswerItem, ClientError> {
        BatchAnswerItem::new(
            ApprovalId::new(approval_id).unwrap(),
            option_id,
            2,
            AttemptId::new("attempt-1").unwrap(),
            3,
            IdempotencyKey::new(key).unwrap(),
        )
    }

    fn submitted() -> Vec<BatchAnswerItem> {
        vec![
            answer("ap-1", "allow_once", "k1"),
            answer("ap-2", "allow_once", "k2"),
            answer("ap-3", "reject_once", "k3"),
        ]
    }

    /// `GET /v1/observability` as `production::build_observability` writes it.
    const OBSERVABILITY: &str = concat!(
        r#"{"schema_version":1,"generated_at_unix_ms":1700000000000,"tenant_id":"tenant-a","#,
        r#""service":{"incarnation":"inc-1","service_blocked":false},"#,
        r#""counters":{"migrations_total":2,"active_migrations":1,"active_tasks":1,"active_executions":1,"#,
        r#""migrations_by_phase":{"preparing":1,"resumed":1},"active_uploads":0,"unconsumed_ready_credentials":1,"#,
        r#""pending_approvals":2,"unknown_effect_reviews":0,"active_fences":0,"frozen_runners":0,"pending_cancels":0,"#,
        r#""dispatches_total":5,"events_total":40,"audits_total":12,"idempotency_records":3,"#,
        r#""approval_idempotency_records":1,"tenant_storage_bytes":4096},"#,
        r#""quotas":{"active_migrations":{"used":1,"limit":64,"remaining":63,"warn_percent":80},"#,
        r#""active_tasks":{"used":1,"limit":64,"remaining":63,"warn_percent":80},"#,
        r#""storage_bytes":{"used":4096,"warn_bytes":1048576,"critical_bytes":10485760}},"#,
        r#""alerts":[{"code":"approvals_pending","severity":"info","detail":"2 approval(s) waiting for a decision"}]}"#
    );

    const ALERTS: &str = r#","alerts":[{"code":"approvals_pending","severity":"info","detail":"2 approval(s) waiting for a decision"}]"#;

    /// `GET /v1/tasks/{id}/approvals` as `Authority::list_pending_approvals`
    /// writes it; the second entry shows an option without `kind` and null
    /// policy fields, exactly as the record serialises them.
    const PENDING: &str = concat!(
        r#"{"task_id":"task-1","attempt_id":null,"count":2,"pending":["#,
        r#"{"approval_id":"ap-1","task_id":"task-1","attempt_id":"attempt-1","execution_epoch":2,"grant_version":3,"#,
        r#""scope":{"tool_class":"terminal","logical_path_prefix":null},"description":"run tests","#,
        r#""options":[{"option_id":"allow_once","label":"Allow once","kind":"allow_once"},{"option_id":"reject_once","label":"Reject","kind":"reject_once"}],"#,
        r#""state":"pending","expires_at_unix_ms":1700000600000,"expired":false,"policy_version":4,"policy_digest":null},"#,
        r#"{"approval_id":"ap-2","task_id":"task-1","attempt_id":"attempt-1","execution_epoch":2,"grant_version":3,"#,
        r#""scope":{"tool_class":"fs.write","logical_path_prefix":"/ws/src"},"description":"edit file","#,
        r#""options":[{"option_id":"allow_once","label":"Allow"}],"#,
        r#""state":"pending","expires_at_unix_ms":1700000600000,"expired":true,"policy_version":null,"policy_digest":null}]}"#
    );

    const ANSWERED_FULL: &str = r#"{"index":0,"approval_id":"ap-1","ok":true,"status":200,"response":{"approval_id":"ap-1","answered":true,"option_id":"allow_once","state":"approved","decision_kind":"human_answered","lease":null,"replayed":false}}"#;
    const REJECTED: &str = r#"{"index":1,"approval_id":"ap-2","ok":false,"status":409,"code":"approval_rejected","message":"approval answer rejected: reason=stale_epoch","details":{"reason":"stale_epoch","details":null}}"#;
    const ANSWERED_LEGACY: &str = r#"{"index":2,"approval_id":"ap-3","ok":true,"status":200,"response":{"approval_id":"ap-3","answered":true,"option_id":"reject_once"}}"#;

    /// `batch-answer` with one gate refusal: the policy-path and the legacy
    /// success shapes side by side.
    fn batch() -> String {
        format!(
            r#"{{"task_id":"task-1","total":3,"succeeded":2,"failed":1,"results":[{ANSWERED_FULL},{REJECTED},{ANSWERED_LEGACY}]}}"#
        )
    }

    #[test]
    fn wire_ids_follow_the_controller_rule() {
        let longest = "a".repeat(128);
        let too_long = "a".repeat(129);
        for valid in ["a", "task_1.v2:x-y", "A", "0", longest.as_str()] {
            assert!(TaskId::new(valid).is_ok(), "{valid:?}");
        }
        for invalid in [
            "",
            too_long.as_str(),
            "../etc",
            "a b",
            "a\nb",
            "é",
            "a/b",
            "a?b",
        ] {
            assert!(TaskId::new(invalid).is_err(), "{invalid:?}");
        }
        assert_eq!(
            TaskId::new("../etc").unwrap_err(),
            ClientError::InvalidInput(
                "task_id \"../etc\" is not a valid wire id (1..=128 bytes of [A-Za-z0-9_.:-])".into()
            )
        );
        // A too-long value is not echoed back in full.
        let error = TaskId::new(too_long).unwrap_err();
        assert!(error.to_string().len() < 200, "{error}");
        // Deserialising validates too: a number or a bad string is refused.
        assert!(serde_json::from_str::<TaskId>("\"ok:id\"").is_ok());
        assert!(serde_json::from_str::<TaskId>("\"bad id\"").is_err());
        assert!(serde_json::from_str::<TaskId>("7").is_err());
        assert!(serde_json::from_str::<Option<AttemptId>>("null").unwrap().is_none());
        assert_eq!(
            serde_json::to_string(&ApprovalId::new("ap-1").unwrap()).unwrap(),
            "\"ap-1\""
        );
        assert_eq!(format!("{}", ApprovalId::new("ap-1").unwrap()), "ap-1");
        assert_eq!(
            format!("{:?}", ApprovalId::new("ap-1").unwrap()),
            "ApprovalId(ap-1)"
        );
    }

    #[test]
    fn the_device_token_never_prints_itself() {
        let token = DeviceToken::new(TOKEN).unwrap();
        assert_eq!(token.expose(), TOKEN);
        assert_eq!(format!("{token}"), "<redacted>");
        assert_eq!(format!("{token:?}"), "DeviceToken(<redacted>)");
        let too_long = "t".repeat(4097);
        for invalid in [
            " ",
            " a",
            "a ",
            "a b",
            "a\r\nb",
            "a\tb",
            "a\u{7f}",
            "tök",
            too_long.as_str(),
        ] {
            let error = DeviceToken::new(invalid).unwrap_err();
            assert!(
                matches!(&error, ClientError::InvalidInput(_)),
                "{invalid:?}: {error:?}"
            );
        }
        // The refusal does not echo a credential back, in any rendering.
        let error = DeviceToken::new("s3cr3t-DO-NOT-PRINT-7f3a9c with space").unwrap_err();
        for shown in [format!("{error}"), format!("{error:?}")] {
            assert!(!shown.contains("s3cr3t-DO-NOT-PRINT"), "{shown}");
        }
        assert!(DeviceToken::new("t".repeat(4096)).is_ok());
        assert_eq!(
            DeviceToken::new("").unwrap_err(),
            ClientError::InvalidInput("device token must not be empty".into())
        );
        let config = ClientConfig::new("http://127.0.0.1:1", token);
        let shown = format!("{config:?}");
        assert!(shown.contains("<redacted>"), "{shown}");
        assert!(!shown.contains(TOKEN), "{shown}");
        let client = ControllerClient::new(config).unwrap();
        assert!(!format!("{client:?}").contains(TOKEN));
    }

    fn sent(kind: TransportKind) -> ClientError {
        ClientError::Transport(TransportError {
            kind,
            message: String::new(),
            request_sent: true,
        })
    }

    fn unsent(kind: TransportKind) -> ClientError {
        ClientError::Transport(TransportError {
            kind,
            message: String::new(),
            request_sent: false,
        })
    }

    fn refused_by_status(status: u16) -> ClientError {
        ClientError::Api(ApiError {
            http_status: status,
            code: "refused".into(),
            message: String::new(),
            operation_id: None,
            authoritative_state_required: false,
            details: Value::Null,
        })
    }

    #[test]
    fn only_sent_requests_have_an_unknown_outcome() {
        for error in [
            ClientError::Config(String::new()),
            ClientError::EndpointDenied {
                host: String::new(),
                address: None,
            },
            ClientError::InvalidInput(String::new()),
            ClientError::BatchTooLarge { count: 65, max: 64 },
            unsent(TransportKind::Resolve),
            unsent(TransportKind::Connect),
            unsent(TransportKind::TimedOut),
            refused_by_status(400),
            refused_by_status(401),
            refused_by_status(404),
            refused_by_status(429),
        ] {
            assert!(!error.outcome_unknown(), "{error:?}");
        }
        for error in [
            sent(TransportKind::TimedOut),
            sent(TransportKind::Closed),
            sent(TransportKind::Io),
            ClientError::ResponseTooLarge {
                section: "body",
                limit: 1,
            },
            ClientError::Protocol(String::new()),
            ClientError::UnsupportedSchema {
                document: "observability",
                observed: 2,
            },
            ClientError::Api(ApiError {
                http_status: 503,
                code: "service_blocked".into(),
                message: String::new(),
                operation_id: None,
                authoritative_state_required: true,
                details: Value::Null,
            }),
            ClientError::Api(ApiError {
                http_status: 502,
                code: ApiError::RAW_CODE.into(),
                message: String::new(),
                operation_id: None,
                authoritative_state_required: true,
                details: Value::Null,
            }),
        ] {
            assert!(error.outcome_unknown(), "{error:?}");
        }
    }

    #[test]
    fn configuration_is_validated_before_any_request() {
        let denied = |config: ClientConfig| ControllerClient::new(config).unwrap_err();
        assert_eq!(
            denied(ClientConfig::new("https://127.0.0.1:1", token())),
            ClientError::Config(
                "https:// is not supported: this client speaks plain HTTP/1.1 only, so terminate TLS on a loopback or private address in front of the Controller".into()
            )
        );
        assert_eq!(
            denied(ClientConfig::new("http://user:pw@127.0.0.1:1", token())),
            ClientError::Config(
                "controller base_url must not carry userinfo, a query or a fragment".into()
            )
        );
        assert_eq!(
            denied(ClientConfig::new("http://127.0.0.1:1/v1", token())),
            ClientError::Config(
                "controller base_url must point at the daemon root; the client adds /v1 itself".into()
            )
        );
        // A token with whitespace cannot even be built, so it can never reach
        // a request header.
        assert_eq!(
            DeviceToken::new("bad token").unwrap_err(),
            ClientError::InvalidInput(
                "device token must be visible ASCII without whitespace".into()
            )
        );
        assert_eq!(
            denied(
                ClientConfig::new("http://127.0.0.1:1", token())
                    .with_connect_timeout(Duration::ZERO)
            ),
            ClientError::Config("controller connect timeout must be greater than zero".into())
        );
        assert_eq!(
            denied(
                ClientConfig::new("http://127.0.0.1:1", token())
                    .with_io_timeout(Duration::ZERO)
            ),
            ClientError::Config("controller I/O timeout must be greater than zero".into())
        );
        // The total deadline may sit below the others: each step then gets
        // the smaller budget, which is a legitimate way to bound a whole
        // exchange.
        let tight = ClientConfig::new("http://127.0.0.1:1", token())
            .with_io_timeout(Duration::from_secs(10))
            .with_total_timeout(Duration::from_millis(400));
        ControllerClient::new(tight).expect("a tight total deadline is valid");
        for limit in [0, HARD_MAX_RESPONSE_BYTES + 1] {
            assert_eq!(
                denied(ClientConfig::new("http://127.0.0.1:1", token()).with_max_response_bytes(limit)),
                ClientError::Config(format!(
                    "controller response limit must be 1..={HARD_MAX_RESPONSE_BYTES} bytes"
                ))
            );
        }
        for fine in [
            ClientConfig::new("http://127.0.0.1:1", token()).with_max_response_bytes(1),
            ClientConfig::new("http://127.0.0.1:1", token())
                .with_max_response_bytes(HARD_MAX_RESPONSE_BYTES),
            ClientConfig::new("http://127.0.0.1:1", token())
                .with_connect_timeout(Duration::from_secs(5))
                .with_io_timeout(Duration::from_secs(5))
                .with_total_timeout(Duration::from_secs(5)),
        ] {
            ControllerClient::new(fine).expect("valid configuration");
        }
        let config = client("http://127.0.0.1:1").config().clone();
        assert_eq!(config.base_url(), "http://127.0.0.1:1");
        assert_eq!(config.host_policy(), HostPolicy::LoopbackAndPrivate);
        assert_eq!(config.connect_timeout(), DEFAULT_CONNECT_TIMEOUT);
        assert_eq!(config.io_timeout(), DEFAULT_IO_TIMEOUT);
        assert_eq!(config.total_timeout(), DEFAULT_TOTAL_TIMEOUT);
        assert_eq!(config.max_response_bytes(), DEFAULT_MAX_RESPONSE_BYTES);
        assert!(config.allowed_public_hosts().is_empty());
    }

    #[test]
    fn public_endpoints_need_an_explicit_allow_list_entry() {
        let public = "http://8.8.8.8:80";
        assert_eq!(
            ControllerClient::new(ClientConfig::new(public, token())).unwrap_err(),
            ClientError::EndpointDenied {
                host: "8.8.8.8".into(),
                address: Some("8.8.8.8".parse().unwrap())
            }
        );
        let named = ControllerClient::new(
            ClientConfig::new(public, token())
                .allow_public_host("8.8.8.8")
                .unwrap(),
        )
        .unwrap();
        assert_eq!(named.config().allowed_public_hosts(), &["8.8.8.8".to_string()]);
        // The entry must match exactly.
        assert!(ControllerClient::new(
            ClientConfig::new(public, token())
                .allow_public_host("8.8.8.9")
                .unwrap()
        )
        .is_err());
        // A CIDR or wildcard is not a host and is refused as an entry.
        for bad in ["8.8.8.0/24", "*.example.com", "ctrl.example:80", ""] {
            assert!(ClientConfig::new(public, token()).allow_public_host(bad).is_err(), "{bad:?}");
        }
        // Private ranges follow the policy; loopback is always fine.
        assert!(ControllerClient::new(ClientConfig::new("http://192.168.1.2:1", token())).is_ok());
        assert!(ControllerClient::new(ClientConfig::new("http://10.0.0.1:1", token())).is_ok());
        assert_eq!(
            ControllerClient::new(
                ClientConfig::new("http://192.168.1.2:1", token())
                    .with_host_policy(HostPolicy::LoopbackOnly)
            )
            .unwrap_err(),
            ClientError::EndpointDenied {
                host: "192.168.1.2".into(),
                address: Some("192.168.1.2".parse().unwrap())
            }
        );
        for loopback in ["http://127.0.0.1:1", "http://127.8.8.8:1", "http://[::1]:1"] {
            assert!(ControllerClient::new(
                ClientConfig::new(loopback, token()).with_host_policy(HostPolicy::LoopbackOnly)
            )
            .is_ok(), "{loopback}");
        }
        // An unspecified address is nobody's endpoint.
        for nobody in ["http://0.0.0.0:1", "http://[::]:1"] {
            assert!(ControllerClient::new(ClientConfig::new(nobody, token())).is_err(), "{nobody}");
        }
        // An IPv4-mapped public address is still that public address.
        assert!(ControllerClient::new(ClientConfig::new("http://[::ffff:8.8.8.8]:1", token())).is_err());
        assert!(ControllerClient::new(
            ClientConfig::new("http://[::ffff:8.8.8.8]:1", token())
                .allow_public_host("::ffff:8.8.8.8")
                .unwrap()
        )
        .is_ok());
        assert!(ControllerClient::new(
            ClientConfig::new("http://[::ffff:127.0.0.1]:1", token())
                .with_host_policy(HostPolicy::LoopbackOnly)
        )
        .is_ok());
    }

    #[test]
    fn observability_is_read_strictly() {
        let client = client("http://127.0.0.1:1");
        let snapshot = client.decode_observability(OBSERVABILITY.as_bytes()).unwrap();
        assert_eq!(snapshot.schema_version, OBSERVABILITY_SCHEMA_VERSION);
        assert_eq!(snapshot.tenant_id.as_str(), "tenant-a");
        assert_eq!(snapshot.service.incarnation, "inc-1");
        assert_eq!(snapshot.counters.pending_approvals, 2);
        assert_eq!(snapshot.counters.approval_idempotency_records, 1);
        assert_eq!(snapshot.counters.migrations_by_phase["resumed"], 1);
        assert_eq!(snapshot.quotas.active_migrations.remaining, 63);
        assert_eq!(snapshot.quotas.storage_bytes.critical_bytes, 10485760);
        assert_eq!(snapshot.alerts[0].severity, Severity::Info);
        assert_eq!(snapshot.alerts[0].code, "approvals_pending");
        assert!(!snapshot.is_service_blocked());
        assert_eq!(snapshot.critical_alerts().count(), 0);

        let blocked = OBSERVABILITY
            .replacen(r#""service_blocked":false"#, r#""service_blocked":true"#, 1)
            .replacen(r#""severity":"info""#, r#""severity":"critical""#, 1);
        let snapshot = client.decode_observability(blocked.as_bytes()).unwrap();
        assert!(snapshot.is_service_blocked());
        assert_eq!(snapshot.critical_alerts().count(), 1);
        // A phase this client has not heard of is counted, not refused.
        let future_phase = OBSERVABILITY.replacen(
            r#""migrations_by_phase":{"preparing":1,"resumed":1}"#,
            r#""migrations_by_phase":{"preparing":1,"teleported":1}"#,
            1,
        );
        assert_eq!(
            client
                .decode_observability(future_phase.as_bytes())
                .unwrap()
                .counters
                .migrations_by_phase["teleported"],
            1
        );

        let bodies = vec![
            // Unknown fields, at every level.
            OBSERVABILITY.replacen("{", r#"{"tenant_wide":{"x":1},"#, 1),
            OBSERVABILITY.replacen(
                r#""service":{"incarnation":"inc-1""#,
                r#""service":{"incarnation":"inc-1","extra":1"#,
                1,
            ),
            OBSERVABILITY.replacen(
                r#""counters":{"migrations_total":2"#,
                r#""counters":{"migrations_total":2,"new_counter":0"#,
                1,
            ),
            OBSERVABILITY.replacen(
                r#"{"code":"approvals_pending""#,
                r#"{"code":"approvals_pending","ttl":1"#,
                1,
            ),
            OBSERVABILITY.replacen(
                r#"{"used":1,"limit":64,"remaining":63,"warn_percent":80}"#,
                r#"{"used":1,"limit":64,"remaining":63,"warn_percent":80,"burst":1}"#,
                1,
            ),
            // Missing fields.
            OBSERVABILITY.replacen(
                r#""service":{"incarnation":"inc-1","service_blocked":false},"#,
                "",
                1,
            ),
            OBSERVABILITY.replacen(r#""unconsumed_ready_credentials":1,"#, "", 1),
            OBSERVABILITY.replacen(ALERTS, "", 1),
            OBSERVABILITY.replacen(
                r#"{"used":1,"limit":64,"remaining":63,"warn_percent":80},"active_tasks""#,
                r#"{"used":1,"limit":64,"remaining":63},"active_tasks""#,
                1,
            ),
            // Wrong types for known fields.
            OBSERVABILITY.replacen(
                r#""generated_at_unix_ms":1700000000000"#,
                r#""generated_at_unix_ms":"1700000000000""#,
                1,
            ),
            OBSERVABILITY.replacen(r#""generated_at_unix_ms":1700000000000"#, r#""generated_at_unix_ms":-1"#, 1),
            OBSERVABILITY.replacen(r#""generated_at_unix_ms":1700000000000"#, r#""generated_at_unix_ms":1.5"#, 1),
            OBSERVABILITY.replacen(r#""active_migrations":1,"active_tasks":1"#, r#""active_migrations":"1","active_tasks":1"#, 1),
            OBSERVABILITY.replacen(r#""service_blocked":false"#, r#""service_blocked":"false""#, 1),
            OBSERVABILITY.replacen(
                r#""migrations_by_phase":{"preparing":1,"resumed":1}"#,
                r#""migrations_by_phase":{"preparing":"1","resumed":1}"#,
                1,
            ),
            OBSERVABILITY.replacen(
                r#""migrations_by_phase":{"preparing":1,"resumed":1}"#,
                r#""migrations_by_phase":[1,1]"#,
                1,
            ),
            OBSERVABILITY.replacen(r#""severity":"info""#, r#""severity":"urgent""#, 1),
            OBSERVABILITY.replacen(ALERTS, r#""alerts":["approvals_pending"]"#, 1),
            OBSERVABILITY.replacen(r#""tenant_id":"tenant-a""#, r#""tenant_id":"tenant a""#, 1),
            OBSERVABILITY.replacen(r#""tenant_id":"tenant-a""#, r#""tenant_id":7"#, 1),
            OBSERVABILITY.replacen(r#""quotas":{"active_migrations":{"used":1"#, r#""quotas":{"active_migrations":{"used":"1""#, 1),
            OBSERVABILITY.replacen(r#""storage_bytes":{"used":4096,"warn_bytes":1048576,"critical_bytes":10485760}"#, r#""storage_bytes":{"used":4096,"warn_bytes":1048576}"#, 1),
            OBSERVABILITY.replacen(r#""incarnation":"inc-1""#, r#""incarnation":null"#, 1),
            OBSERVABILITY.replacen(r#""quotas":{"active_migrations""#, r#""quotas":null,"active_migrations""#, 1),
            // Structural ambiguity.
            OBSERVABILITY.replacen("{", r#"{"schema_version":1,"#, 1),
            OBSERVABILITY.replacen("{", r#"{"alerts":[],"#, 1),
            format!("{OBSERVABILITY}{{}}"),
            String::new(),
            "[]".into(),
            "null".into(),
            "not json".into(),
            "{".into(),
        ];
        for body in &bodies {
            let error = client
                .decode_observability(body.as_bytes())
                .err()
                .unwrap_or_else(|| panic!("accepted {body}"));
            assert!(
                matches!(&error, ClientError::Protocol(message) if message.starts_with("observability")),
                "{body}: {error:?}"
            );
            assert!(error.outcome_unknown(), "{body}");
            assert_eq!(error.code(), "protocol_error");
        }
        for (observed, body) in [
            (2, OBSERVABILITY.replacen(r#""schema_version":1,"generated_at"#, r#""schema_version":2,"generated_at"#, 1)),
            (0, OBSERVABILITY.replacen(r#""schema_version":1,"generated_at"#, r#""schema_version":0,"generated_at"#, 1)),
            (999, OBSERVABILITY.replacen(r#""schema_version":1,"generated_at"#, r#""schema_version":999,"generated_at"#, 1)),
            // A future version with extra fields is still reported as a
            // version problem, not as an unknown field.
            (3, OBSERVABILITY.replacen(r#""schema_version":1,"generated_at"#, r#""schema_version":3,"tenant_wide":{},"generated_at"#, 1)),
        ] {
            assert_eq!(
                client.decode_observability(body.as_bytes()).unwrap_err(),
                ClientError::UnsupportedSchema {
                    document: "observability",
                    observed
                }
            );
        }
        // A wrong-typed version is a malformed document, not a version.
        assert!(matches!(
            client
                .decode_observability(
                    OBSERVABILITY.replacen(r#""schema_version":1,"generated_at"#, r#""schema_version":"1","generated_at"#, 1)
                        .as_bytes()
                )
                .unwrap_err(),
            ClientError::Protocol(_)
        ));
    }

    #[test]
    fn pending_approvals_are_bound_to_the_request() {
        let client = client("http://127.0.0.1:1");
        let task = TaskId::new("task-1").unwrap();
        let queue = client.decode_pending_approvals(&task, None, PENDING.as_bytes()).unwrap();
        assert_eq!(queue.count, 2);
        assert_eq!(queue.attempt_id, None);
        assert_eq!(queue.pending[0].options[0].kind.as_deref(), Some("allow_once"));
        assert_eq!(queue.pending[1].options[0].kind, None);
        assert!(!queue.pending[0].is_expired());
        assert!(queue.pending[1].is_expired());
        assert_eq!(queue.pending[1].scope.logical_path_prefix.as_deref(), Some("/ws/src"));
        assert_eq!(queue.pending[0].policy_version, Some(4));
        assert_eq!(queue.pending[1].policy_digest, None);
        assert!(queue.approval(&ApprovalId::new("ap-2").unwrap()).is_some());
        assert!(queue.approval(&ApprovalId::new("ap-9").unwrap()).is_none());
        assert_eq!(queue.pending[0].option("reject_once").unwrap().label, "Reject");

        // An empty queue is a queue: Ok, empty — never an error, and never
        // confused with one (see the 404 case in the integration tests).
        let empty = r#"{"task_id":"task-1","attempt_id":null,"count":0,"pending":[]}"#;
        let queue = client.decode_pending_approvals(&task, None, empty.as_bytes()).unwrap();
        assert!(queue.is_empty());
        assert_eq!(queue.count, 0);

        // The attempt filter is echoed back; a different filter is a mismatch.
        let attempt = AttemptId::new("attempt-1").unwrap();
        let filtered = PENDING.replacen(r#""attempt_id":null"#, r#""attempt_id":"attempt-1""#, 1);
        assert_eq!(
            client
                .decode_pending_approvals(&task, Some(&attempt), filtered.as_bytes())
                .unwrap()
                .attempt_id
                .as_ref(),
            Some(&attempt)
        );
        let other = AttemptId::new("attempt-2").unwrap();
        let mismatch = client
            .decode_pending_approvals(&task, Some(&other), filtered.as_bytes())
            .unwrap_err();
        assert!(matches!(&mismatch, ClientError::Protocol(message) if message.contains("different attempt")));
        assert!(client.decode_pending_approvals(&task, None, filtered.as_bytes()).is_err());
        assert!(client.decode_pending_approvals(&task, Some(&attempt), empty.as_bytes()).is_err());

        // Option-typed fields may be absent as well as null; that is the one
        // way a field can be missing without the document being malformed.
        let absent = PENDING.replacen(
            r#""scope":{"tool_class":"terminal","logical_path_prefix":null}"#,
            r#""scope":{"tool_class":"terminal"}"#,
            1,
        );
        let queue = client.decode_pending_approvals(&task, None, absent.as_bytes()).unwrap();
        assert_eq!(queue.pending[0].scope.logical_path_prefix, None);
        let null_kind = r#"{"task_id":"task-1","attempt_id":null,"count":1,"pending":[{"approval_id":"ap-1","task_id":"task-1","attempt_id":"attempt-1","execution_epoch":2,"grant_version":3,"scope":{"tool_class":"terminal","logical_path_prefix":null},"description":"run tests","options":[{"option_id":"allow_once","label":"Allow","kind":null}],"state":"pending","expires_at_unix_ms":1,"expired":false,"policy_version":null,"policy_digest":null}]}"#;
        let queue = client.decode_pending_approvals(&task, None, null_kind.as_bytes()).unwrap();
        assert_eq!(queue.pending[0].options[0].kind, None);

        let bodies = vec![
            // Another task's queue, or an entry from another task.
            (PENDING.replacen(r#""task_id":"task-1","attempt_id""#, r#""task_id":"task-9","attempt_id""#, 1), "not the requested"),
            (PENDING.replacen(r#""approval_id":"ap-2","task_id":"task-1""#, r#""approval_id":"ap-2","task_id":"task-9""#, 1), "belongs to task"),
            // Count disagrees with the list, either way round.
            (PENDING.replacen(r#""count":2"#, r#""count":1"#, 1), "count 1 disagrees with 2 entries"),
            (PENDING.replacen(r#""count":2"#, r#""count":3"#, 1), "count 3 disagrees with 2 entries"),
            // Repeated approval.
            (PENDING.replacen(r#""approval_id":"ap-2""#, r#""approval_id":"ap-1""#, 1), "repeats ap-1"),
            // Not pending.
            (PENDING.replacen(r#""state":"pending","#, r#""state":"approved","#, 1), "in state \"approved\""),
            // Options that cannot be told apart, or no usable id.
            (
                PENDING.replacen(
                    r#"{"option_id":"reject_once","label":"Reject","kind":"reject_once"}"#,
                    r#"{"option_id":"allow_once","label":"Reject"}"#,
                    1,
                ),
                "two options with the id \"allow_once\"",
            ),
            (
                PENDING.replacen(r#"{"option_id":"reject_once","label":"Reject","kind":"reject_once"}"#, r#"{"option_id":"","label":"Reject"}"#, 1),
                "an option whose id is empty or longer than",
            ),
            (PENDING.replacen(r#""tool_class":"terminal""#, r#""tool_class":"../shell""#, 1), "malformed scope tool_class"),
            // Schema: unknown, missing and wrong-typed fields.
            (PENDING.replacen(r#"{"approval_id":"ap-1","task_id""#, r#"{"approval_id":"ap-1","answered":false,"task_id""#, 1), "does not match"),
            (PENDING.replacen(r#""expires_at_unix_ms":1700000600000,"expired":false,"#, "", 1), "does not match"),
            (
                PENDING.replacen(
                    r#""execution_epoch":2,"grant_version":3,"scope":{"tool_class":"terminal""#,
                    r#""execution_epoch":"2","grant_version":3,"scope":{"tool_class":"terminal""#,
                    1,
                ),
                "does not match",
            ),
            (PENDING.replacen(r#""expired":true"#, r#""expired":"true""#, 1), "does not match"),
            (PENDING.replacen(r#""policy_version":4"#, r#""policy_version":"4""#, 1), "does not match"),
            (PENDING.replacen(r#""options":[{"option_id":"allow_once","label":"Allow"}]"#, r#""options":"allow_once""#, 1), "does not match"),
            (PENDING.replacen(r#""options":[{"option_id":"allow_once","label":"Allow"}]"#, r#""options":[{"option_id":"allow_once"}]"#, 1), "does not match"),
            (PENDING.replacen(r#""approval_id":"ap-1""#, r#""approval_id":"bad id""#, 1), "does not match"),
            (PENDING.replacen(r#""approval_id":"ap-1""#, r#""approval_id":1"#, 1), "does not match"),
            (PENDING.replacen(r#""attempt_id":null"#, r#""attempt_id":"bad/id""#, 1), "does not match"),
            (PENDING.replacen(r#""count":2"#, r#""count":-1"#, 1), "does not match"),
            (PENDING.replacen(r#"{"option_id":"allow_once","label":"Allow"}"#, r#"{"option_id":"allow_once","label":"Allow","kind":"x","extra":1}"#, 1), "does not match"),
            (PENDING.replacen(r#""scope":{"tool_class":"terminal","logical_path_prefix":null}"#, r#""scope":{"tool_class":"terminal","logical_path_prefix":7}"#, 1), "does not match"),
            // Structure.
            (PENDING.replacen("{", r#"{"attempt_id":"attempt-1","#, 1), "repeats the object key"),
            (PENDING.replacen(r#""approval_id":"ap-1","task_id":"task-1","attempt_id":"attempt-1","execution_epoch":2"#, r#""approval_id":"ap-1","task_id":"task-1","attempt_id":"attempt-1","execution_epoch":2,"execution_epoch":3"#, 1), "repeats the object key"),
            (format!("{PENDING} null"), "trailing data"),
            (format!("{PENDING}{{}}"), "trailing data"),
            ("[]".into(), "does not match"),
            (String::new(), "malformed"),
            ("{".into(), "malformed"),
        ];
        for (body, expected) in &bodies {
            let error = client
                .decode_pending_approvals(&task, None, body.as_bytes())
                .err()
                .unwrap_or_else(|| panic!("accepted {body}"));
            assert!(
                matches!(&error, ClientError::Protocol(message) if message.contains(expected)),
                "{body}: {error:?}"
            );
        }
    }

    #[test]
    fn batch_results_keep_every_rejection() {
        let client = client("http://127.0.0.1:1");
        let task = TaskId::new("task-1").unwrap();
        let outcome = client.decode_batch(&task, &submitted(), batch().as_bytes()).unwrap();
        assert_eq!(outcome.total(), 3);
        assert_eq!(outcome.succeeded(), 2);
        assert_eq!(outcome.failed(), 1);
        assert!(!outcome.is_fully_succeeded());
        assert_eq!(outcome.task_id, task);
        match &outcome.results[0] {
            BatchItemResult::Answered {
                index,
                approval_id,
                option_id,
                response,
            } => {
                assert_eq!(*index, 0);
                assert_eq!(approval_id.as_str(), "ap-1");
                assert_eq!(option_id, "allow_once");
                assert_eq!(response["state"], "approved");
                assert_eq!(response["replayed"], false);
            }
            other => panic!("unexpected {other:?}"),
        }
        match &outcome.results[1] {
            BatchItemResult::Rejected {
                index,
                approval_id,
                error,
            } => {
                assert_eq!(*index, 1);
                assert_eq!(approval_id.as_str(), "ap-2");
                assert_eq!(error.status, 409);
                assert_eq!(error.code, "approval_rejected");
                assert_eq!(
                    error.message,
                    "approval answer rejected: reason=stale_epoch"
                );
                assert_eq!(error.reason(), Some("stale_epoch"));
                assert_eq!(error.details["reason"], "stale_epoch");
            }
            other => panic!("unexpected {other:?}"),
        }
        // The legacy success shape is read as well as the policy-path one.
        match &outcome.results[2] {
            BatchItemResult::Answered { response, .. } => assert_eq!(response["answered"], true),
            other => panic!("unexpected {other:?}"),
        }
        let rejected: Vec<_> = outcome.rejected().collect();
        assert_eq!(rejected.len(), 1);
        assert_eq!((rejected[0].0, rejected[0].1.as_str()), (1, "ap-2"));
        assert_eq!(
            outcome.results.iter().map(BatchItemResult::index).collect::<Vec<_>>(),
            vec![0, 1, 2]
        );
        assert!(outcome.result(1).is_some());
        assert!(outcome.result(3).is_none());

        // Results are reported in submission order whatever order the wire
        // used.
        let shuffled = format!(
            r#"{{"task_id":"task-1","total":3,"succeeded":2,"failed":1,"results":[{ANSWERED_LEGACY},{REJECTED},{ANSWERED_FULL}]}}"#
        );
        let outcome = client.decode_batch(&task, &submitted(), shuffled.as_bytes()).unwrap();
        assert_eq!(
            outcome.results.iter().map(BatchItemResult::index).collect::<Vec<_>>(),
            vec![0, 1, 2]
        );
        assert!(matches!(outcome.results[0], BatchItemResult::Answered { .. }));
        assert!(matches!(outcome.results[1], BatchItemResult::Rejected { .. }));

        // All succeeded, and all rejected, are both just outcomes.
        let all_ok = format!(
            r#"{{"task_id":"task-1","total":1,"succeeded":1,"failed":0,"results":[{ANSWERED_FULL}]}}"#
        );
        let one = vec![answer("ap-1", "allow_once", "k1")];
        let outcome = client.decode_batch(&task, &one, all_ok.as_bytes()).unwrap();
        assert!(outcome.is_fully_succeeded());
        assert_eq!(outcome.failed(), 0);
        let all_rejected = r#"{"task_id":"task-1","total":1,"succeeded":0,"failed":1,"results":[{"index":0,"approval_id":"ap-1","ok":false,"status":404,"code":"approval_not_found","message":"approval not found","details":{}}]}"#;
        let outcome = client.decode_batch(&task, &one, all_rejected.as_bytes()).unwrap();
        assert_eq!(outcome.succeeded(), 0);
        assert_eq!(outcome.failed(), 1);
        assert_eq!(outcome.rejected().next().unwrap().2.reason(), None);
        // An empty batch is an empty outcome.
        let outcome = client
            .decode_batch(&task, &[], br#"{"task_id":"task-1","total":0,"succeeded":0,"failed":0,"results":[]}"#)
            .unwrap();
        assert_eq!(outcome.total(), 0);
        assert!(outcome.is_fully_succeeded());

        // The outcome round-trips for a caller that logs or prints it.
        let outcome = client.decode_batch(&task, &submitted(), batch().as_bytes()).unwrap();
        let printed = serde_json::to_value(&outcome).unwrap();
        assert_eq!(printed["task_id"], "task-1");
        assert_eq!(printed["results"][1]["outcome"], "rejected");
        assert_eq!(printed["results"][1]["error"]["code"], "approval_rejected");
        assert_eq!(printed["results"][0]["outcome"], "answered");
    }

    #[test]
    fn batch_malformed_results_are_errors_with_an_unknown_outcome() {
        let client = client("http://127.0.0.1:1");
        let task = TaskId::new("task-1").unwrap();
        let decoded = |body: &str| client.decode_batch(&task, &submitted(), body.as_bytes());

        let bodies = vec![
            // Another approval than the one submitted at that index.
            (batch().replacen(r#""index":0,"approval_id":"ap-1""#, r#""index":0,"approval_id":"ap-9""#, 1), "names approval ap-9"),
            // A success whose response names another approval or option, or
            // is not an answer.
            (
                batch().replacen(r#""response":{"approval_id":"ap-1","answered":true,"option_id":"allow_once""#, r#""response":{"approval_id":"ap-9","answered":true,"option_id":"allow_once""#, 1),
                "other than the one submitted",
            ),
            (
                batch().replacen(r#""response":{"approval_id":"ap-1","answered":true,"option_id":"allow_once""#, r#""response":{"approval_id":"ap-1","answered":true,"option_id":"reject_once""#, 1),
                "other than the one submitted",
            ),
            (
                batch().replacen(r#""response":{"approval_id":"ap-1","answered":true,"option_id":"allow_once""#, r#""response":{"approval_id":"ap-1","answered":false,"option_id":"allow_once""#, 1),
                "other than the one submitted",
            ),
            (
                batch().replacen(ANSWERED_FULL, r#"{"index":0,"approval_id":"ap-1","ok":true,"status":200,"response":{"state":"approved"}}"#,
                    1,
                ),
                "other than the one submitted",
            ),
            (
                batch().replacen(ANSWERED_FULL, r#"{"index":0,"approval_id":"ap-1","ok":true,"status":200,"response":null}"#,
                    1,
                ),
                "lacks its response",
            ),
            (
                batch().replacen(ANSWERED_FULL, r#"{"index":0,"approval_id":"ap-1","ok":true,"status":200,"response":"approved"}"#,
                    1,
                ),
                "not an object",
            ),
            // Field sets that do not belong with `ok`.
            (
                batch().replacen(r#""ok":true,"status":200,"response":{"approval_id":"ap-1""#, r#""ok":true,"status":200,"code":"x","response":{"approval_id":"ap-1""#, 1),
                "carries failure fields",
            ),
            (
                batch().replacen(r#""ok":true,"status":200,"response":{"approval_id":"ap-1""#, r#""ok":true,"status":201,"response":{"approval_id":"ap-1""#, 1),
                "carries status 201",
            ),
            (
                batch().replacen(r#""ok":false,"status":409,"code":"approval_rejected","message":"approval answer rejected: reason=stale_epoch","details":{"reason":"stale_epoch","details":null}"#, r#""ok":false,"status":409,"code":"approval_rejected","message":"x","details":null,"response":{}"#, 1),
                "carries a response",
            ),
            (
                batch().replacen(r#""ok":false,"status":409,"code":"approval_rejected","#, r#""ok":false,"status":200,"code":"approval_rejected","#, 1),
                "carries status 200",
            ),
            (
                batch().replacen(r#""status":409,"code":"approval_rejected","message":"approval answer rejected: reason=stale_epoch","#, r#""status":409,"message":"approval answer rejected: reason=stale_epoch","#, 1),
                "lacks its code",
            ),
            (
                batch().replacen(r#""code":"approval_rejected","message":"approval answer rejected: reason=stale_epoch","#, r#""code":"approval_rejected","#, 1),
                "lacks its message",
            ),
            // Missing, extra or repeated results.
            (batch().replacen(r#","failed":1"#, r#","failed":1,"extra":true"#, 1), "does not match"),
            (r#"{"task_id":"task-1","total":2,"succeeded":2,"failed":0,"results":[]}"#.into(), "returned 0 results for 3 answers"),
            (
                batch().replacen(
                    REJECTED,
                    r#"{"index":4,"approval_id":"ap-2","ok":false,"status":409,"code":"approval_rejected","message":"m","details":null}"#,
                    1,
                ),
                "names index 4",
            ),
            (batch().replacen(r#""index":2,"approval_id":"ap-3""#, r#""index":1,"approval_id":"ap-3""#, 1), "repeat index 1"),
            // Counts that disagree with the results: the sum, then a count
            // that only the per-item results can contradict.
            (batch().replacen(r#""succeeded":2,"failed":1"#, r#""succeeded":1,"failed":1"#, 1), "counts disagree"),
            (batch().replacen(r#""succeeded":2,"failed":1"#, r#""succeeded":1,"failed":2"#, 1), "succeeded count disagrees"),
            (batch().replacen(r#""total":3"#, r#""total":4"#, 1), "counts disagree"),
            // Another task.
            (batch().replacen(r#""task_id":"task-1""#, r#""task_id":"task-9""#, 1), "not the requested"),
            // Schema and structure.
            (
                batch().replacen(
                    ANSWERED_FULL,
                    r#"{"index":0,"approval_id":"ap-1","ok":true,"status":200,"response":{"approval_id":"ap-1","answered":true,"option_id":"allow_once"},"flag":true}"#,
                    1,
                ),
                "does not match",
            ),
            (batch().replacen(r#""status":200,"response":{"approval_id":"ap-1""#, r#""status":"200","response":{"approval_id":"ap-1""#, 1), "does not match"),
            (batch().replacen(r#""index":0,"approval_id":"ap-1""#, r#""index":-1,"approval_id":"ap-1""#, 1), "does not match"),
            (batch().replacen(r#""index":0,"approval_id":"ap-1""#, r#""index":1.5,"approval_id":"ap-1""#, 1), "does not match"),
            (batch().replacen(r#""ok":true,"status":200,"response":{"approval_id":"ap-1""#, r#""ok":"true","status":200,"response":{"approval_id":"ap-1""#, 1), "does not match"),
            (batch().replacen(r#""index":0,"approval_id":"ap-1""#, r#""index":0,"approval_id":"bad id""#, 1), "does not match"),
            (batch().replacen("{", r#"{"task_id":"task-1","#, 1), "repeats the object key"),
            (
                batch().replacen(r#""option_id":"allow_once","state":"approved","decision_kind""#, r#""option_id":"allow_once","state":"approved","state":"x","decision_kind""#, 1),
                "repeats the object key",
            ),
            (format!("{} null", batch()), "trailing data"),
            ("[]".into(), "does not match"),
            (String::new(), "malformed"),
            ("{".into(), "malformed"),
        ];
        for (body, expected) in &bodies {
            let error = decoded(body).err().unwrap_or_else(|| panic!("accepted {body}"));
            assert!(
                matches!(&error, ClientError::Protocol(message) if message.contains(expected)),
                "{body}: {error:?}"
            );
            assert!(error.outcome_unknown(), "{body}: {error:?}");
        }
    }

    #[test]
    fn oversized_batches_are_refused_before_the_wire() {
        let client = client(&dead_endpoint());
        let task = TaskId::new("task-1").unwrap();
        let many: Vec<BatchAnswerItem> = (0..=MAX_BATCH_APPROVAL_ANSWERS)
            .map(|index| answer("ap-1", "allow_once", &format!("k{index}")))
            .collect();
        assert_eq!(many.len(), MAX_BATCH_APPROVAL_ANSWERS + 1);
        let error = client.batch_answer_approvals(&task, many.clone()).unwrap_err();
        assert_eq!(
            error,
            ClientError::BatchTooLarge {
                count: 65,
                max: 64
            }
        );
        assert_eq!(error.code(), "batch_too_large");
        assert!(!error.outcome_unknown());
        assert_eq!(
            error.to_string(),
            "a batch may carry at most 64 answers, got 65; nothing was sent"
        );
        // Exactly the ceiling is not refused by size: the request leaves and,
        // with nobody listening, fails to connect — after the size check.
        let at_limit: Vec<BatchAnswerItem> = many[..MAX_BATCH_APPROVAL_ANSWERS].to_vec();
        assert!(matches!(
            client.batch_answer_approvals(&task, at_limit).unwrap_err(),
            ClientError::Transport(TransportError {
                kind: TransportKind::Connect,
                request_sent: false,
                ..
            })
        ));
    }

    #[test]
    fn answer_items_validate_and_bind_to_a_listing() {
        let client = client("http://127.0.0.1:1");
        let listed = client
            .decode_pending_approvals(&TaskId::new("task-1").unwrap(), None, PENDING.as_bytes())
            .unwrap();
        let first = &listed.pending[0];
        let bound =
            BatchAnswerItem::for_pending(first, "reject_once", IdempotencyKey::new("k").unwrap())
                .unwrap();
        assert_eq!(bound.approval_id().as_str(), "ap-1");
        assert_eq!(bound.option_id(), "reject_once");
        assert_eq!(bound.execution_epoch(), 2);
        assert_eq!(bound.attempt_id().as_str(), "attempt-1");
        assert_eq!(bound.grant_version(), 3);
        assert_eq!(bound.idempotency_key().as_str(), "k");
        assert_eq!(
            BatchAnswerItem::for_pending(first, "allow_always", IdempotencyKey::new("k").unwrap())
                .unwrap_err(),
            ClientError::InvalidInput(
                r#"option "allow_always" is not offered by approval ap-1"#.into()
            )
        );
        let too_long = "x".repeat(MAX_OPTION_ID_BYTES + 1);
        for bad in ["", too_long.as_str()] {
            let error = try_answer("ap-1", bad, "k").unwrap_err();
            assert!(matches!(&error, ClientError::InvalidInput(_)), "{error:?}");
            assert!(error.to_string().len() < 200, "{error}");
        }
        assert_eq!(
            try_answer("ap-1", "", "k").unwrap_err(),
            ClientError::InvalidInput(r#"option_id "" must be 1..=256 bytes"#.into())
        );
        // Items read from JSON are checked again before they are sent.
        let from_json: BatchAnswerItem = serde_json::from_str(
            r#"{"approval_id":"ap-1","option_id":"","execution_epoch":2,"attempt_id":"attempt-1","grant_version":3,"idempotency_key":"k"}"#,
        )
        .unwrap();
        assert_eq!(
            client
                .batch_answer_approvals(&TaskId::new("task-1").unwrap(), vec![from_json])
                .unwrap_err(),
            ClientError::InvalidInput(r#"option_id "" must be 1..=256 bytes"#.into())
        );
        // The wire shape is exactly the Controller's `BatchAnswerItem`.
        let wire = serde_json::to_string(&answer("ap-1", "allow_once", "k-1")).unwrap();
        assert_eq!(
            wire,
            r#"{"approval_id":"ap-1","option_id":"allow_once","execution_epoch":2,"attempt_id":"attempt-1","grant_version":3,"idempotency_key":"k-1"}"#
        );
        for bad in [
            // Unknown field, missing field, bad id.
            r#"{"approval_id":"ap-1","option_id":"allow_once","execution_epoch":2,"attempt_id":"attempt-1","grant_version":3,"idempotency_key":"k","auto":true}"#,
            r#"{"approval_id":"ap-1","option_id":"allow_once","execution_epoch":2,"attempt_id":"attempt-1","grant_version":3}"#,
            r#"{"approval_id":"bad/id","option_id":"allow_once","execution_epoch":2,"attempt_id":"attempt-1","grant_version":3,"idempotency_key":"k"}"#,
        ] {
            assert!(serde_json::from_str::<BatchAnswerItem>(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn error_envelopes_are_read_from_the_status_and_the_body() {
        let client = client("http://127.0.0.1:1");
        let envelope = |status: u16, body: &str| {
            client.api_error(http::Response {
                status,
                body: body.as_bytes().to_vec(),
            })
        };
        let quota = r#"{"code":"quota_exceeded","message":"tenant active migration quota exceeded (4/4)","operation_id":null,"authoritative_state_required":false,"details":{"scope":"active_migrations","used":4,"limit":4,"operation":"create_migration","tenant_id":"tenant-a","occurred_at_unix_ms":1700000000000},"status":429}"#;
        let error = envelope(429, quota);
        assert_eq!(
            error,
            ClientError::Api(ApiError {
                http_status: 429,
                code: "quota_exceeded".into(),
                message: "tenant active migration quota exceeded (4/4)".into(),
                operation_id: None,
                authoritative_state_required: false,
                details: serde_json::from_str::<Value>(quota).unwrap()["details"].clone(),
            })
        );
        let api = error.api().unwrap();
        assert_eq!(api.kind(), ApiErrorKind::RateLimited);
        assert!(api.envelope_is_valid());
        assert!(!error.outcome_unknown());
        assert_eq!(
            error.to_string(),
            "controller returned HTTP 429 quota_exceeded: tenant active migration quota exceeded (4/4)"
        );
        assert_eq!(error.code(), "api_error");

        let blocked = envelope(
            503,
            r#"{"code":"service_blocked","message":"controller is explicitly blocked after a persistence failure; reopen required","operation_id":"op-1","authoritative_state_required":true,"details":{"blocked":true},"status":503}"#,
        );
        let api = blocked.api().unwrap();
        assert_eq!(api.kind(), ApiErrorKind::Blocked);
        assert_eq!(api.operation_id.as_deref(), Some("op-1"));
        assert!(blocked.outcome_unknown());
        let persisted = envelope(
            503,
            r#"{"code":"persistence_failed","message":"authoritative persistence failed: disk full","operation_id":null,"authoritative_state_required":true,"details":{"blocked":true},"status":503}"#,
        );
        assert_eq!(persisted.api().unwrap().kind(), ApiErrorKind::Blocked);

        let too_large = envelope(
            400,
            r#"{"code":"batch_too_large","message":"batch contains 65 answers, maximum is 64","operation_id":null,"authoritative_state_required":false,"details":{"count":65,"max_batch_size":64},"status":400}"#,
        );
        assert_eq!(too_large.api().unwrap().kind(), ApiErrorKind::BatchTooLarge);
        assert!(!too_large.outcome_unknown());

        let missing = r#"{"code":"task_not_found","message":"task not found","operation_id":null,"authoritative_state_required":false,"details":{},"status":404}"#;
        assert_eq!(envelope(404, missing).api().unwrap().kind(), ApiErrorKind::NotFound);
        let unauthenticated = r#"{"code":"unauthenticated","message":"unknown device credential","operation_id":null,"authoritative_state_required":false,"details":{},"status":401}"#;
        assert_eq!(
            envelope(401, unauthenticated).api().unwrap().kind(),
            ApiErrorKind::Unauthenticated
        );
        assert_eq!(
            envelope(403, &missing.replace("\"status\":404", "\"status\":403")).api().unwrap().kind(),
            ApiErrorKind::Forbidden
        );
        let moved = r#"{"code":"route_moved","message":"moved","operation_id":null,"authoritative_state_required":false,"details":{},"status":307}"#;
        assert_eq!(envelope(307, moved).api().unwrap().kind(), ApiErrorKind::Redirected);
        let unprocessable = r#"{"code":"x","message":"m","operation_id":null,"authoritative_state_required":false,"details":null,"status":422}"#;
        assert_eq!(
            envelope(422, unprocessable).api().unwrap().kind(),
            ApiErrorKind::ClientError
        );
        assert_eq!(envelope(500, "").api().unwrap().kind(), ApiErrorKind::ServerError);
        assert_eq!(envelope(418, "").api().unwrap().kind(), ApiErrorKind::ClientError);
        assert_eq!(envelope(600, "").api().unwrap().kind(), ApiErrorKind::Other);

        // Anything that is not a well-formed envelope for this status is the
        // bare status: an HTML page from a proxy, a non-JSON body, a body
        // whose status disagrees with the status line, an unknown field, a
        // repeated key, or an unboundedly long message.
        let bodies = vec![
            (502, "<html><body>Bad gateway</body></html>".to_string()),
            (503, String::new()),
            (500, "{\"code\":\"internal\"}".to_string()),
            (
                400,
                r#"{"code":"x","message":"m","operation_id":null,"authoritative_state_required":false,"details":null,"status":500}"#.to_string(),
            ),
            (
                400,
                r#"{"code":"x","message":"m","operation_id":null,"authoritative_state_required":false,"details":null,"status":400,"retry":true}"#.to_string(),
            ),
            (
                400,
                r#"{"code":"x","code":"y","message":"m","operation_id":null,"authoritative_state_required":false,"details":null,"status":400}"#.to_string(),
            ),
            (
                400,
                r#"{"code":"","message":"m","operation_id":null,"authoritative_state_required":false,"details":null,"status":400}"#.to_string(),
            ),
            (
                400,
                format!(
                    r#"{{"code":"x","message":"{}","operation_id":null,"authoritative_state_required":false,"details":null,"status":400}}"#,
                    "m".repeat(5000)
                ),
            ),
            (
                400,
                r#"{"code":"x","message":"m","operation_id":null,"authoritative_state_required":"false","details":null,"status":400}"#.to_string(),
            ),
            (
                307,
                r#"{"code":"x","message":"m","operation_id":null,"authoritative_state_required":false,"details":null,"status":308}"#.to_string(),
            ),
        ];
        for (status, body) in &bodies {
            let error = envelope(*status, body);
            let ClientError::Api(api) = &error else { panic!("{error:?}") };
            assert_eq!(api.http_status, *status);
            assert_eq!(api.code, ApiError::RAW_CODE, "{body}");
            assert!(!api.envelope_is_valid());
            assert_eq!(api.details, Value::Null);
            // A 5xx without a readable body leaves the state in question;
            // a 4xx or 3xx is a refusal by status.
            assert_eq!(error.outcome_unknown(), (500..=599).contains(status), "{status} {body}");
            assert_eq!(
                error.to_string(),
                format!("controller returned HTTP {status} without a Controller error envelope")
            );
        }
    }

    #[test]
    fn error_display_and_codes_are_stable() {
        let cases: [(ClientError, &str, &str); 10] = [
            (ClientError::Config("bad".into()), "config_invalid", "controller configuration: bad"),
            (
                ClientError::EndpointDenied {
                    host: "8.8.8.8".into(),
                    address: Some("8.8.8.8".parse().unwrap()),
                },
                "endpoint_denied",
                "controller host 8.8.8.8 resolves to 8.8.8.8, which is outside the loopback/private policy; plain HTTP to a public host needs an explicit allow-list entry",
            ),
            (
                ClientError::EndpointDenied {
                    host: "ctrl.example".into(),
                    address: None,
                },
                "endpoint_denied",
                "controller host ctrl.example is outside the loopback/private policy",
            ),
            (ClientError::InvalidInput("x".into()), "invalid_input", "invalid input: x"),
            (
                ClientError::BatchTooLarge { count: 65, max: 64 },
                "batch_too_large",
                "a batch may carry at most 64 answers, got 65; nothing was sent",
            ),
            (
                ClientError::UnsupportedSchema {
                    document: "observability",
                    observed: 7,
                },
                "unsupported_schema",
                "observability response is schema version 7; this client reads version 1",
            ),
            (
                ClientError::Transport(TransportError {
                    kind: TransportKind::TimedOut,
                    message: "total deadline passed while waiting for response body".into(),
                    request_sent: true,
                }),
                "transport_error",
                "controller transport: TimedOut (request sent): total deadline passed while waiting for response body",
            ),
            (
                ClientError::ResponseTooLarge {
                    section: "body",
                    limit: 1024,
                },
                "response_too_large",
                "controller response body crossed the 1024-byte limit",
            ),
            (ClientError::Protocol("odd".into()), "protocol_error", "controller protocol error: odd"),
            (
                ClientError::Api(ApiError {
                    http_status: 404,
                    code: "task_not_found".into(),
                    message: "task not found".into(),
                    operation_id: None,
                    authoritative_state_required: false,
                    details: Value::Null,
                }),
                "api_error",
                "controller returned HTTP 404 task_not_found: task not found",
            ),
        ];
        for (error, code, text) in cases {
            assert_eq!(error.code(), code);
            assert_eq!(error.to_string(), text);
            assert!(std::error::Error::source(&error).is_none());
        }
    }

    #[test]
    fn request_ids_are_valid_wire_ids_and_unique() {
        let mut seen = std::collections::HashSet::new();
        for _ in 0..1000 {
            let id = next_request_id();
            assert!(is_valid_wire_id(&id), "{id}");
            assert!(seen.insert(id.clone()), "repeated {id}");
        }
        assert!(next_request_id().starts_with("req-eb-"));
    }

    #[test]
    fn the_request_envelope_carries_every_field() {
        let client = client("http://127.0.0.1:1");
        let task = TaskId::new("task-1").unwrap();
        let envelope = client.envelope(&task, json!({ "answers": [] }));
        let object = envelope.as_object().unwrap();
        assert_eq!(object.len(), 9);
        for key in [
            "protocol_version",
            "request_id",
            "idempotency_key",
            "task_id",
            "execution_id",
            "migration_id",
            "execution_epoch",
            "expected_state_version",
            "body",
        ] {
            assert!(object.contains_key(key), "{key}");
        }
        assert_eq!(envelope["protocol_version"], 1);
        assert_eq!(envelope["idempotency_key"], Value::Null);
        assert_eq!(envelope["task_id"], "task-1");
        assert!(is_valid_wire_id(envelope["request_id"].as_str().unwrap()));
        // It survives a text round trip unchanged.
        let text = serde_json::to_string(&envelope).unwrap();
        let back: serde_json::Value = serde_json::from_str(&text).unwrap();
        assert_eq!(back, envelope);
    }
}
