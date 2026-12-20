//! `host.invoke` frame protocol, central-registry gate, rejection events and
//! fallback records (EvoPlugin-Spec §6.5 / §6.7).
//!
//! The module is self-contained and injectable: approval state, capability
//! declarations, rejection persistence/events and service execution all come
//! through traits so the six-step gate is testable without the plugin
//! registry or EvoBuddy#75 phase-2 storage.

use std::time::{SystemTime, UNIX_EPOCH};

use eb_api::registry::{
    HostInvokeEntry, HOST_CAPABILITY_CATALOG, HOST_INVOKE_METHODS, HOST_INVOKE_MUTATION_METHODS,
};
use serde_json::{json, Map, Value};

use crate::spool;

pub const INTERFACE: &str = "host.invoke";
pub const ERROR_INVALID_REQUEST: i64 = -32600;
pub const ERROR_METHOD_NOT_FOUND: i64 = -32601;
pub const ERROR_INVALID_PARAMS: i64 = -32602;
pub const ERROR_REJECTED: i64 = -32000;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RejectionReason {
    Disabled,
    Undeclared,
    NotApproved,
    Revoked,
    FingerprintChanged,
    IntegrityUnavailable,
}

impl RejectionReason {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Disabled => "disabled",
            Self::Undeclared => "undeclared",
            Self::NotApproved => "not_approved",
            Self::Revoked => "revoked",
            Self::FingerprintChanged => "fingerprint_changed",
            Self::IntegrityUnavailable => "integrity_unavailable",
        }
    }

    pub(crate) fn parse(value: &str) -> Option<Self> {
        match value {
            "disabled" => Some(Self::Disabled),
            "undeclared" => Some(Self::Undeclared),
            "not_approved" => Some(Self::NotApproved),
            "revoked" => Some(Self::Revoked),
            "fingerprint_changed" => Some(Self::FingerprintChanged),
            "integrity_unavailable" => Some(Self::IntegrityUnavailable),
            _ => None,
        }
    }
}

/// One authorization rejection: the same field contract is used by the
/// `plugin.call_rejected` event, the host-side fallback record and the error
/// `data` object (EvoPlugin-Spec §6.5).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RejectionRecord {
    pub interface: String,
    pub service: Option<String>,
    pub method: Option<String>,
    pub capability: Option<String>,
    pub reason: RejectionReason,
    pub code: i64,
    pub at: String,
}

impl RejectionRecord {
    fn new(
        service: Option<String>,
        method: Option<String>,
        capability: Option<String>,
        reason: RejectionReason,
    ) -> Self {
        Self {
            interface: INTERFACE.to_string(),
            service,
            method,
            capability,
            reason,
            code: ERROR_REJECTED,
            at: utc_timestamp_now(),
        }
    }

    pub fn payload(&self) -> Value {
        json!({
            "interface": self.interface,
            "service": self.service,
            "method": self.method,
            "capability": self.capability,
            "reason": self.reason.as_str(),
            "code": self.code,
            "at": self.at,
        })
    }

    pub fn data(&self) -> Value {
        json!({
            "service": self.service,
            "method": self.method,
            "capability": self.capability,
            "reason": self.reason.as_str(),
        })
    }
}

/// Approval state reported by the injectable approval store (§6.4).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ApprovalState {
    Approved,
    Pending,
    Revoked,
    Invalid,
    Unavailable,
}

/// Outcome of rechecking the current declaration/content fingerprint against
/// the approved fingerprint. Only consulted when `state == Approved`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FingerprintCheck {
    Matching,
    Changed,
    Unavailable,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ApprovalReport {
    pub state: ApprovalState,
    pub fingerprint: FingerprintCheck,
}

impl ApprovalReport {
    pub fn approved() -> Self {
        Self {
            state: ApprovalState::Approved,
            fingerprint: FingerprintCheck::Matching,
        }
    }

    pub fn pending() -> Self {
        Self {
            state: ApprovalState::Pending,
            fingerprint: FingerprintCheck::Matching,
        }
    }

    pub fn unavailable() -> Self {
        Self {
            state: ApprovalState::Unavailable,
            fingerprint: FingerprintCheck::Unavailable,
        }
    }
}

/// Host-side dependencies of the authorization gate. `approval_report` must
/// re-read the approval store and re-evaluate the current fingerprint/content
/// hash on every call — no cross-call cache (§6.6).
pub trait HostInvokeHost: Send + Sync {
    fn is_disabled(&self, plugin_id: &str) -> bool;
    fn declared_capabilities(&self, plugin_id: &str) -> Vec<String>;
    fn approval_report(&self, plugin_id: &str) -> ApprovalReport;
    /// Second fingerprint/approval verification immediately before execution
    /// (TOCTOU guard). Returning `Some(reason)` rejects the call with that
    /// reason and never invokes the executor.
    fn recheck_before_invoke(&self, _plugin_id: &str) -> Option<RejectionReason> {
        None
    }
    fn record_rejection(&self, plugin_id: &str, record: &RejectionRecord) -> Result<(), String>;
    fn emit_call_rejected(&self, plugin_id: &str, payload: &Value);
}

/// Service execution failure categories surfaced in `error.data.kind`
/// (§6.7.3). They never push `plugin.call_rejected` and never write a fallback
/// record.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ServiceFailureKind {
    Contention,
    Persistence,
    /// Only for calls confirmed not to have executed (§6.7.1).
    Timeout,
    Unavailable,
}

impl ServiceFailureKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Contention => "contention",
            Self::Persistence => "persistence",
            Self::Timeout => "timeout",
            Self::Unavailable => "unavailable",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum InvokeFailure {
    /// Host service rejected the inner params before side effects; surfaced
    /// as `-32602` with no `data`, event or fallback record.
    InvalidParams(String),
    /// Host service failed while executing; surfaced as `-32000` with
    /// `data = {service, method, kind}`.
    Service {
        kind: ServiceFailureKind,
        message: String,
    },
}

pub trait InvokeExecutor: Send + Sync {
    fn invoke(
        &self,
        plugin_id: &str,
        service: &str,
        method: &str,
        params: &Value,
    ) -> Result<Value, InvokeFailure>;
}

/// Whether a frame must be handled by this module instead of the generic
/// transport path. Requests named `host.invoke` are intercepted before
/// `$eb_file` inlining; frames too malformed to name a method enter here only
/// when they look like a request (`id` without `result`/`error`) so they can
/// be classified as `-32600` instead of hijacking genuine responses.
pub fn is_invoke_candidate(frame: &Value) -> bool {
    let Some(object) = frame.as_object() else {
        return false;
    };
    match object.get("method") {
        Some(Value::String(method)) => method == INTERFACE,
        Some(_) | None => {
            object.contains_key("id")
                && !object.contains_key("result")
                && !object.contains_key("error")
        }
    }
}

pub struct HostInvokeGate<'a> {
    host: &'a dyn HostInvokeHost,
    executor: &'a dyn InvokeExecutor,
    methods: &'a [HostInvokeEntry],
    unopened_mutations: &'a [HostInvokeEntry],
    capability_catalog: &'a [&'a str],
    host_version: &'a str,
}

impl<'a> HostInvokeGate<'a> {
    pub fn new(host: &'a dyn HostInvokeHost, executor: &'a dyn InvokeExecutor) -> Self {
        Self::with_profile(
            host,
            executor,
            HOST_INVOKE_METHODS,
            HOST_CAPABILITY_CATALOG,
            env!("CARGO_PKG_VERSION"),
        )
        .with_unopened_mutations(HOST_INVOKE_MUTATION_METHODS)
    }

    pub fn with_profile(
        host: &'a dyn HostInvokeHost,
        executor: &'a dyn InvokeExecutor,
        methods: &'a [HostInvokeEntry],
        capability_catalog: &'a [&'a str],
        host_version: &'a str,
    ) -> Self {
        Self {
            host,
            executor,
            methods,
            unopened_mutations: &[],
            capability_catalog,
            host_version,
        }
    }

    /// Install the reserved `mutation = true` table (registry entries that are
    /// visible to the UI but must be refused as `not_registered` at gate step
    /// 3 until their authorization surface lands, §6.7.1).
    pub fn with_unopened_mutations(mut self, entries: &'a [HostInvokeEntry]) -> Self {
        self.unopened_mutations = entries;
        self
    }

    /// Handle one inbound frame. Returns `None` when the frame needs no
    /// response (genuine notification, unreadable id, or a frame this module
    /// does not own).
    pub fn handle_frame(&self, plugin_id: &str, frame: &Value) -> Option<Value> {
        let object = frame.as_object()?;
        let id = match object.get("method") {
            Some(Value::String(method)) if method == INTERFACE => {
                let id = extract_id(object.get("id"))?;
                if object.get("id").is_none() {
                    // Notification: no response and no gate entry (§6.7.1).
                    return None;
                }
                id
            }
            Some(Value::String(_)) => return None,
            _ => {
                // Frame-level invalid: missing or non-string method.
                let id = extract_id(object.get("id"))?;
                return Some(error_response(
                    id,
                    ERROR_INVALID_REQUEST,
                    "invalid request frame: method must be a string",
                    None,
                ));
            }
        };
        Some(self.handle_invoke(plugin_id, object, id))
    }

    fn handle_invoke(&self, plugin_id: &str, frame: &Map<String, Value>, id: Value) -> Value {
        let raw_params = frame.get("params");
        let (raw_service, raw_method) = extract_service_method(raw_params);

        // Step 1: disabled check precedes frame-shape validation and registry
        // lookup; the capability is always null here (§6.5, §6.7.3).
        if self.host.is_disabled(plugin_id) {
            return self.reject_auth(
                plugin_id,
                id,
                RejectionReason::Disabled,
                raw_service,
                raw_method,
                None,
            );
        }

        // Step 2: frame shape validation.
        if frame.get("jsonrpc").and_then(Value::as_str) != Some("2.0") {
            return error_response(
                id,
                ERROR_INVALID_REQUEST,
                "invalid request frame: jsonrpc must be \"2.0\"",
                None,
            );
        }
        if matches!(frame.get("id"), Some(Value::Null)) {
            return error_response(
                id,
                ERROR_INVALID_REQUEST,
                "invalid request frame: id must not be null",
                None,
            );
        }
        let params = match raw_params {
            Some(Value::Object(params)) => params,
            _ => {
                return error_response(
                    id,
                    ERROR_INVALID_PARAMS,
                    "host.invoke params must be an object",
                    None,
                );
            }
        };
        for key in params.keys() {
            if !matches!(key.as_str(), "service" | "method" | "params") {
                return error_response(
                    id,
                    ERROR_INVALID_PARAMS,
                    format!("host.invoke params has unknown member '{key}'"),
                    None,
                );
            }
        }
        let service = match params.get("service").and_then(Value::as_str) {
            Some(service) => service.to_string(),
            None => {
                return error_response(
                    id,
                    ERROR_INVALID_PARAMS,
                    "host.invoke params.service must be a string",
                    None,
                );
            }
        };
        let method = match params.get("method").and_then(Value::as_str) {
            Some(method) => method.to_string(),
            None => {
                return error_response(
                    id,
                    ERROR_INVALID_PARAMS,
                    "host.invoke params.method must be a string",
                    None,
                );
            }
        };
        let inner = match params.get("params") {
            Some(Value::Object(inner)) => Value::Object(inner.clone()),
            Some(_) => {
                return error_response(
                    id,
                    ERROR_INVALID_PARAMS,
                    "host.invoke params.params must be an object",
                    None,
                );
            }
            None => {
                return error_response(
                    id,
                    ERROR_INVALID_PARAMS,
                    "host.invoke params.params is required",
                    None,
                );
            }
        };
        if spool::has_reference(&inner) {
            return error_response(
                id,
                ERROR_INVALID_PARAMS,
                "host.invoke params.params must be inline; $eb_file references are not accepted",
                None,
            );
        }

        // Step 3: registry lookup with host-version lower bound. Reserved
        // mutation=true entries are not open: they stay out of the executable
        // table and are refused here as `not_registered` without reading the
        // approval store, pushing `plugin.call_rejected` or writing a fallback
        // record (step 3 is not an authorization rejection, §6.7.3).
        let entry = match self.lookup(&service, &method) {
            Some(entry) if host_at_least(self.host_version, entry.since) => entry,
            _ => {
                if let Some(entry) = self
                    .lookup_unopened_mutation(&service, &method)
                    .filter(|entry| host_at_least(self.host_version, entry.since))
                {
                    eprintln!("{}", unopened_mutation_audit(plugin_id, entry));
                    return error_response(
                        id,
                        ERROR_METHOD_NOT_FOUND,
                        format!(
                            "host.invoke method '{service}.{method}' is not open (mutation=true, not_registered)"
                        ),
                        None,
                    );
                }
                return error_response(
                    id,
                    ERROR_METHOD_NOT_FOUND,
                    format!("unknown host.invoke method '{service}.{method}'"),
                    None,
                );
            }
        };

        // Step 4: capability declaration ownership. Does not read the approval
        // record, so declared-but-unapproved still reaches step 5.
        let declared = self.host.declared_capabilities(plugin_id);
        let in_declaration = declared.iter().any(|cap| cap == entry.capability);
        let in_catalog = self
            .capability_catalog
            .iter()
            .any(|cap| *cap == entry.capability);
        if !in_declaration || !in_catalog {
            return self.reject_auth(
                plugin_id,
                id,
                RejectionReason::Undeclared,
                Some(service),
                Some(method),
                Some(entry.capability.to_string()),
            );
        }

        // Step 5: fresh approval status and fingerprint/content recheck.
        let report = self.host.approval_report(plugin_id);
        if let Some(reason) = rejection_for_report(report) {
            return self.reject_auth(
                plugin_id,
                id,
                reason,
                Some(service),
                Some(method),
                Some(entry.capability.to_string()),
            );
        }

        // Step 5b: recheck immediately before the side effect (TOCTOU).
        if let Some(reason) = self.host.recheck_before_invoke(plugin_id) {
            return self.reject_auth(
                plugin_id,
                id,
                reason,
                Some(service),
                Some(method),
                Some(entry.capability.to_string()),
            );
        }

        // Step 6: execute; service failures are classified by `kind`, never as
        // authorization rejections.
        match self.executor.invoke(plugin_id, &service, &method, &inner) {
            Ok(result) => result_response(id, result),
            Err(InvokeFailure::InvalidParams(message)) => {
                error_response(id, ERROR_INVALID_PARAMS, message, None)
            }
            Err(InvokeFailure::Service { kind, message }) => {
                let message = if message.trim().is_empty() {
                    format!("host.invoke service failure ({})", kind.as_str())
                } else {
                    message
                };
                error_response(
                    id,
                    ERROR_REJECTED,
                    message,
                    Some(json!({
                        "service": service,
                        "method": method,
                        "kind": kind.as_str(),
                    })),
                )
            }
        }
    }

    fn lookup(&self, service: &str, method: &str) -> Option<&HostInvokeEntry> {
        self.methods
            .iter()
            .find(|entry| entry.service == service && entry.method == method)
    }

    fn lookup_unopened_mutation(&self, service: &str, method: &str) -> Option<&HostInvokeEntry> {
        self.unopened_mutations
            .iter()
            .find(|entry| entry.mutation && entry.service == service && entry.method == method)
    }

    fn reject_auth(
        &self,
        plugin_id: &str,
        id: Value,
        reason: RejectionReason,
        service: Option<String>,
        method: Option<String>,
        capability: Option<String>,
    ) -> Value {
        let record = RejectionRecord::new(service, method, capability, reason);
        let persistence_error = self.host.record_rejection(plugin_id, &record).err();
        let payload = record.payload();
        eprintln!(
            "{}",
            json!({
                "event": "plugin.call_rejected",
                "plugin": plugin_id,
                "record": payload,
            })
        );
        self.host.emit_call_rejected(plugin_id, &payload);

        let mut message = rejection_message(plugin_id, &record);
        if let Some(error) = persistence_error {
            eprintln!(
                "{}",
                json!({
                    "event": "plugin.call_rejected.fallback_record_failed",
                    "plugin": plugin_id,
                    "error": error,
                })
            );
            message.push_str(&format!("；兜底拒绝记录写入失败：{error}"));
        }
        error_response(id, ERROR_REJECTED, message, Some(record.data()))
    }
}

/// Metadata-only audit line for a refused unopened mutation method. The
/// payload never carries inner params; it records only the registry identity,
/// the `not_registered` reason and the timestamp.
pub fn unopened_mutation_audit(plugin_id: &str, entry: &HostInvokeEntry) -> Value {
    json!({
        "event": "plugin.host_invoke_method_unopened",
        "plugin": plugin_id,
        "interface": INTERFACE,
        "service": entry.service,
        "method": entry.method,
        "capability": entry.capability,
        "mutation": entry.mutation,
        "idempotent": entry.idempotent,
        "since": entry.since,
        "reason": "not_registered",
        "at": utc_timestamp_now(),
    })
}

/// §6.5 state → reason mapping. Row order follows the normative table.
pub fn rejection_for_report(report: ApprovalReport) -> Option<RejectionReason> {
    match report.state {
        ApprovalState::Pending => Some(RejectionReason::NotApproved),
        ApprovalState::Revoked => Some(RejectionReason::Revoked),
        ApprovalState::Invalid => Some(RejectionReason::FingerprintChanged),
        ApprovalState::Unavailable => Some(RejectionReason::IntegrityUnavailable),
        ApprovalState::Approved => match report.fingerprint {
            FingerprintCheck::Matching => None,
            FingerprintCheck::Changed => Some(RejectionReason::FingerprintChanged),
            FingerprintCheck::Unavailable => Some(RejectionReason::IntegrityUnavailable),
        },
    }
}

fn extract_id(id: Option<&Value>) -> Option<Value> {
    match id {
        Some(Value::Null) => Some(Value::Null),
        Some(Value::String(id)) => Some(Value::String(id.clone())),
        Some(Value::Number(id)) => Some(Value::Number(id.clone())),
        _ => None,
    }
}

fn extract_service_method(params: Option<&Value>) -> (Option<String>, Option<String>) {
    let Some(object) = params.and_then(Value::as_object) else {
        return (None, None);
    };
    let service = object
        .get("service")
        .and_then(Value::as_str)
        .map(str::to_string);
    let method = object
        .get("method")
        .and_then(Value::as_str)
        .map(str::to_string);
    (service, method)
}

fn rejection_message(plugin_id: &str, record: &RejectionRecord) -> String {
    let capability = record.capability.as_deref().unwrap_or("");
    let target = match (record.service.as_deref(), record.method.as_deref()) {
        (Some(service), Some(method)) => format!("{service}.{method}"),
        _ => INTERFACE.to_string(),
    };
    match record.reason {
        RejectionReason::Disabled => format!("插件 '{plugin_id}' 已被禁用"),
        RejectionReason::Undeclared => {
            format!(
                "插件 '{plugin_id}' 未声明受控能力 '{capability}'，拒绝 {target} 调用 (undeclared)"
            )
        }
        RejectionReason::NotApproved => {
            format!("插件 '{plugin_id}' 尚未批准受控能力 '{capability}'，拒绝 {target} 调用 (not_approved)")
        }
        RejectionReason::Revoked => {
            format!("插件 '{plugin_id}' 对受控能力 '{capability}' 的批准已撤销，拒绝 {target} 调用 (revoked)")
        }
        RejectionReason::FingerprintChanged => {
            format!("插件 '{plugin_id}' 的声明或内容指纹已变化，批准失效，拒绝 {target} 调用 (fingerprint_changed)")
        }
        RejectionReason::IntegrityUnavailable => {
            format!(
                "插件 '{plugin_id}' 的内容完整性不可用，拒绝 {target} 调用 (integrity_unavailable)"
            )
        }
    }
}

fn error_response(id: Value, code: i64, message: impl Into<String>, data: Option<Value>) -> Value {
    let mut error = Map::new();
    error.insert("code".to_string(), json!(code));
    error.insert("message".to_string(), json!(message.into()));
    if let Some(data) = data {
        error.insert("data".to_string(), data);
    }
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "error": Value::Object(error),
    })
}

fn result_response(id: Value, result: Value) -> Value {
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "result": result,
    })
}

fn host_at_least(host: &str, since: &str) -> bool {
    match (parse_version(host), parse_version(since)) {
        (Some(host), Some(since)) => host >= since,
        _ => false,
    }
}

fn parse_version(raw: &str) -> Option<(u64, u64, u64)> {
    let mut parts = raw.split('.');
    let major = parse_version_part(parts.next()?)?;
    let minor = parse_version_part(parts.next()?)?;
    let patch = parse_version_part(parts.next()?)?;
    if parts.next().is_some() {
        return None;
    }
    Some((major, minor, patch))
}

fn parse_version_part(part: &str) -> Option<u64> {
    if part.is_empty() || !part.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    part.parse().ok()
}

pub fn utc_timestamp_now() -> String {
    let seconds = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_secs())
        .unwrap_or(0);
    format_utc(seconds)
}

pub(crate) fn format_utc(seconds: u64) -> String {
    let days = (seconds / 86_400) as i64;
    let secs_of_day = seconds % 86_400;
    let (hour, minute, second) = (
        secs_of_day / 3_600,
        (secs_of_day % 3_600) / 60,
        secs_of_day % 60,
    );
    let (year, month, day) = civil_from_days(days);
    format!("{year:04}-{month:02}-{day:02}T{hour:02}:{minute:02}:{second:02}Z")
}

// Howard Hinnant's days-from-civil inverse; avoids pulling in a datetime crate
// just for a diagnostic timestamp.
fn civil_from_days(days: i64) -> (i64, u32, u32) {
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    (if m <= 2 { y + 1 } else { y }, m, d)
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex};

    use super::*;

    const TEST_METHODS: &[HostInvokeEntry] = &[
        HostInvokeEntry {
            service: "probe",
            method: "read",
            capability: "probe.read",
            mutation: false,
            idempotent: true,
            since: "0.7.42",
        },
        HostInvokeEntry {
            service: "probe",
            method: "future",
            capability: "probe.read",
            mutation: false,
            idempotent: true,
            since: "99.0.0",
        },
        HostInvokeEntry {
            service: "probe",
            method: "unknown-cap",
            capability: "vendor.unknown",
            mutation: false,
            idempotent: true,
            since: "0.7.42",
        },
    ];
    const TEST_CATALOG: &[&str] = &["probe.read"];

    const TEST_UNOPENED_MUTATIONS: &[HostInvokeEntry] = &[
        HostInvokeEntry {
            service: "probe",
            method: "write",
            capability: "probe.read",
            mutation: true,
            idempotent: false,
            since: "0.7.42",
        },
        HostInvokeEntry {
            service: "probe",
            method: "future-write",
            capability: "probe.read",
            mutation: true,
            idempotent: false,
            since: "99.0.0",
        },
    ];

    const TEST_OPEN_MUTATION: &[HostInvokeEntry] = &[
        HostInvokeEntry {
            service: "probe",
            method: "read",
            capability: "probe.read",
            mutation: false,
            idempotent: true,
            since: "0.7.42",
        },
        HostInvokeEntry {
            service: "probe",
            method: "write",
            capability: "probe.read",
            mutation: true,
            idempotent: false,
            since: "0.7.42",
        },
    ];

    struct StubState {
        disabled: bool,
        declared: Vec<String>,
        report: ApprovalReport,
        disabled_calls: usize,
        declaration_calls: usize,
        approval_calls: usize,
        record_failure: Option<String>,
        records: Vec<(String, RejectionRecord)>,
        events: Vec<(String, Value)>,
    }

    struct StubHost {
        state: Mutex<StubState>,
    }

    impl StubHost {
        fn new() -> Arc<Self> {
            Arc::new(Self {
                state: Mutex::new(StubState {
                    disabled: false,
                    declared: vec!["probe.read".to_string()],
                    report: ApprovalReport::approved(),
                    disabled_calls: 0,
                    declaration_calls: 0,
                    approval_calls: 0,
                    record_failure: None,
                    records: Vec::new(),
                    events: Vec::new(),
                }),
            })
        }

        fn set_declared(&self, declared: &[&str]) {
            self.state.lock().unwrap().declared = declared.iter().map(|s| s.to_string()).collect();
        }

        fn set_report(&self, report: ApprovalReport) {
            self.state.lock().unwrap().report = report;
        }

        fn set_disabled(&self, disabled: bool) {
            self.state.lock().unwrap().disabled = disabled;
        }

        fn set_record_failure(&self, failure: Option<&str>) {
            self.state.lock().unwrap().record_failure = failure.map(str::to_string);
        }

        fn counts(&self) -> (usize, usize, usize) {
            let state = self.state.lock().unwrap();
            (
                state.disabled_calls,
                state.declaration_calls,
                state.approval_calls,
            )
        }

        fn records(&self) -> Vec<RejectionRecord> {
            self.state
                .lock()
                .unwrap()
                .records
                .iter()
                .map(|(_, record)| record.clone())
                .collect()
        }

        fn events(&self) -> Vec<(String, Value)> {
            self.state.lock().unwrap().events.clone()
        }
    }

    impl HostInvokeHost for StubHost {
        fn is_disabled(&self, _plugin_id: &str) -> bool {
            let mut state = self.state.lock().unwrap();
            state.disabled_calls += 1;
            state.disabled
        }

        fn declared_capabilities(&self, _plugin_id: &str) -> Vec<String> {
            let mut state = self.state.lock().unwrap();
            state.declaration_calls += 1;
            state.declared.clone()
        }

        fn approval_report(&self, _plugin_id: &str) -> ApprovalReport {
            let mut state = self.state.lock().unwrap();
            state.approval_calls += 1;
            state.report
        }

        fn record_rejection(
            &self,
            plugin_id: &str,
            record: &RejectionRecord,
        ) -> Result<(), String> {
            let mut state = self.state.lock().unwrap();
            if let Some(failure) = state.record_failure.clone() {
                return Err(failure);
            }
            state.records.push((plugin_id.to_string(), record.clone()));
            Ok(())
        }

        fn emit_call_rejected(&self, plugin_id: &str, payload: &Value) {
            self.state
                .lock()
                .unwrap()
                .events
                .push((plugin_id.to_string(), payload.clone()));
        }
    }

    struct ExecState {
        result: Result<Value, InvokeFailure>,
        calls: Vec<(String, String, String, Value)>,
    }

    struct StubExecutor {
        state: Mutex<ExecState>,
    }

    impl StubExecutor {
        fn ok() -> Arc<Self> {
            Arc::new(Self {
                state: Mutex::new(ExecState {
                    result: Ok(json!({ "ok": true })),
                    calls: Vec::new(),
                }),
            })
        }

        fn failing(failure: InvokeFailure) -> Arc<Self> {
            Arc::new(Self {
                state: Mutex::new(ExecState {
                    result: Err(failure),
                    calls: Vec::new(),
                }),
            })
        }

        fn calls(&self) -> Vec<(String, String, String, Value)> {
            self.state.lock().unwrap().calls.clone()
        }
    }

    impl InvokeExecutor for StubExecutor {
        fn invoke(
            &self,
            plugin_id: &str,
            service: &str,
            method: &str,
            params: &Value,
        ) -> Result<Value, InvokeFailure> {
            let mut state = self.state.lock().unwrap();
            state.calls.push((
                plugin_id.to_string(),
                service.to_string(),
                method.to_string(),
                params.clone(),
            ));
            state.result.clone()
        }
    }

    fn invoke_frame(id: Value, service: &str, method: &str, params: Value) -> Value {
        json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": "host.invoke",
            "params": {
                "service": service,
                "method": method,
                "params": params,
            },
        })
    }

    fn probe_frame(id: Value) -> Value {
        invoke_frame(id, "probe", "read", json!({ "q": 1 }))
    }

    fn gate<'a>(host: &'a StubHost, executor: &'a StubExecutor) -> HostInvokeGate<'a> {
        HostInvokeGate::with_profile(host, executor, TEST_METHODS, TEST_CATALOG, "0.7.42")
    }

    fn error_of(response: &Value) -> &Value {
        response.get("error").expect("error response")
    }

    fn error_code(response: &Value) -> i64 {
        error_of(response)
            .get("code")
            .and_then(Value::as_i64)
            .expect("error code")
    }

    fn assert_no_rejection_side_effects(host: &StubHost, executor: &StubExecutor) {
        assert!(host.records().is_empty(), "unexpected fallback record");
        assert!(host.events().is_empty(), "unexpected rejection event");
        assert!(executor.calls().is_empty(), "executor must not run");
    }

    fn assert_auth_rejection(
        response: &Value,
        host: &StubHost,
        reason: RejectionReason,
        service: Option<&str>,
        method: Option<&str>,
        capability: Option<&str>,
    ) {
        assert_eq!(response.get("jsonrpc").and_then(Value::as_str), Some("2.0"));
        assert_eq!(error_code(response), ERROR_REJECTED);
        let data = error_of(response).get("data").expect("rejection data");
        assert_eq!(
            data,
            &json!({
                "service": service,
                "method": method,
                "capability": capability,
                "reason": reason.as_str(),
            })
        );
        assert!(error_of(response).get("kind").is_none());
        let records = host.records();
        assert_eq!(records.len(), 1, "one fallback record expected");
        let event_payload = {
            let events = host.events();
            assert_eq!(events.len(), 1, "one rejection event expected");
            assert_eq!(events[0].0, "plugin-test");
            events[0].1.clone()
        };
        let record_payload = records[0].payload();
        assert_eq!(event_payload, record_payload);
        assert_eq!(records[0].interface, INTERFACE);
        assert_eq!(records[0].service.as_deref(), service);
        assert_eq!(records[0].method.as_deref(), method);
        assert_eq!(records[0].capability.as_deref(), capability);
        assert_eq!(records[0].reason, reason);
        assert_eq!(records[0].code, ERROR_REJECTED);
        assert!(records[0].at.ends_with('Z') && records[0].at.len() == 20);
        assert_eq!(
            record_payload
                .as_object()
                .unwrap()
                .keys()
                .map(String::as_str)
                .collect::<std::collections::BTreeSet<_>>(),
            std::collections::BTreeSet::from([
                "interface",
                "service",
                "method",
                "capability",
                "reason",
                "code",
                "at",
            ])
        );
    }

    #[test]
    fn approved_call_executes_and_echoes_id_and_result() {
        let host = StubHost::new();
        let executor = StubExecutor::ok();
        let gate = gate(&host, &executor);
        let response = gate
            .handle_frame("plugin-test", &probe_frame(json!(7)))
            .unwrap();
        assert_eq!(
            response,
            json!({ "jsonrpc": "2.0", "id": 7, "result": { "ok": true } })
        );
        assert_eq!(
            executor.calls(),
            vec![(
                "plugin-test".to_string(),
                "probe".to_string(),
                "read".to_string(),
                json!({ "q": 1 })
            )]
        );
        assert!(host.records().is_empty());
        assert!(host.events().is_empty());
        let (disabled, declared, approval) = host.counts();
        assert_eq!((disabled, declared, approval), (1, 1, 1));
    }

    #[test]
    fn string_id_is_echoed_verbatim() {
        let host = StubHost::new();
        let executor = StubExecutor::ok();
        let gate = gate(&host, &executor);
        let response = gate
            .handle_frame("plugin-test", &probe_frame(json!("call-1")))
            .unwrap();
        assert_eq!(response.get("id"), Some(&json!("call-1")));
    }

    #[test]
    fn notification_without_id_gets_no_response_and_skips_gate() {
        let host = StubHost::new();
        host.set_disabled(true);
        let executor = StubExecutor::ok();
        let gate = gate(&host, &executor);
        let mut frame = probe_frame(json!(1));
        frame.as_object_mut().unwrap().remove("id");
        assert_eq!(gate.handle_frame("plugin-test", &frame), None);
        assert_eq!(host.counts(), (0, 0, 0));
        assert_no_rejection_side_effects(&host, &executor);
    }

    #[test]
    fn null_id_is_invalid_request_with_no_side_effects() {
        let host = StubHost::new();
        let executor = StubExecutor::ok();
        let gate = gate(&host, &executor);
        let response = gate
            .handle_frame("plugin-test", &probe_frame(Value::Null))
            .unwrap();
        assert_eq!(response.get("id"), Some(&Value::Null));
        assert_eq!(error_code(&response), ERROR_INVALID_REQUEST);
        assert!(error_of(&response).get("data").is_none());
        assert_eq!(host.counts(), (1, 0, 0));
        assert_no_rejection_side_effects(&host, &executor);
    }

    #[test]
    fn invalid_or_missing_jsonrpc_is_invalid_request() {
        let host = StubHost::new();
        let executor = StubExecutor::ok();
        let gate = gate(&host, &executor);
        for frame in [
            json!({ "id": 3, "method": "host.invoke", "params": { "service": "probe", "method": "read", "params": {} } }),
            json!({ "jsonrpc": "1.0", "id": 3, "method": "host.invoke", "params": { "service": "probe", "method": "read", "params": {} } }),
            json!({ "jsonrpc": 2.0, "id": 3, "method": "host.invoke", "params": { "service": "probe", "method": "read", "params": {} } }),
        ] {
            let response = gate.handle_frame("plugin-test", &frame).unwrap();
            assert_eq!(response.get("id"), Some(&json!(3)));
            assert_eq!(error_code(&response), ERROR_INVALID_REQUEST);
            assert!(error_of(&response).get("data").is_none());
        }
        assert_no_rejection_side_effects(&host, &executor);
        assert!(host.records().is_empty());
        assert!(host.events().is_empty());
        assert_eq!(host.counts(), (3, 0, 0));
    }

    #[test]
    fn missing_or_non_string_method_is_invalid_request() {
        let host = StubHost::new();
        let executor = StubExecutor::ok();
        let gate = gate(&host, &executor);
        for frame in [
            json!({ "jsonrpc": "2.0", "id": 4, "params": {} }),
            json!({ "jsonrpc": "2.0", "id": 4, "method": 9, "params": {} }),
        ] {
            let response = gate.handle_frame("plugin-test", &frame).unwrap();
            assert_eq!(response.get("id"), Some(&json!(4)));
            assert_eq!(error_code(&response), ERROR_INVALID_REQUEST);
            assert!(error_of(&response).get("data").is_none());
        }
        assert_no_rejection_side_effects(&host, &executor);
        assert!(host.records().is_empty());
        assert!(host.events().is_empty());
        assert_eq!(host.counts(), (0, 0, 0));
    }

    #[test]
    fn unextractable_id_is_ignored_and_other_methods_are_not_owned() {
        let host = StubHost::new();
        let executor = StubExecutor::ok();
        let gate = gate(&host, &executor);
        for frame in [
            json!({ "jsonrpc": "2.0", "id": true, "method": "host.invoke", "params": {} }),
            json!({ "jsonrpc": "2.0", "id": [], "method": "host.invoke", "params": {} }),
            json!({ "jsonrpc": "2.0", "id": 1, "method": "event.emit", "params": {} }),
            json!({ "jsonrpc": "2.0", "id": 1, "method": "rpc.list" }),
        ] {
            assert_eq!(
                gate.handle_frame("plugin-test", &frame),
                None,
                "frame {frame}"
            );
        }
        assert_no_rejection_side_effects(&host, &executor);
        assert_eq!(host.counts(), (0, 0, 0));
    }

    #[test]
    fn params_shape_errors_are_invalid_params_without_side_effects() {
        let host = StubHost::new();
        let executor = StubExecutor::ok();
        let gate = gate(&host, &executor);
        let frames = [
            json!({ "jsonrpc": "2.0", "id": 5, "method": "host.invoke" }),
            json!({ "jsonrpc": "2.0", "id": 5, "method": "host.invoke", "params": [] }),
            json!({ "jsonrpc": "2.0", "id": 5, "method": "host.invoke", "params": {} }),
            json!({ "jsonrpc": "2.0", "id": 5, "method": "host.invoke", "params": { "service": 1, "method": "read", "params": {} } }),
            json!({ "jsonrpc": "2.0", "id": 5, "method": "host.invoke", "params": { "service": "probe", "method": false, "params": {} } }),
            json!({ "jsonrpc": "2.0", "id": 5, "method": "host.invoke", "params": { "service": "probe", "method": "read" } }),
            json!({ "jsonrpc": "2.0", "id": 5, "method": "host.invoke", "params": { "service": "probe", "method": "read", "params": [] } }),
            json!({ "jsonrpc": "2.0", "id": 5, "method": "host.invoke", "params": { "service": "probe", "method": "read", "params": null } }),
            json!({ "jsonrpc": "2.0", "id": 5, "method": "host.invoke", "params": { "service": "probe", "method": "read", "params": {}, "extra": true } }),
        ];
        for frame in frames {
            let response = gate.handle_frame("plugin-test", &frame).unwrap();
            assert_eq!(response.get("id"), Some(&json!(5)));
            assert_eq!(error_code(&response), ERROR_INVALID_PARAMS, "frame {frame}");
            assert!(error_of(&response).get("data").is_none(), "frame {frame}");
        }
        assert_no_rejection_side_effects(&host, &executor);
        assert_eq!(host.counts(), (9, 0, 0));
    }

    #[test]
    fn file_reference_anywhere_in_inner_params_is_invalid_params() {
        let host = StubHost::new();
        let executor = StubExecutor::ok();
        let gate = gate(&host, &executor);
        for params in [
            json!({ "$eb_file": "ref-1" }),
            json!({ "nested": { "deeper": [{ "$eb_file": "ref-2" }] } }),
        ] {
            let response = gate
                .handle_frame(
                    "plugin-test",
                    &invoke_frame(json!(6), "probe", "read", params),
                )
                .unwrap();
            assert_eq!(error_code(&response), ERROR_INVALID_PARAMS);
            assert!(error_of(&response).get("data").is_none());
        }
        assert_no_rejection_side_effects(&host, &executor);
        assert_eq!(host.counts(), (2, 0, 0));
    }

    #[test]
    fn unknown_service_or_method_is_method_not_found() {
        let host = StubHost::new();
        let executor = StubExecutor::ok();
        let gate = gate(&host, &executor);
        for frame in [
            invoke_frame(json!(8), "nope", "read", json!({})),
            invoke_frame(json!(8), "probe", "nope", json!({})),
            invoke_frame(json!(8), "Probe", "read", json!({})),
        ] {
            let response = gate.handle_frame("plugin-test", &frame).unwrap();
            assert_eq!(error_code(&response), ERROR_METHOD_NOT_FOUND);
            assert!(error_of(&response).get("data").is_none());
        }
        assert_no_rejection_side_effects(&host, &executor);
        assert_eq!(host.counts(), (3, 0, 0));
    }

    #[test]
    fn method_above_host_version_is_treated_as_unknown() {
        let host = StubHost::new();
        let executor = StubExecutor::ok();
        let gate = gate(&host, &executor);
        let response = gate
            .handle_frame(
                "plugin-test",
                &invoke_frame(json!(9), "probe", "future", json!({})),
            )
            .unwrap();
        assert_eq!(error_code(&response), ERROR_METHOD_NOT_FOUND);
        assert!(error_of(&response).get("data").is_none());
        assert_no_rejection_side_effects(&host, &executor);
        assert_eq!(host.counts(), (1, 0, 0));
    }

    #[test]
    fn method_at_exact_since_version_is_recognized() {
        let host = StubHost::new();
        let executor = StubExecutor::ok();
        let gate = HostInvokeGate::with_profile(
            host.as_ref(),
            executor.as_ref(),
            TEST_METHODS,
            TEST_CATALOG,
            "0.7.42",
        );
        let response = gate
            .handle_frame(
                "plugin-test",
                &invoke_frame(json!(9), "probe", "read", json!({})),
            )
            .unwrap();
        assert_eq!(response.get("result"), Some(&json!({ "ok": true })));
    }

    #[test]
    fn disabled_rejection_precedes_shape_checks_and_uses_exact_contract() {
        let host = StubHost::new();
        host.set_disabled(true);
        let executor = StubExecutor::ok();
        let gate = gate(&host, &executor);
        let frame = json!({
            "jsonrpc": "1.0",
            "id": 10,
            "method": "host.invoke",
            "params": { "service": "missing", "method": 12, "extra": true },
        });
        let response = gate.handle_frame("plugin-test", &frame).unwrap();
        assert_eq!(error_code(&response), ERROR_REJECTED);
        assert_eq!(
            error_of(&response).get("message").and_then(Value::as_str),
            Some("插件 'plugin-test' 已被禁用")
        );
        assert_auth_rejection(
            &response,
            &host,
            RejectionReason::Disabled,
            Some("missing"),
            None,
            None,
        );
        assert!(
            executor.calls().is_empty(),
            "executor must not run on rejection"
        );
        assert_eq!(host.counts(), (1, 0, 0));
    }

    #[test]
    fn disabled_with_missing_or_unparseable_params_records_nulls() {
        let host = StubHost::new();
        host.set_disabled(true);
        let executor = StubExecutor::ok();
        let gate = gate(&host, &executor);
        for frame in [
            json!({ "jsonrpc": "2.0", "id": 11, "method": "host.invoke" }),
            json!({ "jsonrpc": "2.0", "id": 11, "method": "host.invoke", "params": "nope" }),
        ] {
            let response = gate.handle_frame("plugin-test", &frame).unwrap();
            assert_eq!(error_code(&response), ERROR_REJECTED);
            let records = host.records();
            let record = records.last().unwrap();
            assert_eq!(record.capability, None);
            assert_eq!(record.service, None);
            assert_eq!(record.method, None);
            assert_eq!(record.reason, RejectionReason::Disabled);
            assert_eq!(executor.calls().len(), 0);
        }
        assert_eq!(host.events().len(), 2);
        assert_eq!(host.counts(), (2, 0, 0));
    }

    #[test]
    fn undeclared_capability_rejected_without_reading_approval() {
        let host = StubHost::new();
        host.set_declared(&[]);
        host.set_report(ApprovalReport::pending());
        let executor = StubExecutor::ok();
        let gate = gate(&host, &executor);
        let response = gate
            .handle_frame("plugin-test", &probe_frame(json!(12)))
            .unwrap();
        assert_auth_rejection(
            &response,
            &host,
            RejectionReason::Undeclared,
            Some("probe"),
            Some("read"),
            Some("probe.read"),
        );
        assert!(
            executor.calls().is_empty(),
            "executor must not run on rejection"
        );
        // Capability ownership is step 4; approval is not consulted.
        assert_eq!(host.counts(), (1, 1, 0));
    }

    #[test]
    fn capability_outside_host_catalog_is_undeclared() {
        let host = StubHost::new();
        host.set_declared(&["vendor.unknown"]);
        let executor = StubExecutor::ok();
        let gate = gate(&host, &executor);
        let response = gate
            .handle_frame(
                "plugin-test",
                &invoke_frame(json!(13), "probe", "unknown-cap", json!({})),
            )
            .unwrap();
        assert_auth_rejection(
            &response,
            &host,
            RejectionReason::Undeclared,
            Some("probe"),
            Some("unknown-cap"),
            Some("vendor.unknown"),
        );
        assert!(
            executor.calls().is_empty(),
            "executor must not run on rejection"
        );
        assert_eq!(host.counts(), (1, 1, 0));
    }

    #[test]
    fn pending_approval_maps_to_not_approved() {
        let host = StubHost::new();
        host.set_report(ApprovalReport::pending());
        let executor = StubExecutor::ok();
        let gate = gate(&host, &executor);
        let response = gate
            .handle_frame("plugin-test", &probe_frame(json!(14)))
            .unwrap();
        assert_auth_rejection(
            &response,
            &host,
            RejectionReason::NotApproved,
            Some("probe"),
            Some("read"),
            Some("probe.read"),
        );
        assert!(
            executor.calls().is_empty(),
            "executor must not run on rejection"
        );
    }

    #[test]
    fn revoked_beats_fingerprint_changed() {
        let host = StubHost::new();
        host.set_report(ApprovalReport {
            state: ApprovalState::Revoked,
            fingerprint: FingerprintCheck::Changed,
        });
        let executor = StubExecutor::ok();
        let gate = gate(&host, &executor);
        let response = gate
            .handle_frame("plugin-test", &probe_frame(json!(15)))
            .unwrap();
        assert_auth_rejection(
            &response,
            &host,
            RejectionReason::Revoked,
            Some("probe"),
            Some("read"),
            Some("probe.read"),
        );
        assert!(
            executor.calls().is_empty(),
            "executor must not run on rejection"
        );
    }

    #[test]
    fn pending_beats_fingerprint_changed() {
        let host = StubHost::new();
        host.set_report(ApprovalReport {
            state: ApprovalState::Pending,
            fingerprint: FingerprintCheck::Changed,
        });
        let executor = StubExecutor::ok();
        let gate = gate(&host, &executor);
        let response = gate
            .handle_frame("plugin-test", &probe_frame(json!(16)))
            .unwrap();
        assert_auth_rejection(
            &response,
            &host,
            RejectionReason::NotApproved,
            Some("probe"),
            Some("read"),
            Some("probe.read"),
        );
        assert!(
            executor.calls().is_empty(),
            "executor must not run on rejection"
        );
    }

    #[test]
    fn invalid_state_and_changed_fingerprint_map_to_fingerprint_changed() {
        for report in [
            ApprovalReport {
                state: ApprovalState::Invalid,
                fingerprint: FingerprintCheck::Matching,
            },
            ApprovalReport {
                state: ApprovalState::Approved,
                fingerprint: FingerprintCheck::Changed,
            },
        ] {
            let host = StubHost::new();
            host.set_report(report);
            let executor = StubExecutor::ok();
            let gate = gate(&host, &executor);
            let response = gate
                .handle_frame("plugin-test", &probe_frame(json!(17)))
                .unwrap();
            assert_auth_rejection(
                &response,
                &host,
                RejectionReason::FingerprintChanged,
                Some("probe"),
                Some("read"),
                Some("probe.read"),
            );
            assert!(
                executor.calls().is_empty(),
                "executor must not run on rejection"
            );
        }
    }

    #[test]
    fn unavailable_state_or_unavailable_fingerprint_maps_to_integrity_unavailable() {
        for report in [
            ApprovalReport::unavailable(),
            ApprovalReport {
                state: ApprovalState::Approved,
                fingerprint: FingerprintCheck::Unavailable,
            },
            ApprovalReport {
                state: ApprovalState::Unavailable,
                fingerprint: FingerprintCheck::Matching,
            },
        ] {
            let host = StubHost::new();
            host.set_report(report);
            let executor = StubExecutor::ok();
            let gate = gate(&host, &executor);
            let response = gate
                .handle_frame("plugin-test", &probe_frame(json!(18)))
                .unwrap();
            assert_auth_rejection(
                &response,
                &host,
                RejectionReason::IntegrityUnavailable,
                Some("probe"),
                Some("read"),
                Some("probe.read"),
            );
            assert!(
                executor.calls().is_empty(),
                "executor must not run on rejection"
            );
        }
    }

    #[test]
    fn bootstrap_window_rejects_registered_read_path_without_approval() {
        let read_entries: Vec<&HostInvokeEntry> = HOST_INVOKE_METHODS
            .iter()
            .filter(|entry| !entry.mutation)
            .collect();
        assert!(!read_entries.is_empty(), "first batch needs read methods");
        let host = StubHost::new();
        host.set_declared(&["schedule.read", "secrets.own"]);
        let executor = StubExecutor::ok();
        let gate = HostInvokeGate::new(host.as_ref(), executor.as_ref());
        let frame = invoke_frame(json!(19), "schedule", "list", json!({}));
        for (report, reason) in [
            (ApprovalReport::pending(), RejectionReason::NotApproved),
            (
                ApprovalReport::unavailable(),
                RejectionReason::IntegrityUnavailable,
            ),
        ] {
            let before_events = host.events().len();
            let before_records = host.records().len();
            host.set_report(report);
            let response = gate.handle_frame("plugin-test", &frame).unwrap();
            let events = host.events();
            let records = host.records();
            let event = &events[before_events];
            let record = &records[before_records];
            assert_eq!(error_code(&response), ERROR_REJECTED);
            assert_eq!(event.1, record.payload());
            assert_eq!(
                error_of(&response).get("data"),
                Some(&json!({
                    "service": "schedule",
                    "method": "list",
                    "capability": "schedule.read",
                    "reason": reason.as_str(),
                }))
            );
            assert_eq!(record.reason, reason);
        }
        assert!(executor.calls().is_empty());
    }

    #[test]
    fn mutation_methods_are_not_registered_and_stay_unknown() {
        assert!(HOST_INVOKE_METHODS.iter().all(|entry| !entry.mutation));
        let host = StubHost::new();
        host.set_declared(&["schedule.write"]);
        let executor = StubExecutor::ok();
        let gate = HostInvokeGate::new(host.as_ref(), executor.as_ref());
        let frame = invoke_frame(json!(20), "schedule", "schedule", json!({ "title": "x" }));
        let response = gate.handle_frame("plugin-test", &frame).unwrap();
        assert_eq!(error_code(&response), ERROR_METHOD_NOT_FOUND);
        assert!(error_of(&response).get("data").is_none());
        assert_no_rejection_side_effects(&host, &executor);
        assert_eq!(host.counts(), (1, 0, 0));
    }

    #[test]
    fn unopened_mutation_method_is_rejected_as_not_registered_at_step_three() {
        let host = StubHost::new();
        host.set_declared(&["probe.read"]);
        let executor = StubExecutor::ok();
        let gate = gate(&host, &executor).with_unopened_mutations(TEST_UNOPENED_MUTATIONS);
        let response = gate
            .handle_frame(
                "plugin-test",
                &invoke_frame(json!(201), "probe", "write", json!({ "secret": "payload" })),
            )
            .unwrap();
        assert_eq!(response.get("jsonrpc").and_then(Value::as_str), Some("2.0"));
        assert_eq!(response.get("id"), Some(&json!(201)));
        let error = error_of(&response);
        assert_eq!(error_code(&response), ERROR_METHOD_NOT_FOUND);
        assert!(error.get("data").is_none(), "step 3 carries no data");
        let message = error.get("message").and_then(Value::as_str).unwrap_or("");
        assert!(
            message.contains("not_registered") && message.contains("probe.write"),
            "explicit not_registered reason expected: {message}"
        );
        assert!(
            !message.contains("payload"),
            "rejection audit/message must stay metadata-level: {message}"
        );
        // Step 3 precedes declaration/approval reads and is not an
        // authorization rejection: no event, no fallback record, no execution.
        assert_no_rejection_side_effects(&host, &executor);
        assert_eq!(host.counts(), (1, 0, 0));
    }

    #[test]
    fn approved_plugin_still_cannot_call_unopened_mutation_entry() {
        let host = StubHost::new();
        host.set_declared(&["schedule.write"]);
        host.set_report(ApprovalReport::approved());
        let executor = StubExecutor::ok();
        let gate = HostInvokeGate::new(host.as_ref(), executor.as_ref());
        let frame = invoke_frame(json!(202), "schedule", "schedule", json!({ "title": "x" }));
        let response = gate.handle_frame("plugin-test", &frame).unwrap();
        assert_eq!(error_code(&response), ERROR_METHOD_NOT_FOUND);
        assert!(error_of(&response).get("data").is_none());
        let message = error_of(&response)
            .get("message")
            .and_then(Value::as_str)
            .unwrap_or("");
        assert!(
            message.contains("schedule.schedule") && message.contains("not_registered"),
            "mutation entry must stay not_registered even when approved: {message}"
        );
        assert_no_rejection_side_effects(&host, &executor);
        assert_eq!(host.counts(), (1, 0, 0));
    }

    #[test]
    fn all_spec_mutation_candidates_are_rejected_and_audited_per_entry() {
        const SPEC_CANDIDATES: &[(&str, &str, &str, bool)] = &[
            ("schedule", "schedule", "schedule.write", false),
            ("secrets", "put", "secrets.own", true),
            ("secrets", "delete", "secrets.own", true),
            ("secrets", "clear", "secrets.own", true),
        ];
        assert_eq!(HOST_INVOKE_MUTATION_METHODS.len(), SPEC_CANDIDATES.len());
        for (index, &(service, method, capability, idempotent)) in
            SPEC_CANDIDATES.iter().enumerate()
        {
            let request_id = 210 + index as u64;
            let host = StubHost::new();
            host.set_declared(&[capability]);
            host.set_report(ApprovalReport::approved());
            let executor = StubExecutor::ok();
            let gate = HostInvokeGate::new(host.as_ref(), executor.as_ref());
            let frame = invoke_frame(
                json!(request_id),
                service,
                method,
                json!({ "secret": "payload" }),
            );
            let response = gate.handle_frame("plugin-test", &frame).unwrap();
            assert_eq!(response.get("jsonrpc").and_then(Value::as_str), Some("2.0"));
            assert_eq!(response.get("id"), Some(&json!(request_id)));
            let error = error_of(&response);
            assert_eq!(error_code(&response), ERROR_METHOD_NOT_FOUND);
            assert!(error.get("data").is_none(), "step 3 carries no data");
            let message = error.get("message").and_then(Value::as_str).unwrap_or("");
            assert!(
                message.contains(&format!("{service}.{method}"))
                    && message.contains("not_registered"),
                "every reserved mutation candidate must reject with an explicit not_registered reason: {message}"
            );
            assert!(
                !message.contains("payload"),
                "rejection message must stay metadata-level: {message}"
            );
            assert_no_rejection_side_effects(&host, &executor);
            assert_eq!(host.counts(), (1, 0, 0));

            let entry = &HOST_INVOKE_MUTATION_METHODS[index];
            assert_eq!(
                (entry.service, entry.method, entry.capability, entry.idempotent),
                (service, method, capability, idempotent)
            );
            let audit = unopened_mutation_audit("plugin-test", entry);
            assert_eq!(audit["event"], json!("plugin.host_invoke_method_unopened"));
            assert_eq!(audit["plugin"], json!("plugin-test"));
            assert_eq!(audit["interface"], json!(INTERFACE));
            assert_eq!(audit["service"], json!(service));
            assert_eq!(audit["method"], json!(method));
            assert_eq!(audit["capability"], json!(capability));
            assert_eq!(audit["mutation"], json!(true));
            assert_eq!(audit["idempotent"], json!(idempotent));
            assert_eq!(audit["since"], json!("0.7.42"));
            assert_eq!(audit["reason"], json!("not_registered"));
            let object = audit.as_object().expect("audit object");
            assert!(
                object.keys().all(|key| matches!(
                    key.as_str(),
                    "event"
                        | "plugin"
                        | "interface"
                        | "service"
                        | "method"
                        | "capability"
                        | "mutation"
                        | "idempotent"
                        | "since"
                        | "reason"
                        | "at"
                )),
                "rejection audit must stay metadata-only: {audit}"
            );
            assert!(!object.contains_key("params"));
            assert!(!object.contains_key("secret"));
            assert!(!object.contains_key("value"));
        }
    }

    #[test]
    fn unopened_mutation_audit_is_metadata_only() {
        let entry = &TEST_UNOPENED_MUTATIONS[0];
        let audit = unopened_mutation_audit("plugin-test", entry);
        assert_eq!(audit["event"], json!("plugin.host_invoke_method_unopened"));
        assert_eq!(audit["plugin"], json!("plugin-test"));
        assert_eq!(audit["interface"], json!(INTERFACE));
        assert_eq!(audit["service"], json!("probe"));
        assert_eq!(audit["method"], json!("write"));
        assert_eq!(audit["capability"], json!("probe.read"));
        assert_eq!(audit["mutation"], json!(true));
        assert_eq!(audit["idempotent"], json!(false));
        assert_eq!(audit["since"], json!("0.7.42"));
        assert_eq!(audit["reason"], json!("not_registered"));
        let object = audit.as_object().expect("audit object");
        assert!(
            !object.contains_key("params") && !object.contains_key("title"),
            "audit payload must not carry inner params: {audit}"
        );
        assert!(audit["at"].as_str().is_some_and(|at| at.ends_with('Z')));
    }

    #[test]
    fn unopened_mutation_keeps_gate_step_priority_and_version_bound() {
        // Disabled wins over the unopened mutation rejection (step 1 < step 3).
        let host = StubHost::new();
        host.set_disabled(true);
        host.set_declared(&["probe.read"]);
        let executor = StubExecutor::ok();
        let disabled_gate =
            gate(&host, &executor).with_unopened_mutations(TEST_UNOPENED_MUTATIONS);
        let frame = invoke_frame(json!(203), "probe", "write", json!({}));
        let response = disabled_gate.handle_frame("plugin-test", &frame).unwrap();
        assert_auth_rejection(
            &response,
            &host,
            RejectionReason::Disabled,
            Some("probe"),
            Some("write"),
            None,
        );
        assert!(executor.calls().is_empty());

        // Malformed params win over the unopened mutation rejection (step 2).
        let host = StubHost::new();
        host.set_declared(&["probe.read"]);
        let malformed_gate =
            gate(&host, &executor).with_unopened_mutations(TEST_UNOPENED_MUTATIONS);
        let malformed = json!({
            "jsonrpc": "2.0",
            "id": 204,
            "method": "host.invoke",
            "params": { "service": "probe", "method": "write", "params": {}, "extra": 1 },
        });
        let response = malformed_gate
            .handle_frame("plugin-test", &malformed)
            .unwrap();
        assert_eq!(error_code(&response), ERROR_INVALID_PARAMS);
        assert!(error_of(&response).get("data").is_none());
        assert_no_rejection_side_effects(&host, &executor);

        // Host below Since treats the reserved tuple as plain unknown method.
        let host = StubHost::new();
        let version_gate = HostInvokeGate::with_profile(
            host.as_ref(),
            executor.as_ref(),
            TEST_METHODS,
            TEST_CATALOG,
            "0.7.41",
        )
        .with_unopened_mutations(TEST_UNOPENED_MUTATIONS);
        let response = version_gate.handle_frame("plugin-test", &frame).unwrap();
        assert_eq!(error_code(&response), ERROR_METHOD_NOT_FOUND);
        let message = error_of(&response)
            .get("message")
            .and_then(Value::as_str)
            .unwrap_or("");
        assert!(
            message.starts_with("unknown host.invoke method"),
            "below-Since reserved tuple reads as unknown, not not_registered: {message}"
        );
        assert_no_rejection_side_effects(&host, &executor);
    }

    #[test]
    fn open_mutation_entry_still_requires_approval_and_declaration() {
        // §6.7.2: mutation does not exempt approval. If a mutation entry is
        // passed via an injected open profile it must walk steps 4 and 5 like
        // any read method; it is never auto-approved.
        for (report, reason) in [
            (ApprovalReport::pending(), RejectionReason::NotApproved),
            (
                ApprovalReport {
                    state: ApprovalState::Revoked,
                    fingerprint: FingerprintCheck::Matching,
                },
                RejectionReason::Revoked,
            ),
            (
                ApprovalReport {
                    state: ApprovalState::Invalid,
                    fingerprint: FingerprintCheck::Matching,
                },
                RejectionReason::FingerprintChanged,
            ),
            (ApprovalReport::unavailable(), RejectionReason::IntegrityUnavailable),
        ] {
            let host = StubHost::new();
            host.set_declared(&["probe.read"]);
            host.set_report(report);
            let executor = StubExecutor::ok();
            let gate = HostInvokeGate::with_profile(
                host.as_ref(),
                executor.as_ref(),
                TEST_OPEN_MUTATION,
                TEST_CATALOG,
                "0.7.42",
            );
            let response = gate
                .handle_frame(
                    "plugin-test",
                    &invoke_frame(json!(205), "probe", "write", json!({})),
                )
                .unwrap();
            assert_auth_rejection(
                &response,
                &host,
                reason,
                Some("probe"),
                Some("write"),
                Some("probe.read"),
            );
            assert!(
                executor.calls().is_empty(),
                "mutation must not bypass approval gate"
            );
        }

        // Undeclared still wins at step 4 before any approval lookup.
        let host = StubHost::new();
        host.set_declared(&[]);
        host.set_report(ApprovalReport::pending());
        let executor = StubExecutor::ok();
        let gate = HostInvokeGate::with_profile(
            host.as_ref(),
            executor.as_ref(),
            TEST_OPEN_MUTATION,
            TEST_CATALOG,
            "0.7.42",
        );
        let response = gate
            .handle_frame(
                "plugin-test",
                &invoke_frame(json!(206), "probe", "write", json!({})),
            )
            .unwrap();
        assert_auth_rejection(
            &response,
            &host,
            RejectionReason::Undeclared,
            Some("probe"),
            Some("write"),
            Some("probe.read"),
        );
        assert!(executor.calls().is_empty());
        assert_eq!(host.counts(), (1, 1, 0));
    }

    #[test]
    fn multiple_errors_resolve_to_earliest_gate_step() {
        let executor = StubExecutor::ok();

        // disabled + malformed frame + unknown method + unapproved -> disabled
        let host = StubHost::new();
        host.set_disabled(true);
        host.set_declared(&[]);
        host.set_report(ApprovalReport::pending());
        let gate = HostInvokeGate::new(host.as_ref(), executor.as_ref());
        let frame = json!({
            "jsonrpc": "1.0",
            "id": 21,
            "method": "host.invoke",
            "params": { "service": "nope", "method": "nope", "params": [], "extra": null },
        });
        let response = gate.handle_frame("plugin-test", &frame).unwrap();
        assert_auth_rejection(
            &response,
            &host,
            RejectionReason::Disabled,
            Some("nope"),
            Some("nope"),
            None,
        );

        // invalid params + unknown method + undeclared + pending -> -32602
        let host = StubHost::new();
        host.set_declared(&[]);
        host.set_report(ApprovalReport::pending());
        let gate = HostInvokeGate::new(host.as_ref(), executor.as_ref());
        let frame = json!({
            "jsonrpc": "2.0",
            "id": 22,
            "method": "host.invoke",
            "params": { "service": "nope", "method": "nope", "params": {}, "extra": 1 },
        });
        let response = gate.handle_frame("plugin-test", &frame).unwrap();
        assert_eq!(error_code(&response), ERROR_INVALID_PARAMS);
        assert!(error_of(&response).get("data").is_none());
        assert_no_rejection_side_effects(&host, &executor);

        // invalid frame + shape errors + unknown method -> -32600
        let host = StubHost::new();
        let gate = HostInvokeGate::new(host.as_ref(), executor.as_ref());
        let frame = json!({
            "jsonrpc": "0.9",
            "id": null,
            "method": "host.invoke",
            "params": 5,
        });
        let response = gate.handle_frame("plugin-test", &frame).unwrap();
        assert_eq!(error_code(&response), ERROR_INVALID_REQUEST);
        assert!(error_of(&response).get("data").is_none());
        assert_no_rejection_side_effects(&host, &executor);

        // unknown method + undeclared + pending -> -32601
        let host = StubHost::new();
        host.set_declared(&[]);
        host.set_report(ApprovalReport::pending());
        let gate = HostInvokeGate::new(host.as_ref(), executor.as_ref());
        let response = gate
            .handle_frame(
                "plugin-test",
                &invoke_frame(json!(23), "schedule", "schedule", json!({})),
            )
            .unwrap();
        assert_eq!(error_code(&response), ERROR_METHOD_NOT_FOUND);
        assert!(error_of(&response).get("data").is_none());
        assert_no_rejection_side_effects(&host, &executor);

        // undeclared + pending/revoked/fingerprint changed -> undeclared
        let host = StubHost::new();
        host.set_declared(&[]);
        host.set_report(ApprovalReport {
            state: ApprovalState::Revoked,
            fingerprint: FingerprintCheck::Changed,
        });
        let gate = HostInvokeGate::new(host.as_ref(), executor.as_ref());
        let response = gate
            .handle_frame(
                "plugin-test",
                &invoke_frame(json!(24), "schedule", "list", json!({})),
            )
            .unwrap();
        assert_auth_rejection(
            &response,
            &host,
            RejectionReason::Undeclared,
            Some("schedule"),
            Some("list"),
            Some("schedule.read"),
        );
        assert!(
            executor.calls().is_empty(),
            "executor must not run on rejection"
        );
        assert_eq!(host.counts(), (1, 1, 0));
    }

    #[test]
    fn fresh_approval_report_is_read_on_every_call() {
        let host = StubHost::new();
        let executor = StubExecutor::ok();
        let gate = gate(&host, &executor);
        let response = gate
            .handle_frame("plugin-test", &probe_frame(json!(25)))
            .unwrap();
        assert!(response.get("result").is_some());
        host.set_report(ApprovalReport {
            state: ApprovalState::Revoked,
            fingerprint: FingerprintCheck::Matching,
        });
        let response = gate
            .handle_frame("plugin-test", &probe_frame(json!(26)))
            .unwrap();
        assert_auth_rejection(
            &response,
            &host,
            RejectionReason::Revoked,
            Some("probe"),
            Some("read"),
            Some("probe.read"),
        );
        assert_eq!(host.counts(), (2, 2, 2));
        assert_eq!(executor.calls().len(), 1);
    }

    #[test]
    fn declaration_is_rechecked_on_every_call() {
        let host = StubHost::new();
        let executor = StubExecutor::ok();
        let gate = gate(&host, &executor);
        assert!(gate
            .handle_frame("plugin-test", &probe_frame(json!(27)))
            .unwrap()
            .get("result")
            .is_some());
        host.set_declared(&[]);
        let response = gate
            .handle_frame("plugin-test", &probe_frame(json!(28)))
            .unwrap();
        assert_auth_rejection(
            &response,
            &host,
            RejectionReason::Undeclared,
            Some("probe"),
            Some("read"),
            Some("probe.read"),
        );
        assert_eq!(executor.calls().len(), 1);
        assert_eq!(host.counts(), (2, 2, 1));
    }

    #[test]
    fn service_invalid_params_is_32602_without_side_effects() {
        let host = StubHost::new();
        let executor = StubExecutor::failing(InvokeFailure::InvalidParams(
            "schedule field 'title' is required".to_string(),
        ));
        let gate = gate(&host, &executor);
        let response = gate
            .handle_frame("plugin-test", &probe_frame(json!(29)))
            .unwrap();
        assert_eq!(error_code(&response), ERROR_INVALID_PARAMS);
        assert!(error_of(&response).get("data").is_none());
        assert_eq!(executor.calls().len(), 1);
        assert!(host.records().is_empty());
        assert!(host.events().is_empty());
    }

    #[test]
    fn service_failures_report_kind_without_event_or_fallback() {
        for (kind, label) in [
            (ServiceFailureKind::Contention, "contention"),
            (ServiceFailureKind::Persistence, "persistence"),
            (ServiceFailureKind::Timeout, "timeout"),
        ] {
            let host = StubHost::new();
            let executor = StubExecutor::failing(InvokeFailure::Service {
                kind,
                message: "service denied".to_string(),
            });
            let gate = gate(&host, &executor);
            let response = gate
                .handle_frame("plugin-test", &probe_frame(json!(30)))
                .unwrap();
            assert_eq!(error_code(&response), ERROR_REJECTED);
            let error = error_of(&response);
            assert!(error.get("reason").is_none());
            assert!(error.get("kind").is_none());
            assert_eq!(
                error.get("data"),
                Some(&json!({
                    "service": "probe",
                    "method": "read",
                    "kind": label,
                }))
            );
            assert_eq!(executor.calls().len(), 1);
            assert!(host.records().is_empty());
            assert!(host.events().is_empty());
        }
    }

    #[test]
    fn fallback_record_persistence_failure_is_explicit_and_event_still_emitted() {
        let host = StubHost::new();
        host.set_report(ApprovalReport::pending());
        host.set_record_failure(Some("plugin-state.json write failed"));
        let executor = StubExecutor::ok();
        let gate = gate(&host, &executor);
        let response = gate
            .handle_frame("plugin-test", &probe_frame(json!(31)))
            .unwrap();
        let error = error_of(&response);
        assert_eq!(error_code(&response), ERROR_REJECTED);
        let message = error.get("message").and_then(Value::as_str).unwrap();
        assert!(
            message.contains("兜底拒绝记录写入失败"),
            "message must surface persistence failure: {message}"
        );
        assert!(message.contains("plugin-state.json write failed"));
        assert_eq!(
            error.get("data"),
            Some(&json!({
                "service": "probe",
                "method": "read",
                "capability": "probe.read",
                "reason": "not_approved",
            }))
        );
        assert!(host.records().is_empty());
        assert_eq!(host.events().len(), 1);
        assert_eq!(
            host.events()[0].1.get("reason"),
            Some(&json!("not_approved"))
        );
    }

    #[test]
    fn invoke_candidate_routing_covers_notifications_and_malformed_frames() {
        assert!(is_invoke_candidate(&probe_frame(json!(1))));
        assert!(is_invoke_candidate(&json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "host.invoke",
        })));
        assert!(is_invoke_candidate(&json!({ "jsonrpc": "2.0", "id": 1 })));
        assert!(is_invoke_candidate(
            &json!({ "jsonrpc": "2.0", "id": 1, "method": 4 })
        ));
        let mut notification = probe_frame(json!(1));
        notification.as_object_mut().unwrap().remove("id");
        assert!(is_invoke_candidate(&notification));
        assert!(!is_invoke_candidate(&json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "event.emit",
            "params": {},
        })));
        assert!(!is_invoke_candidate(
            &json!({ "jsonrpc": "2.0", "id": 1, "result": {} })
        ));
        assert!(!is_invoke_candidate(
            &json!({ "jsonrpc": "2.0", "id": 1, "error": {} })
        ));
        assert!(!is_invoke_candidate(&json!([])));
    }

    #[test]
    fn utc_timestamp_is_rfc3339_utc() {
        assert_eq!(format_utc(0), "1970-01-01T00:00:00Z");
        assert_eq!(format_utc(1_700_000_000), "2023-11-14T22:13:20Z");
    }
}
