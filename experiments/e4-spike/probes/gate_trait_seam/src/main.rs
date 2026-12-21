use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Mutex;

use eb_api::registry::HOST_INVOKE_METHODS;
use eb_handoff::{HandoffManifest, ValidationLimits};
use eb_plugin_ext_loader::host_invoke::{
    ApprovalReport, ApprovalState, FingerprintCheck, HostInvokeGate, HostInvokeHost,
    InvokeExecutor, InvokeFailure, RejectionReason, RejectionRecord, ServiceFailureKind,
    ERROR_INVALID_PARAMS, ERROR_INVALID_REQUEST, ERROR_METHOD_NOT_FOUND, ERROR_REJECTED,
    INTERFACE,
};
use eb_plugin_ext_loader::{ApprovalStatus, PluginRejection};
use serde_json::{json, Value};

#[derive(Clone)]
enum ExecMode {
    Ok(Value),
    Service(ServiceFailureKind, String),
    InvalidParams(String),
}

struct ProbeHost {
    disabled: Mutex<bool>,
    declared: Mutex<Vec<String>>,
    report: Mutex<ApprovalReport>,
    recheck: Mutex<Option<RejectionReason>>,
    records: Mutex<Vec<(String, RejectionRecord)>>,
    events: Mutex<Vec<(String, Value)>>,
    approval_queries: AtomicUsize,
    recheck_calls: AtomicUsize,
}

impl ProbeHost {
    fn new(declared: Vec<String>) -> Self {
        Self {
            disabled: Mutex::new(false),
            declared: Mutex::new(declared),
            report: Mutex::new(ApprovalReport::pending()),
            recheck: Mutex::new(None),
            records: Mutex::new(Vec::new()),
            events: Mutex::new(Vec::new()),
            approval_queries: AtomicUsize::new(0),
            recheck_calls: AtomicUsize::new(0),
        }
    }
    fn set_disabled(&self, value: bool) {
        *self.disabled.lock().unwrap() = value;
    }
    fn set_declared(&self, value: Vec<String>) {
        *self.declared.lock().unwrap() = value;
    }
    fn set_report(&self, state: ApprovalState, fingerprint: FingerprintCheck) {
        *self.report.lock().unwrap() = ApprovalReport { state, fingerprint };
    }
    fn set_recheck(&self, value: Option<RejectionReason>) {
        *self.recheck.lock().unwrap() = value;
    }
    fn records(&self) -> Vec<(String, RejectionRecord)> {
        self.records.lock().unwrap().clone()
    }
    fn events(&self) -> Vec<(String, Value)> {
        self.events.lock().unwrap().clone()
    }
}

impl HostInvokeHost for ProbeHost {
    fn is_disabled(&self, _plugin_id: &str) -> bool {
        *self.disabled.lock().unwrap()
    }
    fn declared_capabilities(&self, _plugin_id: &str) -> Vec<String> {
        self.declared.lock().unwrap().clone()
    }
    fn approval_report(&self, _plugin_id: &str) -> ApprovalReport {
        self.approval_queries.fetch_add(1, Ordering::SeqCst);
        *self.report.lock().unwrap()
    }
    fn recheck_before_invoke(&self, _plugin_id: &str) -> Option<RejectionReason> {
        self.recheck_calls.fetch_add(1, Ordering::SeqCst);
        *self.recheck.lock().unwrap()
    }
    fn record_rejection(&self, plugin_id: &str, record: &RejectionRecord) -> Result<(), String> {
        self.records
            .lock()
            .unwrap()
            .push((plugin_id.to_string(), record.clone()));
        Ok(())
    }
    fn emit_call_rejected(&self, plugin_id: &str, payload: &Value) {
        self.events
            .lock()
            .unwrap()
            .push((plugin_id.to_string(), payload.clone()));
    }
}

struct ProbeExecutor {
    calls: Mutex<Vec<(String, String, String, Value)>>,
    mode: Mutex<ExecMode>,
}

impl ProbeExecutor {
    fn new() -> Self {
        Self {
            calls: Mutex::new(Vec::new()),
            mode: Mutex::new(ExecMode::Ok(json!({"ok": true}))),
        }
    }
    fn set_mode(&self, mode: ExecMode) {
        *self.mode.lock().unwrap() = mode;
    }
    fn calls(&self) -> Vec<(String, String, String, Value)> {
        self.calls.lock().unwrap().clone()
    }
}

impl InvokeExecutor for ProbeExecutor {
    fn invoke(
        &self,
        plugin_id: &str,
        service: &str,
        method: &str,
        params: &Value,
    ) -> Result<Value, InvokeFailure> {
        self.calls.lock().unwrap().push((
            plugin_id.to_string(),
            service.to_string(),
            method.to_string(),
            params.clone(),
        ));
        match self.mode.lock().unwrap().clone() {
            ExecMode::Ok(value) => Ok(value),
            ExecMode::Service(kind, message) => Err(InvokeFailure::Service { kind, message }),
            ExecMode::InvalidParams(message) => Err(InvokeFailure::InvalidParams(message)),
        }
    }
}

fn frame(id: Value, service: &str, method: &str, params: Value) -> Value {
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "method": "host.invoke",
        "params": {"service": service, "method": method, "params": params},
    })
}

static NO_ERROR: Value = Value::Null;

fn error_of(response: &Value) -> &Value {
    response.get("error").unwrap_or(&NO_ERROR)
}

fn error_code(response: &Value) -> i64 {
    error_of(response)
        .get("code")
        .and_then(Value::as_i64)
        .unwrap_or(i64::MIN)
}

fn no_rejection_side_effects(host: &ProbeHost, executor: &ProbeExecutor) -> bool {
    host.records().is_empty() && host.events().is_empty() && executor.calls().is_empty()
}

fn auth_rejection_matches(
    response: &Value,
    host: &ProbeHost,
    executor: &ProbeExecutor,
    reason: RejectionReason,
    service: Option<&str>,
    method: Option<&str>,
    capability: Option<&str>,
) -> bool {
    let data = error_of(response).get("data");
    let expected_data = json!({
        "service": service,
        "method": method,
        "capability": capability,
        "reason": reason.as_str(),
    });
    let records = host.records();
    let events = host.events();
    data == Some(&expected_data)
        && error_code(response) == ERROR_REJECTED
        && error_of(response).get("kind").is_none()
        && records.len() == 1
        && events.len() == 1
        && records[0].1.payload() == events[0].1
        && records[0].1.interface == INTERFACE
        && records[0].1.reason == reason
        && records[0].1.service.as_deref() == service
        && records[0].1.method.as_deref() == method
        && records[0].1.capability.as_deref() == capability
        && records[0].1.code == ERROR_REJECTED
        && records[0].1.at.ends_with('Z')
        && executor.calls().is_empty()
}

fn main() {
    let args: Vec<String> = std::env::args().collect();
    let mut package_dir: Option<PathBuf> = None;
    let mut out_path: Option<PathBuf> = None;
    let mut i = 1;
    while i < args.len() {
        match args[i].as_str() {
            "--package" => {
                i += 1;
                package_dir = Some(PathBuf::from(&args[i]));
            }
            "--out" => {
                i += 1;
                out_path = Some(PathBuf::from(&args[i]));
            }
            other => {
                eprintln!("unknown argument: {other}");
                std::process::exit(2);
            }
        }
        i += 1;
    }
    let package_dir = package_dir.unwrap_or_else(|| {
        Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../fake-package/package")
            .canonicalize()
            .expect("fake package dir")
    });
    let out_path = out_path.unwrap_or_else(|| {
        Path::new(env!("CARGO_MANIFEST_DIR")).join("../../results/gate_trait_seam.json")
    });

    let mut checks: Vec<Value> = Vec::new();
    let mut check = |name: &str, pass: bool, detail: Value| {
        checks.push(json!({"name": name, "pass": pass, "detail": detail}));
    };

    // --- Package validation (eb-handoff manifest schema) ---
    let manifest_path = package_dir.join("manifest.json");
    let manifest_bytes = fs::read(&manifest_path).expect("manifest.json readable");
    let manifest = match HandoffManifest::from_json_bytes(&manifest_bytes, ValidationLimits::default())
    {
        Ok(manifest) => manifest,
        Err(error) => {
            check("package_manifest_valid", false, json!({"error": error.to_string()}));
            write_results(&out_path, &package_dir, &checks, None);
            std::process::exit(1);
        }
    };
    let mut content_ok = true;
    let mut content_errors = Vec::new();
    for entry in &manifest.files {
        match fs::read(package_dir.join(&entry.path)) {
            Ok(bytes) => {
                if let Err(error) = eb_handoff::verify_content(entry, &bytes) {
                    content_ok = false;
                    content_errors.push(format!("{}: {error}", entry.path));
                }
            }
            Err(error) => {
                content_ok = false;
                content_errors.push(format!("{}: {error}", entry.path));
            }
        }
    }
    let manifest_digest = manifest.digest().unwrap_or_default();
    check(
        "package_manifest_valid_and_content_hashes",
        content_ok && manifest.files.len() == 10 && manifest.schema_version == 1,
        json!({"files": manifest.files.len(), "digest": manifest_digest, "errors": content_errors}),
    );

    let plugin_json: Value = serde_json::from_slice(
        &fs::read(package_dir.join("spike/plugin.json")).expect("fake plugin.json"),
    )
    .expect("fake plugin.json parses");
    let policy: Value = serde_json::from_slice(
        &fs::read(package_dir.join("policy.json")).expect("fake policy.json"),
    )
    .expect("fake policy.json parses");
    let plugin_id = plugin_json["id"].as_str().expect("plugin id").to_string();
    let capabilities: Vec<String> = plugin_json["capabilities"]
        .as_array()
        .expect("capabilities array")
        .iter()
        .filter_map(Value::as_str)
        .map(str::to_string)
        .collect();
    let policy_caps: Vec<String> = policy["spike_gate"]["capabilities"]
        .as_array()
        .expect("policy capabilities")
        .iter()
        .filter_map(Value::as_str)
        .map(str::to_string)
        .collect();
    check(
        "fake_package_drives_plugin_identity_and_capabilities",
        plugin_id == policy["spike_gate"]["plugin_id"].as_str().unwrap_or("")
            && capabilities == policy_caps
            && manifest.task_id == "e4-spike-task-0001"
            && policy["network"]["default"] == "deny",
        json!({
            "plugin_id": plugin_id,
            "capabilities": capabilities,
            "policy_network_default": policy["network"]["default"],
            "manifest_task_id": manifest.task_id,
        }),
    );

    // --- Step 1: disabled precedes frame-shape validation ---
    {
        let host = ProbeHost::new(capabilities.clone());
        let executor = ProbeExecutor::new();
        host.set_disabled(true);
        let gate = HostInvokeGate::new(&host, &executor);
        let response = gate
            .handle_frame(
                &plugin_id,
                &json!({"id": 1, "method": "host.invoke", "params": {}}),
            )
            .expect("disabled invoke gets response");
        check(
            "step1_disabled_precedes_frame_shape",
            auth_rejection_matches(
                &response,
                &host,
                &executor,
                RejectionReason::Disabled,
                None,
                None,
                None,
            ) && host.approval_queries.load(Ordering::SeqCst) == 0,
            json!({"response": response, "approval_queries": host.approval_queries.load(Ordering::SeqCst)}),
        );
    }

    // --- Step 2: frame shape errors ---
    {
        let host = ProbeHost::new(capabilities.clone());
        let executor = ProbeExecutor::new();
        let gate = HostInvokeGate::new(&host, &executor);
        let bad_jsonrpc = gate
            .handle_frame(
                &plugin_id,
                &json!({"id": 2, "method": "host.invoke", "params": {"service": "schedule", "method": "list", "params": {}}}),
            )
            .expect("bad jsonrpc response");
        let bad_params = gate
            .handle_frame(
                &plugin_id,
                &json!({
                    "jsonrpc": "2.0", "id": 3, "method": "host.invoke",
                    "params": {"service": "schedule", "method": "list", "params": {}, "extra": true}
                }),
            )
            .expect("bad params response");
        let scalar_inner = gate
            .handle_frame(
                &plugin_id,
                &json!({
                    "jsonrpc": "2.0", "id": 4, "method": "host.invoke",
                    "params": {"service": "schedule", "method": "list", "params": 1}
                }),
            )
            .expect("scalar inner response");
        let null_id = gate
            .handle_frame(
                &plugin_id,
                &json!({
                    "jsonrpc": "2.0", "id": null, "method": "host.invoke",
                    "params": {"service": "schedule", "method": "list", "params": {}}
                }),
            )
            .expect("null id response");
        check(
            "step2_frame_shape_validation",
            error_code(&bad_jsonrpc) == ERROR_INVALID_REQUEST
                && error_code(&bad_params) == ERROR_INVALID_PARAMS
                && error_code(&scalar_inner) == ERROR_INVALID_PARAMS
                && error_code(&null_id) == ERROR_INVALID_REQUEST
                && no_rejection_side_effects(&host, &executor)
                && host.approval_queries.load(Ordering::SeqCst) == 0,
            json!({"bad_jsonrpc": bad_jsonrpc, "bad_params": bad_params, "scalar_inner": scalar_inner, "null_id": null_id}),
        );
    }

    // --- Step 3: registry lookup and unopened mutation ---
    {
        let host = ProbeHost::new(capabilities.clone());
        let executor = ProbeExecutor::new();
        let gate = HostInvokeGate::new(&host, &executor);
        let unknown = gate
            .handle_frame(&plugin_id, &frame(json!(5), "schedule", "nope", json!({})))
            .expect("unknown method response");
        let unopened = gate
            .handle_frame(&plugin_id, &frame(json!(6), "schedule", "schedule", json!({"when": "later"})))
            .expect("unopened mutation response");
        check(
            "step3_registry_lookup_and_unopened_mutation",
            error_code(&unknown) == ERROR_METHOD_NOT_FOUND
                && error_code(&unopened) == ERROR_METHOD_NOT_FOUND
                && error_of(&unopened)["message"]
                    .as_str()
                    .unwrap_or("")
                    .contains("not open")
                && no_rejection_side_effects(&host, &executor)
                && host.approval_queries.load(Ordering::SeqCst) == 0,
            json!({"unknown": unknown, "unopened": unopened}),
        );
    }

    // --- Step 4: capability declaration ownership ---
    {
        let host = ProbeHost::new(vec!["schedule.read".to_string()]);
        let executor = ProbeExecutor::new();
        host.set_report(ApprovalState::Approved, FingerprintCheck::Matching);
        let gate = HostInvokeGate::new(&host, &executor);
        let response = gate
            .handle_frame(&plugin_id, &frame(json!(7), "secrets", "list", json!({})))
            .expect("undeclared response");
        check(
            "step4_undeclared_capability_rejected_before_approval",
            auth_rejection_matches(
                &response,
                &host,
                &executor,
                RejectionReason::Undeclared,
                Some("secrets"),
                Some("list"),
                Some("secrets.own"),
            ) && host.approval_queries.load(Ordering::SeqCst) == 0,
            json!({"response": response, "approval_queries": host.approval_queries.load(Ordering::SeqCst)}),
        );
    }

    // --- Step 5: approval states and fingerprint mapping ---
    let approval_cases = [
        ("pending_not_approved", ApprovalState::Pending, FingerprintCheck::Matching, RejectionReason::NotApproved),
        ("revoked", ApprovalState::Revoked, FingerprintCheck::Matching, RejectionReason::Revoked),
        ("invalid_fingerprint_changed", ApprovalState::Invalid, FingerprintCheck::Changed, RejectionReason::FingerprintChanged),
        ("unavailable_integrity_unavailable", ApprovalState::Unavailable, FingerprintCheck::Unavailable, RejectionReason::IntegrityUnavailable),
        ("approved_fingerprint_changed", ApprovalState::Approved, FingerprintCheck::Changed, RejectionReason::FingerprintChanged),
        ("approved_fingerprint_unavailable", ApprovalState::Approved, FingerprintCheck::Unavailable, RejectionReason::IntegrityUnavailable),
    ];
    for (name, state, fingerprint, reason) in approval_cases {
        let host = ProbeHost::new(capabilities.clone());
        let executor = ProbeExecutor::new();
        host.set_report(state, fingerprint);
        let gate = HostInvokeGate::new(&host, &executor);
        let response = gate
            .handle_frame(&plugin_id, &frame(json!(8), "secrets", "list", json!({})))
            .expect("approval rejection response");
        check(
            name,
            auth_rejection_matches(
                &response,
                &host,
                &executor,
                reason,
                Some("secrets"),
                Some("list"),
                Some("secrets.own"),
            ) && host.approval_queries.load(Ordering::SeqCst) == 1
                && host.recheck_calls.load(Ordering::SeqCst) == 0,
            json!({"response": response, "approval_queries": host.approval_queries.load(Ordering::SeqCst)}),
        );
    }

    // --- Step 5 approved + step 6 execute ---
    {
        let host = ProbeHost::new(capabilities.clone());
        let executor = ProbeExecutor::new();
        host.set_report(ApprovalState::Approved, FingerprintCheck::Matching);
        executor.set_mode(ExecMode::Ok(json!({"items": ["sched-1"]})));
        let gate = HostInvokeGate::new(&host, &executor);
        let response = gate
            .handle_frame(&plugin_id, &frame(json!(9), "schedule", "list", json!({"limit": 5})))
            .expect("approved response");
        let calls = executor.calls();
        check(
            "step5_approved_then_step6_executes",
            response.get("result") == Some(&json!({"items": ["sched-1"]}))
                && response.get("id") == Some(&json!(9))
                && host.records().is_empty()
                && host.events().is_empty()
                && calls.len() == 1
                && calls[0].0 == plugin_id
                && calls[0].1 == "schedule"
                && calls[0].2 == "list"
                && calls[0].3 == json!({"limit": 5})
                && host.approval_queries.load(Ordering::SeqCst) == 1
                && host.recheck_calls.load(Ordering::SeqCst) == 1,
            json!({"response": response, "calls": calls.iter().map(|c| json!({"plugin": c.0, "service": c.1, "method": c.2, "params": c.3})).collect::<Vec<_>>(), "approval_queries": host.approval_queries.load(Ordering::SeqCst), "recheck_calls": host.recheck_calls.load(Ordering::SeqCst)}),
        );
    }

    // --- Step 5b: TOCTOU recheck rejects before side effect ---
    {
        let host = ProbeHost::new(capabilities.clone());
        let executor = ProbeExecutor::new();
        host.set_report(ApprovalState::Approved, FingerprintCheck::Matching);
        host.set_recheck(Some(RejectionReason::Revoked));
        let gate = HostInvokeGate::new(&host, &executor);
        let response = gate
            .handle_frame(&plugin_id, &frame(json!(10), "schedule", "get", json!({"id": "sched-1"})))
            .expect("toctou response");
        check(
            "step5b_toctou_recheck_rejects_before_side_effect",
            auth_rejection_matches(
                &response,
                &host,
                &executor,
                RejectionReason::Revoked,
                Some("schedule"),
                Some("get"),
                Some("schedule.read"),
            ) && host.approval_queries.load(Ordering::SeqCst) == 1
                && host.recheck_calls.load(Ordering::SeqCst) == 1,
            json!({"response": response}),
        );
    }

    // --- Step 6 service failure taxonomy ---
    {
        let host = ProbeHost::new(capabilities.clone());
        let executor = ProbeExecutor::new();
        host.set_report(ApprovalState::Approved, FingerprintCheck::Matching);
        executor.set_mode(ExecMode::Service(
            ServiceFailureKind::Contention,
            "busy".to_string(),
        ));
        let gate = HostInvokeGate::new(&host, &executor);
        let response = gate
            .handle_frame(&plugin_id, &frame(json!(11), "schedule", "list", json!({})))
            .expect("service failure response");
        let data = error_of(&response).get("data");
        check(
            "step6_service_failure_kind_no_rejection_event",
            error_code(&response) == ERROR_REJECTED
                && data == Some(&json!({"service": "schedule", "method": "list", "kind": "contention"}))
                && host.records().is_empty()
                && host.events().is_empty()
                && executor.calls().len() == 1,
            json!({"response": response}),
        );
    }
    {
        let host = ProbeHost::new(capabilities.clone());
        let executor = ProbeExecutor::new();
        host.set_report(ApprovalState::Approved, FingerprintCheck::Matching);
        executor.set_mode(ExecMode::InvalidParams("bad params".to_string()));
        let gate = HostInvokeGate::new(&host, &executor);
        let response = gate
            .handle_frame(&plugin_id, &frame(json!(12), "schedule", "list", json!({})))
            .expect("invalid params response");
        check(
            "step6_service_invalid_params_no_data_no_rejection_event",
            error_code(&response) == ERROR_INVALID_PARAMS
                && error_of(&response).get("data").is_none()
                && host.records().is_empty()
                && host.events().is_empty(),
            json!({"response": response}),
        );
    }

    // --- Fresh status query trait seam on every invoke (pending -> approved) ---
    {
        let host = ProbeHost::new(capabilities.clone());
        let executor = ProbeExecutor::new();
        let gate = HostInvokeGate::new(&host, &executor);
        host.set_report(ApprovalState::Pending, FingerprintCheck::Matching);
        let first = gate
            .handle_frame(&plugin_id, &frame(json!(13), "schedule", "list", json!({})))
            .expect("first response");
        host.set_report(ApprovalState::Approved, FingerprintCheck::Matching);
        let second = gate
            .handle_frame(&plugin_id, &frame(json!(14), "schedule", "list", json!({})))
            .expect("second response");
        check(
            "approval_status_query_fresh_on_each_call",
            error_code(&first) == ERROR_REJECTED
                && error_of(&first)["data"]["reason"] == "not_approved"
                && second.get("result").is_some()
                && host.approval_queries.load(Ordering::SeqCst) == 2
                && executor.calls().len() == 1
                && host.records().len() == 1,
            json!({
                "first": first,
                "second": second,
                "approval_queries": host.approval_queries.load(Ordering::SeqCst),
                "executor_calls": executor.calls().len(),
            }),
        );
    }

    // --- Public approval status query JSON shape (PR#111 ext-loader seam) ---
    {
        let rejection = PluginRejection {
            interface: INTERFACE.to_string(),
            service: Some("schedule".to_string()),
            method: Some("list".to_string()),
            capability: "schedule.read".to_string(),
            reason: "not_approved".to_string(),
            code: ERROR_REJECTED,
            at: "2026-12-21T00:00:00Z".to_string(),
        };
        let status = ApprovalStatus {
            state: "pending".to_string(),
            capabilities: capabilities.clone(),
            execution: plugin_json["execution"].as_str().unwrap_or("declarative").to_string(),
            content_hash: Some(manifest_digest.clone()),
            approved_at: None,
            approved_capabilities: None,
            approved_execution: None,
            approved_content_hash: None,
            changed: false,
            integrity_error: None,
            last_rejection: Some(rejection),
        };
        let query = status.query_value(&plugin_id);
        check(
            "approval_status_query_shape",
            query["id"] == json!(plugin_id)
                && query["approval"]["state"] == json!("pending")
                && query["approval"]["capabilities"] == json!(capabilities)
                && query["approval"]["execution"] == plugin_json["execution"]
                && query["approval"]["content_hash"] == json!(manifest_digest)
                && query["approval"]["approved_at"].is_null()
                && query["last_rejection"]["reason"] == json!("not_approved")
                && query["last_rejection"]["interface"] == json!(INTERFACE)
                && query["last_rejection"]["code"] == json!(ERROR_REJECTED),
            query.clone(),
        );
        let status_query_example = query;
        write_results(&out_path, &package_dir, &checks, Some(status_query_example));
    }
    let failed = checks
        .iter()
        .filter(|check| check["pass"] != json!(true))
        .count();
    println!(
        "gate_trait_seam_probe: {} checks, {} failed, results={}",
        checks.len(),
        failed,
        out_path.display()
    );
    if failed > 0 {
        std::process::exit(1);
    }
}

fn write_results(out_path: &Path, package_dir: &Path, checks: &[Value], status_query: Option<Value>) {
    if let Some(parent) = out_path.parent() {
        let _ = fs::create_dir_all(parent);
    }
    let failed: Vec<&Value> = checks
        .iter()
        .filter(|check| check["pass"] != json!(true))
        .collect();
    let result = json!({
        "probe": "gate_trait_seam",
        "package": package_dir.display().to_string(),
        "checked_methods": HOST_INVOKE_METHODS.iter().map(|e| json!({"service": e.service, "method": e.method, "capability": e.capability})).collect::<Vec<_>>(),
        "checks": checks,
        "failed": failed,
        "passed": failed.is_empty(),
        "status_query_example": status_query,
    });
    fs::write(out_path, serde_json::to_string_pretty(&result).unwrap() + "\n")
        .expect("write gate probe results");
}
