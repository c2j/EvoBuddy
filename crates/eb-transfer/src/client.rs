//! Raw std-socket HTTP/1.1 client for the EvoRemote E2 Controller daemon.
//! Uses deterministic idempotency keys (`create-`, `release-`, `commit-`) so
//! duplicate clicks and restarts reconcile instead of duplicating execution
//! rights, and reconciles lost commit replies through GET /migrations/{id}.

use crate::{is_valid_sha256, is_valid_wire_id, now_unix_ms, random_hex, sha256_bytes, Result, TransferError};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::io::{Read, Write};
use std::net::{TcpStream, ToSocketAddrs};
use std::time::Duration;

pub const UPLOAD_CHUNK_SIZE: usize = 64 * 1024;
const MAX_RESPONSE_BYTES: usize = 16 * 1024 * 1024;
const MAX_CHUNK_COUNT: u64 = 1024;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ControllerConfig {
    pub base_url: String,
    pub auth_token: Option<String>,
    pub target_pairing_token: Option<String>,
    pub timeout_ms: u64,
}

impl ControllerConfig {
    pub fn new(base_url: impl Into<String>, auth_token: Option<String>) -> Self {
        Self {
            base_url: base_url.into(),
            auth_token,
            target_pairing_token: None,
            timeout_ms: 30_000,
        }
    }

    pub fn with_timeout_ms(mut self, timeout_ms: u64) -> Self {
        self.timeout_ms = timeout_ms;
        self
    }

    pub fn with_target_pairing_token(mut self, token: impl Into<String>) -> Self {
        self.target_pairing_token = Some(token.into());
        self
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RunnerRegistration {
    pub tenant_id: String,
    pub runner_id: String,
    pub incarnation: Value,
    pub runner_credential: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct StartClaimOutcome {
    pub intent_id: String,
    pub migration_id: String,
    pub attempt_id: String,
    pub platform_instance_id: String,
    pub execution_epoch: u64,
    pub start_state: String,
    pub replayed: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct StartAckOutcome {
    pub intent_id: String,
    pub start_state: String,
    pub phase: String,
    pub replayed: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct TransferIdentity {
    pub task_id: String,
    pub execution_id: String,
    pub migration_id: String,
    pub source_runner_id: String,
    pub source_attempt_id: String,
    pub source_epoch: u64,
    pub target_runner_id: String,
    pub target_attempt_id: String,
    pub platform_instance_id: String,
    pub image_digest: String,
    pub policy_version: u64,
}

impl TransferIdentity {
    pub fn validate(&self) -> Result<()> {
        for (name, value) in [
            ("task_id", self.task_id.as_str()),
            ("execution_id", self.execution_id.as_str()),
            ("migration_id", self.migration_id.as_str()),
            ("source_runner_id", self.source_runner_id.as_str()),
            ("source_attempt_id", self.source_attempt_id.as_str()),
            ("target_runner_id", self.target_runner_id.as_str()),
            ("target_attempt_id", self.target_attempt_id.as_str()),
            ("platform_instance_id", self.platform_instance_id.as_str()),
        ] {
            if !is_valid_wire_id(value) {
                return Err(TransferError::InvalidInput(format!(
                    "{name} {value:?} is not a valid wire id"
                )));
            }
        }
        if self.source_epoch == 0 {
            return Err(TransferError::InvalidInput(
                "source_epoch must be >= 1".into(),
            ));
        }
        if self.policy_version == 0 {
            return Err(TransferError::InvalidInput(
                "policy_version must be >= 1".into(),
            ));
        }
        if !is_valid_sha256(&self.image_digest) {
            return Err(TransferError::InvalidInput(format!(
                "image_digest {:?} must be a pinned sha256",
                self.image_digest
            )));
        }
        Ok(())
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ReadyCredential {
    pub credential_version: u32,
    pub credential_id: String,
    pub migration_id: String,
    pub task_id: String,
    pub target_runner_id: String,
    pub target_attempt_id: String,
    pub platform_instance_id: String,
    pub manifest_digest: String,
    pub image_digest: String,
    pub policy_version: u64,
    pub issued_epoch: u64,
    pub issued_at_unix_ms: u64,
    pub expires_at_unix_ms: u64,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct TransferConfirmation {
    pub migration_id: String,
    pub task_id: String,
    pub execution_id: String,
    pub phase: String,
    pub state_version: u64,
    pub manifest_digest: String,
    pub package_digest: String,
    pub owner_kind: String,
    pub owner_runner_id: String,
    pub owner_attempt_id: String,
    pub execution_epoch: u64,
    pub commit_old_epoch: u64,
    pub commit_new_epoch: u64,
    pub commit_committed_at_unix_ms: u64,
    pub credential_id: String,
    pub start_intent_id: String,
    pub start_state: String,
    pub start_claimed_at_unix_ms: u64,
    pub start_confirmed_at_unix_ms: u64,
    pub start_runner_id: String,
    pub start_attempt_id: String,
    pub platform_instance_id: String,
    pub target_runner_id: String,
    pub target_attempt_id: String,
    pub source_runner_id: String,
    pub source_epoch: u64,
    pub stop_proof_digest: String,
    pub migration_view: Value,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ValidationOutcome {
    pub needs_review: bool,
    pub ready_credential: Option<ReadyCredential>,
    pub reason: Option<String>,
    pub tool_call_count: u64,
    pub non_retryable_tool_calls: u64,
    pub migration: Value,
}

#[derive(Debug)]
struct RawError {
    status: u16,
    code: String,
    message: String,
}

impl RawError {
    fn is_network(&self) -> bool {
        self.status == 0
    }

    fn into_transfer(self, context: &str) -> TransferError {
        TransferError::Protocol(format!(
            "{context}: http status {} code {}: {}",
            self.status, self.code, self.message
        ))
    }
}

struct Endpoint {
    host: String,
    port: u16,
    base_path: String,
}

pub struct ControllerClient {
    config: ControllerConfig,
    endpoint: Endpoint,
}

impl ControllerClient {
    pub fn new(config: ControllerConfig) -> Result<Self> {
        let endpoint = parse_base_url(&config.base_url)?;
        for (name, token) in [
            ("auth token", config.auth_token.as_deref()),
            ("target pairing token", config.target_pairing_token.as_deref()),
        ] {
            if let Some(token) = token {
                if token.trim().is_empty() {
                    return Err(TransferError::InvalidInput(format!(
                        "{name} must not be empty when set"
                    )));
                }
                if token.contains('\r') || token.contains('\n') {
                    return Err(TransferError::InvalidInput(format!(
                        "{name} must not contain CR/LF"
                    )));
                }
            }
        }
        if config.timeout_ms == 0 {
            return Err(TransferError::InvalidInput(
                "controller timeout_ms must be > 0".into(),
            ));
        }
        Ok(Self { config, endpoint })
    }

    pub fn config(&self) -> &ControllerConfig {
        &self.config
    }

    fn next_request_id(&self) -> Result<String> {
        Ok(format!("req-{}", random_hex(8)?))
    }

    fn envelope(&self, body: Value, options: EnvelopeOptions) -> Result<Value> {
        Ok(json!({
            "protocol_version": 1,
            "request_id": self.next_request_id()?,
            "idempotency_key": options.idempotency_key,
            "task_id": options.task_id,
            "execution_id": options.execution_id,
            "migration_id": options.migration_id,
            "execution_epoch": options.execution_epoch,
            "expected_state_version": Value::Null,
            "body": body,
        }))
    }

    fn request_json(
        &self,
        method: &str,
        path: &str,
        body: Option<&Value>,
    ) -> std::result::Result<Value, RawError> {
        self.request_json_with_auth(method, path, body, self.config.auth_token.as_deref())
    }

    fn request_json_with_auth(
        &self,
        method: &str,
        path: &str,
        body: Option<&Value>,
        auth_token: Option<&str>,
    ) -> std::result::Result<Value, RawError> {
        let bytes = body
            .map(|value| serde_json::to_vec(value).map_err(|error| RawError {
                status: 0,
                code: "serialize_error".into(),
                message: error.to_string(),
            }))
            .transpose()?;
        let response = self.send_with_auth(method, path, bytes.as_deref(), None, auth_token)?;
        parse_json_body(&response)
    }

    fn send(
        &self,
        method: &str,
        path: &str,
        body: Option<&[u8]>,
        extra_headers: Option<(&str, &str)>,
    ) -> std::result::Result<Vec<u8>, RawError> {
        self.send_with_auth(
            method,
            path,
            body,
            extra_headers,
            self.config.auth_token.as_deref(),
        )
    }

    fn send_with_auth(
        &self,
        method: &str,
        path: &str,
        body: Option<&[u8]>,
        extra_headers: Option<(&str, &str)>,
        auth_token: Option<&str>,
    ) -> std::result::Result<Vec<u8>, RawError> {
        let timeout = Duration::from_millis(self.config.timeout_ms);
        let mut stream = connect_any(&self.endpoint, timeout)?;
        let _ = stream.set_read_timeout(Some(timeout));
        let _ = stream.set_write_timeout(Some(timeout));
        let body_bytes = body.unwrap_or(&[]);
        let mut request = format!(
            "{method} {}{} HTTP/1.1\r\nHost: {}:{}\r\nConnection: close\r\n",
            self.endpoint.base_path, path, self.endpoint.host, self.endpoint.port
        );
        if let Some(token) = auth_token {
            request.push_str(&format!("Authorization: Bearer {token}\r\n"));
        }
        if body.is_some() {
            request.push_str("Content-Type: application/json\r\n");
        }
        if let Some((name, value)) = extra_headers {
            if name.contains('\r') || name.contains('\n') || value.contains('\r') || value.contains('\n') {
                return Err(RawError {
                    status: 0,
                    code: "invalid_header".into(),
                    message: "header contains CR/LF".into(),
                });
            }
            request.push_str(&format!("{name}: {value}\r\n"));
        }
        request.push_str(&format!("Content-Length: {}\r\n\r\n", body_bytes.len()));
        stream
            .write_all(request.as_bytes())
            .and_then(|_| stream.write_all(body_bytes))
            .and_then(|_| stream.flush())
            .map_err(|error| RawError {
                status: 0,
                code: "write_error".into(),
                message: error.to_string(),
            })?;
        read_http_response(&mut stream)
    }

    fn send_json_retry(
        &self,
        method: &str,
        path: &str,
        body: &Value,
    ) -> std::result::Result<Value, RawError> {
        self.send_json_retry_with_auth(method, path, body, self.config.auth_token.as_deref())
    }

    fn send_json_retry_with_auth(
        &self,
        method: &str,
        path: &str,
        body: &Value,
        auth_token: Option<&str>,
    ) -> std::result::Result<Value, RawError> {
        match self.request_json_with_auth(method, path, Some(body), auth_token) {
            Err(error) if error.is_network() => {
                self.request_json_with_auth(method, path, Some(body), auth_token)
            }
            other => other,
        }
    }

    pub fn capabilities(&self) -> Result<Value> {
        self.request_json("GET", "/v1/capabilities", None)
            .map_err(|error| error.into_transfer("capabilities"))
    }

    pub fn get_migration(&self, migration_id: &str) -> Result<Value> {
        require_wire_id("migration_id", migration_id)?;
        let path = format!("/v1/migrations/{migration_id}");
        let response = match self.request_json("GET", &path, None) {
            Err(error) if error.is_network() => self.request_json("GET", &path, None),
            other => other,
        }
        .map_err(|error| error.into_transfer("get migration"))?;
        extract_migration(response)
    }

    /// Register the target runner with the pairing token. This is a read-only
    /// authority preflight (it issues a runner credential but does not move
    /// execution authority) and must succeed before commit.
    pub fn register_runner(
        &self,
        runner_id: &str,
        pairing_token: &str,
    ) -> Result<RunnerRegistration> {
        require_wire_id("runner_id", runner_id)?;
        if pairing_token.trim().is_empty()
            || pairing_token.contains('\r')
            || pairing_token.contains('\n')
        {
            return Err(TransferError::InvalidInput(
                "target pairing token must be non-empty without CR/LF".into(),
            ));
        }
        let response = self
            .request_json_with_auth(
                "POST",
                "/internal/runners/register",
                Some(&json!({ "runner_id": runner_id })),
                Some(pairing_token),
            )
            .map_err(|error| error.into_transfer("register target runner"))?;
        let registration: RunnerRegistration = serde_json::from_value(response).map_err(|error| {
            TransferError::Protocol(format!("invalid runner registration response: {error}"))
        })?;
        if !is_valid_wire_id(&registration.tenant_id)
            || registration.runner_id != runner_id
            || registration.runner_credential.trim().is_empty()
            || registration.runner_credential.contains('\r')
            || registration.runner_credential.contains('\n')
        {
            return Err(TransferError::Protocol(
                "runner registration response does not match the target runner".into(),
            ));
        }
        Ok(registration)
    }

    /// Claim the committed start intent on behalf of the bound target runner.
    pub fn claim_start(
        &self,
        identity: &TransferIdentity,
        execution_epoch: u64,
        runner_credential: &str,
    ) -> Result<StartClaimOutcome> {
        identity.validate()?;
        if execution_epoch == 0 {
            return Err(TransferError::InvalidInput(
                "target execution_epoch must be >= 1".into(),
            ));
        }
        let path = format!(
            "/internal/runners/{}/start/claim",
            identity.target_runner_id
        );
        let body = json!({
            "migration_id": identity.migration_id,
            "execution_epoch": execution_epoch,
            "attempt_id": identity.target_attempt_id,
            "platform_instance_id": identity.platform_instance_id,
        });
        let response = self
            .send_json_retry_with_auth("POST", &path, &body, Some(runner_credential))
            .map_err(|error| error.into_transfer("claim target start intent"))?;
        let outcome: StartClaimOutcome = serde_json::from_value(response).map_err(|error| {
            TransferError::Protocol(format!("invalid start claim response: {error}"))
        })?;
        if !is_valid_wire_id(&outcome.intent_id)
            || outcome.migration_id != identity.migration_id
            || outcome.attempt_id != identity.target_attempt_id
            || outcome.platform_instance_id != identity.platform_instance_id
            || outcome.execution_epoch != execution_epoch
            || !matches!(outcome.start_state.as_str(), "claimed_unknown" | "confirmed")
        {
            return Err(TransferError::Protocol(
                "start claim response does not match the bound target attempt".into(),
            ));
        }
        Ok(outcome)
    }

    /// Confirm that the target platform instance and agent resumed execution.
    pub fn ack_start(
        &self,
        identity: &TransferIdentity,
        execution_epoch: u64,
        intent_id: &str,
        runner_credential: &str,
    ) -> Result<StartAckOutcome> {
        identity.validate()?;
        require_wire_id("intent_id", intent_id)?;
        let path = format!(
            "/internal/runners/{}/start/ack",
            identity.target_runner_id
        );
        let body = json!({
            "migration_id": identity.migration_id,
            "intent_id": intent_id,
            "execution_epoch": execution_epoch,
            "attempt_id": identity.target_attempt_id,
            "platform_instance_id": identity.platform_instance_id,
            "confirmed_resumed": true,
        });
        let response = self
            .send_json_retry_with_auth("POST", &path, &body, Some(runner_credential))
            .map_err(|error| error.into_transfer("ack target start intent"))?;
        let outcome: StartAckOutcome = serde_json::from_value(response).map_err(|error| {
            TransferError::Protocol(format!("invalid start ack response: {error}"))
        })?;
        if outcome.intent_id != intent_id
            || outcome.start_state != "confirmed"
            || !matches!(outcome.phase.as_str(), "committed" | "resumed")
        {
            return Err(TransferError::Protocol(
                "start ack response does not confirm the bound start intent".into(),
            ));
        }
        Ok(outcome)
    }

    /// Register, claim and acknowledge the target runner start so the
    /// Controller reaches `Resumed` with a confirmed start intent.
    pub fn activate_target(
        &self,
        identity: &TransferIdentity,
        execution_epoch: u64,
    ) -> Result<StartAckOutcome> {
        identity.validate()?;
        let pairing = self
            .config
            .target_pairing_token
            .as_deref()
            .ok_or_else(|| {
                TransferError::InvalidInput(
                    "target pairing credential is required for Resumed acceptance".into(),
                )
            })?;
        let registration = self.register_runner(&identity.target_runner_id, pairing)?;
        let claim = self.claim_start(identity, execution_epoch, &registration.runner_credential)?;
        let ack = self.ack_start(
            identity,
            execution_epoch,
            &claim.intent_id,
            &registration.runner_credential,
        )?;
        if ack.phase != "resumed" {
            return Err(TransferError::Protocol(format!(
                "start ack left migration in phase {:?}, expected resumed",
                ack.phase
            )));
        }
        Ok(ack)
    }

    /// Create the migration, or reconcile with an already-created migration
    /// when the reply was lost or the request is replayed across restarts.
    pub fn ensure_migration(&self, identity: &TransferIdentity) -> Result<Value> {
        identity.validate()?;
        let body = json!({
            "task_id": identity.task_id,
            "execution_id": identity.execution_id,
            "migration_id": identity.migration_id,
            "source_runner_id": identity.source_runner_id,
            "source_attempt_id": identity.source_attempt_id,
            "source_epoch": identity.source_epoch,
            "target_runner_id": identity.target_runner_id,
            "target_attempt_id": identity.target_attempt_id,
            "platform_instance_id": identity.platform_instance_id,
            "image_digest": identity.image_digest,
            "policy_version": identity.policy_version,
        });
        let envelope = self.envelope(
            body,
            EnvelopeOptions {
                idempotency_key: Some(format!("create-{}", identity.migration_id)),
                task_id: Some(identity.task_id.clone()),
                execution_id: Some(identity.execution_id.clone()),
                migration_id: Some(identity.migration_id.clone()),
                execution_epoch: None,
            },
        )?;
        let created = self.send_json_retry("POST", "/v1/migrations", &envelope);
        match created {
            Ok(response) => {
                let view = extract_migration(response)?;
                verify_migration_identity(&view, identity)?;
                Ok(view)
            }
            Err(error) => {
                // Lost reply / deterministic-key replay across restart: the
                // authoritative GET decides whether the migration exists with
                // the same identity.
                match self.get_migration(&identity.migration_id) {
                    Ok(view) => {
                        verify_migration_identity(&view, identity)?;
                        Ok(view)
                    }
                    Err(_) => Err(error.into_transfer("create migration")),
                }
            }
        }
    }

    pub fn create_upload(
        &self,
        migration_id: &str,
        package_digest: &str,
        total_size: u64,
    ) -> Result<String> {
        require_wire_id("migration_id", migration_id)?;
        if !is_valid_sha256(package_digest) {
            return Err(TransferError::InvalidInput(format!(
                "package_digest {package_digest:?} is not a valid sha256"
            )));
        }
        if total_size == 0 || total_size > 16 * 1024 * 1024 {
            return Err(TransferError::InvalidInput(format!(
                "package size {total_size} outside 1..=16MiB"
            )));
        }
        let body = json!({
            "manifest_digest": package_digest,
            "total_size": total_size,
        });
        let envelope = self.envelope(
            body,
            EnvelopeOptions {
                idempotency_key: None,
                task_id: None,
                execution_id: None,
                migration_id: Some(migration_id.to_string()),
                execution_epoch: None,
            },
        )?;
        let response = self
            .request_json(
                "POST",
                &format!("/v1/migrations/{migration_id}/uploads"),
                Some(&envelope),
            )
            .map_err(|error| error.into_transfer("create upload"))?;
        response
            .get("upload_id")
            .and_then(Value::as_str)
            .map(str::to_string)
            .ok_or_else(|| TransferError::Protocol("create upload response lacks upload_id".into()))
    }

    pub fn put_chunk(
        &self,
        migration_id: &str,
        upload_id: &str,
        index: u64,
        bytes: &[u8],
    ) -> Result<Value> {
        require_wire_id("migration_id", migration_id)?;
        require_wire_id("upload_id", upload_id)?;
        if bytes.is_empty() || bytes.len() > UPLOAD_CHUNK_SIZE {
            return Err(TransferError::InvalidInput(format!(
                "chunk length {} outside 1..={UPLOAD_CHUNK_SIZE}",
                bytes.len()
            )));
        }
        let digest = sha256_bytes(bytes);
        let path = format!(
            "/v1/migrations/{migration_id}/uploads/{upload_id}/chunks/{index}"
        );
        let attempt = || -> std::result::Result<Vec<u8>, RawError> {
            self.send(
                "PUT",
                &path,
                Some(bytes),
                Some(("X-Chunk-Sha256", &digest)),
            )
        };
        let response = match attempt() {
            Err(error) if error.is_network() => attempt(),
            other => other,
        }
        .map_err(|error| error.into_transfer("put chunk"))?;
        parse_json_body(&response).map_err(|error| error.into_transfer("put chunk"))
    }

    pub fn upload_package(
        &self,
        migration_id: &str,
        upload_id: &str,
        package_bytes: &[u8],
    ) -> Result<()> {
        if package_bytes.is_empty() {
            return Err(TransferError::InvalidInput(
                "package bytes must not be empty".into(),
            ));
        }
        if package_bytes.len() > 16 * 1024 * 1024 {
            return Err(TransferError::InvalidInput(
                "package bytes exceed 16MiB controller ceiling".into(),
            ));
        }
        let chunks = package_bytes.chunks(UPLOAD_CHUNK_SIZE);
        let count = chunks.len() as u64;
        if count == 0 || count > MAX_CHUNK_COUNT {
            return Err(TransferError::InvalidInput(format!(
                "chunk count {count} exceeds controller limit {MAX_CHUNK_COUNT}"
            )));
        }
        for (index, chunk) in package_bytes.chunks(UPLOAD_CHUNK_SIZE).enumerate() {
            let response = self.put_chunk(migration_id, upload_id, index as u64, chunk)?;
            if response
                .get("index")
                .and_then(Value::as_u64)
                .is_some_and(|value| value != index as u64)
            {
                return Err(TransferError::Protocol(format!(
                    "chunk {index} response reported a different index"
                )));
            }
        }
        Ok(())
    }

    pub fn complete_upload(&self, migration_id: &str, upload_id: &str) -> Result<Value> {
        require_wire_id("migration_id", migration_id)?;
        require_wire_id("upload_id", upload_id)?;
        let envelope = self.envelope(
            json!({}),
            EnvelopeOptions {
                idempotency_key: None,
                task_id: None,
                execution_id: None,
                migration_id: Some(migration_id.to_string()),
                execution_epoch: None,
            },
        )?;
        let path = format!(
            "/v1/migrations/{migration_id}/uploads/{upload_id}/complete"
        );
        self.send_json_retry("POST", &path, &envelope)
            .map_err(|error| error.into_transfer("complete upload"))
    }

    pub fn validate(&self, migration_id: &str) -> Result<ValidationOutcome> {
        require_wire_id("migration_id", migration_id)?;
        let envelope = self.envelope(
            json!({}),
            EnvelopeOptions {
                idempotency_key: None,
                task_id: None,
                execution_id: None,
                migration_id: Some(migration_id.to_string()),
                execution_epoch: None,
            },
        )?;
        let path = format!("/v1/migrations/{migration_id}/validate");
        let response = self
            .send_json_retry("POST", &path, &envelope)
            .map_err(|error| error.into_transfer("validate package"))?;
        let needs_review = response
            .get("needs_review")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let reason = response
            .get("reason")
            .and_then(Value::as_str)
            .map(str::to_string);
        let ready_credential = match response.get("ready_credential") {
            None | Some(Value::Null) => None,
            Some(value) => Some(
                serde_json::from_value::<ReadyCredential>(value.clone()).map_err(|error| {
                    TransferError::Protocol(format!("invalid ready_credential: {error}"))
                })?,
            ),
        };
        let migration = response
            .get("migration")
            .cloned()
            .ok_or_else(|| TransferError::Protocol("validate response lacks migration view".into()))?;
        if needs_review && ready_credential.is_some() {
            return Err(TransferError::Protocol(
                "validate response marked needs_review but also carried a credential".into(),
            ));
        }
        if !needs_review && ready_credential.is_none() {
            return Err(TransferError::Protocol(
                "validate response did not carry a ready credential".into(),
            ));
        }
        if let Some(credential) = &ready_credential {
            if credential.migration_id != migration_id {
                return Err(TransferError::Protocol(format!(
                    "ready credential migration {} does not match {}",
                    credential.migration_id, migration_id
                )));
            }
        }
        Ok(ValidationOutcome {
            needs_review,
            ready_credential,
            reason,
            tool_call_count: response
                .get("tool_call_count")
                .and_then(Value::as_u64)
                .unwrap_or(0),
            non_retryable_tool_calls: response
                .get("non_retryable_tool_calls")
                .and_then(Value::as_u64)
                .unwrap_or(0),
            migration,
        })
    }

    pub fn source_release(
        &self,
        identity: &TransferIdentity,
        package_digest: &str,
        stop_proof_digest: &str,
    ) -> Result<Value> {
        identity.validate()?;
        if !is_valid_sha256(package_digest) || !is_valid_sha256(stop_proof_digest) {
            return Err(TransferError::InvalidInput(
                "source-release digests must be valid sha256 values".into(),
            ));
        }
        let body = json!({
            "source_runner_id": identity.source_runner_id,
            "source_epoch": identity.source_epoch,
            "manifest_digest": package_digest,
            "stop_proof_digest": stop_proof_digest,
        });
        let envelope = self.envelope(
            body,
            EnvelopeOptions {
                idempotency_key: Some(format!("release-{}", identity.migration_id)),
                task_id: Some(identity.task_id.clone()),
                execution_id: Some(identity.execution_id.clone()),
                migration_id: Some(identity.migration_id.clone()),
                execution_epoch: None,
            },
        )?;
        let path = format!("/v1/migrations/{}/source-release", identity.migration_id);
        let attempt = self.send_json_retry("POST", &path, &envelope);
        match attempt {
            Ok(response) => extract_migration(response),
            Err(error) => {
                // Lost reply or idempotency expiry: GET is authoritative.
                if let Ok(view) = self.get_migration(&identity.migration_id) {
                    if view_phase(&view).is_some_and(|phase| {
                        matches!(phase, "source_released" | "committed" | "resumed")
                    }) && view
                        .pointer("/source_release/stop_proof_digest")
                        .and_then(Value::as_str)
                        == Some(stop_proof_digest)
                        && view
                            .pointer("/source_release/manifest_digest")
                            .and_then(Value::as_str)
                            == Some(package_digest)
                    {
                        return Ok(view);
                    }
                }
                Err(error.into_transfer("source release"))
            }
        }
    }

    pub fn commit(
        &self,
        identity: &TransferIdentity,
        ready_credential: &ReadyCredential,
    ) -> Result<Value> {
        identity.validate()?;
        if ready_credential.migration_id != identity.migration_id {
            return Err(TransferError::InvalidInput(
                "ready credential belongs to another migration".into(),
            ));
        }
        let body = json!({"ready_credential": ready_credential});
        let envelope = self.envelope(
            body,
            EnvelopeOptions {
                idempotency_key: Some(format!("commit-{}", identity.migration_id)),
                task_id: Some(identity.task_id.clone()),
                execution_id: Some(identity.execution_id.clone()),
                migration_id: Some(identity.migration_id.clone()),
                execution_epoch: Some(identity.source_epoch),
            },
        )?;
        let path = format!("/v1/migrations/{}/commit", identity.migration_id);
        let result = self.send_json_retry("POST", &path, &envelope);
        match result {
            Ok(response) => extract_migration(response),
            Err(error) => {
                // Commit may have landed before the connection dropped or the
                // idempotency record expired. Reconcile against authoritative
                // GET and only accept a commit bound to this exact credential.
                if let Ok(view) = self.get_migration(&identity.migration_id) {
                    if view_phase(&view)
                        .is_some_and(|phase| matches!(phase, "committed" | "resumed"))
                        && view
                            .pointer("/commit/credential_id")
                            .and_then(Value::as_str)
                            == Some(ready_credential.credential_id.as_str())
                        && view.pointer("/start_intent").is_some_and(|value| !value.is_null())
                    {
                        return Ok(view);
                    }
                }
                Err(error.into_transfer("commit execution right"))
            }
        }
    }

    /// Fetch the authoritative migration view and require a confirmed target
    /// start: `Resumed` phase, durable CommitRecord and a StartIntent in
    /// `confirmed` with claimed/confirmed timestamps, all bound to the expected
    /// transaction.
    pub fn confirm(
        &self,
        identity: &TransferIdentity,
        package_digest: &str,
        stop_proof_digest: &str,
    ) -> Result<TransferConfirmation> {
        let view = self.get_migration(&identity.migration_id)?;
        build_confirmation(
            &view,
            Some(identity),
            Some(package_digest),
            Some(stop_proof_digest),
        )
    }

    /// End-to-end staged handoff used by tests and as the non-journaled
    /// baseline path. The orchestrator calls the individual stages so it can
    /// persist the credential before source-release/commit.
    pub fn transfer_package(
        &self,
        identity: &TransferIdentity,
        package_bytes: &[u8],
        stop_proof_digest: &str,
    ) -> Result<(ReadyCredential, ValidationOutcome, TransferConfirmation)> {
        let package_digest = sha256_bytes(package_bytes);
        let view = self.ensure_migration(identity)?;
        let phase = view_phase(&view).unwrap_or("").to_string();
        let outcome = match phase.as_str() {
            "committed" | "resumed" => {
                if phase == "committed" {
                    let epoch = view
                        .pointer("/commit/new_epoch")
                        .and_then(Value::as_u64)
                        .ok_or_else(|| {
                            TransferError::Protocol(
                                "committed migration view lacks commit.new_epoch".into(),
                            )
                        })?;
                    self.activate_target(identity, epoch)?;
                }
                let confirmation = self.confirm(identity, &package_digest, stop_proof_digest)?;
                let credential = ReadyCredential {
                    credential_version: 1,
                    credential_id: view
                        .pointer("/commit/credential_id")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_string(),
                    migration_id: identity.migration_id.clone(),
                    task_id: identity.task_id.clone(),
                    target_runner_id: identity.target_runner_id.clone(),
                    target_attempt_id: identity.target_attempt_id.clone(),
                    platform_instance_id: identity.platform_instance_id.clone(),
                    manifest_digest: package_digest.clone(),
                    image_digest: identity.image_digest.clone(),
                    policy_version: identity.policy_version,
                    issued_epoch: identity.source_epoch,
                    issued_at_unix_ms: 0,
                    expires_at_unix_ms: 0,
                };
                return Ok((
                    credential,
                    ValidationOutcome {
                        needs_review: false,
                        ready_credential: None,
                        reason: None,
                        tool_call_count: 0,
                        non_retryable_tool_calls: 0,
                        migration: view,
                    },
                    confirmation,
                ));
            }
            "needs_review" => {
                return Err(TransferError::E2(format!(
                    "controller requires review: {}",
                    view.get("needs_review_reason")
                        .and_then(Value::as_str)
                        .unwrap_or("unspecified")
                )));
            }
            "ready" => self.validate(&identity.migration_id)?,
            "source_released" => {
                return Err(TransferError::Protocol(
                    "migration is already source_released; use the journaled orchestrator to resume commit"
                        .into(),
                ));
            }
            "preparing" | "quiescing" | "exporting" | "validating" => {
                let upload_id =
                    self.create_upload(&identity.migration_id, &package_digest, package_bytes.len() as u64)?;
                self.upload_package(&identity.migration_id, &upload_id, package_bytes)?;
                self.complete_upload(&identity.migration_id, &upload_id)?;
                self.validate(&identity.migration_id)?
            }
            other => {
                return Err(TransferError::Protocol(format!(
                    "migration {} is in phase {other:?}; cannot upload",
                    identity.migration_id
                )));
            }
        };
        if outcome.needs_review {
            return Err(TransferError::E2(format!(
                "controller requires review: {}",
                outcome.reason.unwrap_or_else(|| "unspecified reason".into())
            )));
        }
        let credential = outcome.ready_credential.clone().ok_or_else(|| {
            TransferError::Protocol("validate succeeded without a ready credential".into())
        })?;
        if credential.migration_id != identity.migration_id
            || credential.task_id != identity.task_id
            || credential.manifest_digest != package_digest
            || credential.image_digest != identity.image_digest
            || credential.policy_version != identity.policy_version
        {
            return Err(TransferError::Protocol(
                "ready credential bindings do not match the transfer identity/package".into(),
            ));
        }
        if view_phase(&outcome.migration) == Some("ready") {
            self.source_release(identity, &package_digest, stop_proof_digest)?;
        }
        let committed = self.commit(identity, &credential)?;
        let target_epoch = committed
            .pointer("/commit/new_epoch")
            .and_then(Value::as_u64)
            .ok_or_else(|| {
                TransferError::Protocol("committed migration view lacks commit.new_epoch".into())
            })?;
        let _ = self.activate_target(identity, target_epoch)?;
        let confirmation = self.confirm(identity, &package_digest, stop_proof_digest)?;
        Ok((credential, outcome, confirmation))
    }
}

struct EnvelopeOptions {
    idempotency_key: Option<String>,
    task_id: Option<String>,
    execution_id: Option<String>,
    migration_id: Option<String>,
    execution_epoch: Option<u64>,
}

fn require_wire_id(name: &str, value: &str) -> Result<()> {
    if !is_valid_wire_id(value) {
        return Err(TransferError::InvalidInput(format!(
            "{name} {value:?} is not a valid wire id"
        )));
    }
    Ok(())
}

fn parse_base_url(base_url: &str) -> Result<Endpoint> {
    let rest = base_url
        .strip_prefix("http://")
        .ok_or_else(|| TransferError::InvalidInput("controller base_url must use http://".into()))?;
    if rest.is_empty() || rest.contains('@') || rest.contains('?') || rest.contains('#') {
        return Err(TransferError::InvalidInput(format!(
            "invalid controller base_url {base_url:?}"
        )));
    }
    let (authority, path) = match rest.split_once('/') {
        Some((authority, path)) => (authority, path),
        None => (rest, ""),
    };
    if authority.is_empty() {
        return Err(TransferError::InvalidInput(
            "controller base_url lacks host".into(),
        ));
    }
    let (host, port) = if let Some(rest) = authority.strip_prefix('[') {
        let (host, tail) = rest
            .split_once(']')
            .ok_or_else(|| TransferError::InvalidInput("unterminated IPv6 host".into()))?;
        let port = match tail.strip_prefix(':') {
            Some(port) => port
                .parse::<u16>()
                .map_err(|_| TransferError::InvalidInput("invalid controller port".into()))?,
            None if tail.is_empty() => 80,
            None => {
                return Err(TransferError::InvalidInput(
                    "invalid controller authority".into(),
                ))
            }
        };
        (host.to_string(), port)
    } else if let Some((host, port)) = authority.rsplit_once(':') {
        if host.contains(':') {
            return Err(TransferError::InvalidInput(
                "IPv6 hosts need [] brackets".into(),
            ));
        }
        let port = port
            .parse::<u16>()
            .map_err(|_| TransferError::InvalidInput("invalid controller port".into()))?;
        (host.to_string(), port)
    } else {
        (authority.to_string(), 80)
    };
    if host.is_empty() || port == 0 || host.chars().any(char::is_whitespace) {
        return Err(TransferError::InvalidInput(format!(
            "invalid controller host/port in {base_url:?}"
        )));
    }
    let base_path = if path.is_empty() {
        String::new()
    } else {
        format!("/{}", path.trim_end_matches('/'))
    };
    Ok(Endpoint {
        host,
        port,
        base_path,
    })
}

fn connect_any(endpoint: &Endpoint, timeout: Duration) -> std::result::Result<TcpStream, RawError> {
    let addrs = (endpoint.host.as_str(), endpoint.port)
        .to_socket_addrs()
        .map_err(|error| RawError {
            status: 0,
            code: "resolve_error".into(),
            message: format!("cannot resolve {}: {error}", endpoint.host),
        })?;
    let mut last_error = None;
    for addr in addrs {
        match TcpStream::connect_timeout(&addr, timeout) {
            Ok(stream) => return Ok(stream),
            Err(error) => last_error = Some(error),
        }
    }
    Err(RawError {
        status: 0,
        code: "connect_error".into(),
        message: last_error
            .map(|error| error.to_string())
            .unwrap_or_else(|| "no addresses resolved".into()),
    })
}

fn read_http_response(stream: &mut TcpStream) -> std::result::Result<Vec<u8>, RawError> {
    let mut buffer = Vec::with_capacity(4096);
    let mut scratch = [0u8; 4096];
    let header_end = loop {
        if let Some(position) = buffer
            .windows(4)
            .position(|window| window == b"\r\n\r\n")
        {
            break position;
        }
        if buffer.len() > 64 * 1024 {
            return Err(RawError {
                status: 0,
                code: "response_header_too_large".into(),
                message: "controller response headers exceed 64KiB".into(),
            });
        }
        let read = stream.read(&mut scratch).map_err(|error| RawError {
            status: 0,
            code: "read_error".into(),
            message: error.to_string(),
        })?;
        if read == 0 {
            return Err(RawError {
                status: 0,
                code: "connection_closed".into(),
                message: "connection closed before response headers".into(),
            });
        }
        buffer.extend_from_slice(&scratch[..read]);
    };
    let header_text = String::from_utf8(buffer[..header_end].to_vec()).map_err(|_| RawError {
        status: 0,
        code: "bad_response".into(),
        message: "response headers are not UTF-8".into(),
    })?;
    let mut lines = header_text.split("\r\n");
    let status_line = lines.next().unwrap_or("");
    let status = status_line
        .split_whitespace()
        .nth(1)
        .and_then(|value| value.parse::<u16>().ok())
        .ok_or_else(|| RawError {
            status: 0,
            code: "bad_response".into(),
            message: format!("malformed status line {status_line:?}"),
        })?;
    let mut content_length: Option<usize> = None;
    for line in lines {
        let Some((name, value)) = line.split_once(':') else {
            continue;
        };
        if name.trim().eq_ignore_ascii_case("content-length") {
            content_length = Some(value.trim().parse::<usize>().map_err(|_| RawError {
                status: 0,
                code: "bad_response".into(),
                message: "invalid Content-Length".into(),
            })?);
        }
        if name.trim().eq_ignore_ascii_case("transfer-encoding") {
            return Err(RawError {
                status: 0,
                code: "bad_response".into(),
                message: "chunked response encoding is not supported".into(),
            });
        }
    }
    let mut body = buffer[header_end + 4..].to_vec();
    match content_length {
        Some(expected) => {
            if expected > MAX_RESPONSE_BYTES {
                return Err(RawError {
                    status: 0,
                    code: "response_too_large".into(),
                    message: format!("response body {expected} exceeds limit"),
                });
            }
            while body.len() < expected {
                let read = stream.read(&mut scratch).map_err(|error| RawError {
                    status: 0,
                    code: "read_error".into(),
                    message: error.to_string(),
                })?;
                if read == 0 {
                    break;
                }
                body.extend_from_slice(&scratch[..read]);
                if body.len() > MAX_RESPONSE_BYTES {
                    return Err(RawError {
                        status: 0,
                        code: "response_too_large".into(),
                        message: "response body exceeds limit".into(),
                    });
                }
            }
            body.truncate(expected);
        }
        None => {
            loop {
                let read = stream.read(&mut scratch).map_err(|error| RawError {
                    status: 0,
                    code: "read_error".into(),
                    message: error.to_string(),
                })?;
                if read == 0 {
                    break;
                }
                body.extend_from_slice(&scratch[..read]);
                if body.len() > MAX_RESPONSE_BYTES {
                    return Err(RawError {
                        status: 0,
                        code: "response_too_large".into(),
                        message: "response body exceeds limit".into(),
                    });
                }
            }
        }
    }
    // The daemon signals errors by status plus a JSON ApiError body; encode the
    // status into the returned buffer via a marker-free side channel by
    // returning the body with a small prefix? Keep parsing in parse_json_body
    // by attaching status in a global-free way: return body and check status.
    // To carry status without intermediate struct, stash it as an 8-byte prefix.
    let mut framed = Vec::with_capacity(2 + body.len());
    framed.extend_from_slice(&status.to_be_bytes());
    framed.extend_from_slice(&body);
    Ok(framed)
}

fn parse_json_body(framed: &[u8]) -> std::result::Result<Value, RawError> {
    if framed.len() < 2 {
        return Err(RawError {
            status: 0,
            code: "bad_response".into(),
            message: "truncated response frame".into(),
        });
    }
    let status = u16::from_be_bytes([framed[0], framed[1]]);
    let body = &framed[2..];
    if (200..300).contains(&status) {
        if body.is_empty() {
            return Ok(Value::Null);
        }
        serde_json::from_slice(body).map_err(|error| RawError {
            status,
            code: "bad_json".into(),
            message: format!("controller response is not JSON: {error}"),
        })
    } else {
        let value: Value = serde_json::from_slice(body).unwrap_or(Value::Null);
        let code = value
            .get("code")
            .and_then(Value::as_str)
            .unwrap_or("http_error")
            .to_string();
        let message = value
            .get("message")
            .and_then(Value::as_str)
            .map(str::to_string)
            .unwrap_or_else(|| String::from_utf8_lossy(body).trim().to_string());
        Err(RawError {
            status,
            code,
            message,
        })
    }
}

fn extract_migration(response: Value) -> Result<Value> {
    match response {
        Value::Object(mut map) => match map.remove("migration") {
            Some(view @ Value::Object(_)) => Ok(view),
            _ => Err(TransferError::Protocol(
                "controller response lacks a migration object".into(),
            )),
        },
        _ => Err(TransferError::Protocol(
            "controller response is not a JSON object".into(),
        )),
    }
}

pub(crate) fn view_phase(view: &Value) -> Option<&str> {
    view.get("phase").and_then(Value::as_str)
}

fn verify_migration_identity(view: &Value, identity: &TransferIdentity) -> Result<()> {
    for (pointer, expected, name) in [
        ("/migration_id", identity.migration_id.as_str(), "migration_id"),
        ("/task_id", identity.task_id.as_str(), "task_id"),
        ("/execution_id", identity.execution_id.as_str(), "execution_id"),
        ("/image_digest", identity.image_digest.as_str(), "image_digest"),
    ] {
        if view.pointer(pointer).and_then(Value::as_str) != Some(expected) {
            return Err(TransferError::Protocol(format!(
                "migration {name} does not match expected {expected:?}"
            )));
        }
    }
    if view.pointer("/policy_version").and_then(Value::as_u64) != Some(identity.policy_version) {
        return Err(TransferError::Protocol(
            "migration policy_version does not match expected transfer settings".into(),
        ));
    }
    Ok(())
}

fn build_confirmation(
    view: &Value,
    identity: Option<&TransferIdentity>,
    expected_package_digest: Option<&str>,
    expected_stop_proof: Option<&str>,
) -> Result<TransferConfirmation> {
    let fail = |message: String| Err(TransferError::Protocol(message));
    let phase = view_phase(view)
        .ok_or_else(|| TransferError::Protocol("migration view lacks phase".into()))?
        .to_string();
    if phase != "resumed" {
        return fail(format!(
            "migration is in phase {phase:?}, expected resumed target confirmation"
        ));
    }
    let field = |pointer: &str| -> Result<&str> {
        view.pointer(pointer)
            .and_then(Value::as_str)
            .ok_or_else(|| TransferError::Protocol(format!("migration view lacks {pointer}")))
    };
    let migration_id = field("/migration_id")?.to_string();
    let task_id = field("/task_id")?.to_string();
    let execution_id = field("/execution_id")?.to_string();
    let manifest_digest = view
        .pointer("/manifest_digest")
        .and_then(Value::as_str)
        .ok_or_else(|| TransferError::Protocol("migration view lacks manifest_digest".into()))?
        .to_string();
    if !is_valid_sha256(&manifest_digest) {
        return fail(format!(
            "migration manifest_digest {manifest_digest:?} is not valid"
        ));
    }
    let state_version = view
        .pointer("/state_version")
        .and_then(Value::as_u64)
        .ok_or_else(|| TransferError::Protocol("migration view lacks state_version".into()))?;
    let owner_epoch = view
        .pointer("/owner_epoch")
        .and_then(Value::as_u64)
        .ok_or_else(|| TransferError::Protocol("migration view lacks owner_epoch".into()))?;
    let owner_kind = view
        .pointer("/owner/kind")
        .and_then(Value::as_str)
        .ok_or_else(|| TransferError::Protocol("migration view lacks owner.kind".into()))?
        .to_string();
    let owner_runner_id = view
        .pointer("/owner/runner_id")
        .and_then(Value::as_str)
        .ok_or_else(|| TransferError::Protocol("migration view lacks owner.runner_id".into()))?
        .to_string();
    let owner_attempt_id = view
        .pointer("/owner/attempt_id")
        .and_then(Value::as_str)
        .ok_or_else(|| TransferError::Protocol("migration view lacks owner.attempt_id".into()))?
        .to_string();
    let owner_object_epoch = view
        .pointer("/owner/execution_epoch")
        .and_then(Value::as_u64)
        .ok_or_else(|| TransferError::Protocol("migration view lacks owner.execution_epoch".into()))?;
    if owner_object_epoch != owner_epoch {
        return fail("migration owner_epoch disagrees with owner.execution_epoch".into());
    }
    let target_runner_id = field("/target_runner_id")?.to_string();
    let target_attempt_id = field("/target_attempt_id")?.to_string();
    let platform_instance_id = field("/platform_instance_id")?.to_string();

    let commit = view
        .pointer("/commit")
        .filter(|value| value.is_object())
        .ok_or_else(|| TransferError::Protocol("migration view lacks commit record".into()))?;
    let commit_old_epoch = commit
        .get("old_epoch")
        .and_then(Value::as_u64)
        .ok_or_else(|| TransferError::Protocol("commit lacks old_epoch".into()))?;
    let commit_new_epoch = commit
        .get("new_epoch")
        .and_then(Value::as_u64)
        .ok_or_else(|| TransferError::Protocol("commit lacks new_epoch".into()))?;
    let commit_committed_at = commit
        .get("committed_at_unix_ms")
        .and_then(Value::as_u64)
        .ok_or_else(|| TransferError::Protocol("commit lacks committed_at_unix_ms".into()))?;
    let credential_id = commit
        .get("credential_id")
        .and_then(Value::as_str)
        .ok_or_else(|| TransferError::Protocol("commit lacks credential_id".into()))?
        .to_string();
    let start_intent_id = commit
        .get("start_intent_id")
        .and_then(Value::as_str)
        .ok_or_else(|| TransferError::Protocol("commit lacks start_intent_id".into()))?
        .to_string();
    let commit_manifest_digest = commit
        .get("manifest_digest")
        .and_then(Value::as_str)
        .ok_or_else(|| TransferError::Protocol("commit lacks manifest_digest".into()))?;
    if commit_manifest_digest != manifest_digest {
        return fail("commit manifest_digest disagrees with migration manifest_digest".into());
    }
    if commit_new_epoch != owner_epoch || commit_new_epoch != commit_old_epoch.saturating_add(1) {
        return fail(format!(
            "commit epochs inconsistent: old {} new {} owner {}",
            commit_old_epoch, commit_new_epoch, owner_epoch
        ));
    }
    let new_owner = commit
        .get("new_owner")
        .filter(|value| value.is_object())
        .ok_or_else(|| TransferError::Protocol("commit lacks new_owner".into()))?;
    for (key, expected) in [
        ("kind", owner_kind.as_str()),
        ("runner_id", owner_runner_id.as_str()),
        ("attempt_id", owner_attempt_id.as_str()),
    ] {
        if new_owner.get(key).and_then(Value::as_str) != Some(expected) {
            return fail(format!(
                "commit.new_owner.{key} disagrees with migration owner"
            ));
        }
    }
    if new_owner.get("execution_epoch").and_then(Value::as_u64) != Some(owner_epoch) {
        return fail("commit.new_owner.execution_epoch disagrees with owner_epoch".into());
    }

    let start_intent = view
        .pointer("/start_intent")
        .filter(|value| value.is_object())
        .ok_or_else(|| TransferError::Protocol("migration view lacks start_intent".into()))?;
    let start_intent_field = |key: &str| -> Result<&str> {
        start_intent
            .get(key)
            .and_then(Value::as_str)
            .ok_or_else(|| TransferError::Protocol(format!("start_intent lacks {key}")))
    };
    let intent_id = start_intent_field("intent_id")?.to_string();
    let start_state = start_intent_field("start_state")?.to_string();
    if start_state != "confirmed" {
        return fail(format!(
            "start_intent state {start_state:?} is not confirmed; target has not reached Resumed"
        ));
    }
    let start_claimed_at = start_intent
        .get("claimed_at_unix_ms")
        .and_then(Value::as_u64)
        .filter(|value| *value > 0)
        .ok_or_else(|| {
            TransferError::Protocol("start_intent lacks positive claimed_at_unix_ms".into())
        })?;
    let start_confirmed_at = start_intent
        .get("confirmed_at_unix_ms")
        .and_then(Value::as_u64)
        .filter(|value| *value >= start_claimed_at)
        .ok_or_else(|| {
            TransferError::Protocol(
                "start_intent lacks confirmed_at_unix_ms at or after claimed_at".into(),
            )
        })?;
    if intent_id != start_intent_id {
        return fail(format!(
            "start_intent.intent_id {intent_id} != commit.start_intent_id {start_intent_id}"
        ));
    }
    let start_runner_id = start_intent_field("runner_id")?.to_string();
    let start_attempt_id = start_intent_field("attempt_id")?.to_string();
    let start_platform = start_intent_field("platform_instance_id")?.to_string();
    let start_epoch = start_intent
        .get("execution_epoch")
        .and_then(Value::as_u64)
        .ok_or_else(|| TransferError::Protocol("start_intent lacks execution_epoch".into()))?;
    if start_epoch != owner_epoch {
        return fail("start_intent.execution_epoch disagrees with committed owner epoch".into());
    }
    if start_runner_id != owner_runner_id
        || start_attempt_id != owner_attempt_id
        || start_platform != platform_instance_id
    {
        return fail("start_intent bindings disagree with migration owner/platform".into());
    }

    let source_release = view
        .pointer("/source_release")
        .filter(|value| value.is_object())
        .ok_or_else(|| TransferError::Protocol("migration view lacks source_release record".into()))?;
    let source_runner_id = source_release
        .get("source_runner_id")
        .and_then(Value::as_str)
        .ok_or_else(|| TransferError::Protocol("source_release lacks source_runner_id".into()))?
        .to_string();
    let source_epoch = source_release
        .get("source_epoch")
        .and_then(Value::as_u64)
        .ok_or_else(|| TransferError::Protocol("source_release lacks source_epoch".into()))?;
    let stop_proof_digest = source_release
        .get("stop_proof_digest")
        .and_then(Value::as_str)
        .ok_or_else(|| TransferError::Protocol("source_release lacks stop_proof_digest".into()))?
        .to_string();
    let release_manifest_digest = source_release
        .get("manifest_digest")
        .and_then(Value::as_str)
        .ok_or_else(|| TransferError::Protocol("source_release lacks manifest_digest".into()))?;
    if release_manifest_digest != manifest_digest {
        return fail("source_release manifest_digest disagrees with migration".into());
    }
    if source_epoch != commit_old_epoch {
        return fail("source_release source_epoch disagrees with commit.old_epoch".into());
    }
    if !is_valid_sha256(&stop_proof_digest) {
        return fail("source_release stop_proof_digest is not valid".into());
    }
    if expected_stop_proof.is_some_and(|expected| expected != stop_proof_digest) {
        return fail("source_release stop_proof_digest does not match the quiescence evidence".into());
    }
    if let Some(expected) = expected_package_digest {
        if manifest_digest != expected {
            return fail(format!(
                "migration manifest_digest {} does not match uploaded package digest {}",
                manifest_digest, expected
            ));
        }
    }

    if let Some(identity) = identity {
        if migration_id != identity.migration_id
            || task_id != identity.task_id
            || execution_id != identity.execution_id
            || owner_runner_id != identity.target_runner_id
            || owner_attempt_id != identity.target_attempt_id
            || platform_instance_id != identity.platform_instance_id
            || target_runner_id != identity.target_runner_id
            || target_attempt_id != identity.target_attempt_id
            || source_runner_id != identity.source_runner_id
            || source_epoch != identity.source_epoch
        {
            return fail(
                "confirmation bindings disagree with the requested transfer identity".into(),
            );
        }
    }

    Ok(TransferConfirmation {
        migration_id,
        task_id,
        execution_id,
        phase,
        state_version,
        manifest_digest: manifest_digest.clone(),
        package_digest: manifest_digest,
        owner_kind,
        owner_runner_id,
        owner_attempt_id,
        execution_epoch: owner_epoch,
        commit_old_epoch,
        commit_new_epoch,
        commit_committed_at_unix_ms: commit_committed_at,
        credential_id,
        start_intent_id: intent_id,
        start_state,
        start_claimed_at_unix_ms: start_claimed_at,
        start_confirmed_at_unix_ms: start_confirmed_at,
        start_runner_id,
        start_attempt_id,
        platform_instance_id,
        target_runner_id,
        target_attempt_id,
        source_runner_id,
        source_epoch,
        stop_proof_digest,
        migration_view: view.clone(),
    })
}

#[allow(dead_code)]
fn _now_reference() -> u64 {
    now_unix_ms()
}

#[cfg(test)]
mod confirmation_tests {
    use super::*;
    use serde_json::json;

    fn identity() -> TransferIdentity {
        TransferIdentity {
            task_id: "task-1".into(),
            execution_id: "execution-1".into(),
            migration_id: "migration-1".into(),
            source_runner_id: "runner-source-1".into(),
            source_attempt_id: "attempt-source-1".into(),
            source_epoch: 3,
            target_runner_id: "runner-target-1".into(),
            target_attempt_id: "attempt-target-1".into(),
            platform_instance_id: "instance-1".into(),
            image_digest: crate::sha256_bytes(b"image"),
            policy_version: 1,
        }
    }

    fn valid_view(identity: &TransferIdentity, package: &str, stop: &str) -> Value {
        json!({
            "migration_id": identity.migration_id,
            "task_id": identity.task_id,
            "execution_id": identity.execution_id,
            "phase": "resumed",
            "manifest_digest": package,
            "state_version": 9,
            "owner_epoch": 4,
            "owner": {
                "kind": "target",
                "runner_id": identity.target_runner_id,
                "attempt_id": identity.target_attempt_id,
                "execution_epoch": 4
            },
            "target_runner_id": identity.target_runner_id,
            "target_attempt_id": identity.target_attempt_id,
            "platform_instance_id": identity.platform_instance_id,
            "commit": {
                "old_epoch": identity.source_epoch,
                "new_epoch": 4,
                "committed_at_unix_ms": 100,
                "credential_id": "cred-1",
                "start_intent_id": "intent-1",
                "manifest_digest": package,
                "new_owner": {
                    "kind": "target",
                    "runner_id": identity.target_runner_id,
                    "attempt_id": identity.target_attempt_id,
                    "execution_epoch": 4
                }
            },
            "start_intent": {
                "intent_id": "intent-1",
                "runner_id": identity.target_runner_id,
                "attempt_id": identity.target_attempt_id,
                "platform_instance_id": identity.platform_instance_id,
                "execution_epoch": 4,
                "start_state": "confirmed",
                "claimed_at_unix_ms": 200,
                "confirmed_at_unix_ms": 300
            },
            "source_release": {
                "source_runner_id": identity.source_runner_id,
                "source_epoch": identity.source_epoch,
                "stop_proof_digest": stop,
                "manifest_digest": package
            }
        })
    }

    #[test]
    fn confirmation_requires_resumed_phase_confirmed_start_and_timestamps() {
        let identity = identity();
        let package = crate::sha256_bytes(b"package");
        let stop = crate::sha256_bytes(b"stop-proof");
        let view = valid_view(&identity, &package, &stop);
        let confirmation = build_confirmation(
            &view,
            Some(&identity),
            Some(&package),
            Some(&stop),
        )
        .unwrap();
        assert_eq!(confirmation.phase, "resumed");
        assert_eq!(confirmation.start_state, "confirmed");
        assert_eq!(confirmation.start_claimed_at_unix_ms, 200);
        assert_eq!(confirmation.start_confirmed_at_unix_ms, 300);
        assert_eq!(confirmation.execution_epoch, 4);
        assert_eq!(confirmation.start_runner_id, identity.target_runner_id);

        let assert_bad = |label: &str, mutated: Value| {
            let error = build_confirmation(
                &mutated,
                Some(&identity),
                Some(&package),
                Some(&stop),
            )
            .expect_err(label);
            assert!(
                matches!(error, TransferError::Protocol(_)),
                "{label}: unexpected error {error:?}"
            );
        };

        for phase in ["committed", "source_released", "ready", "quiescing", "resumed"] {
            let mut bad = view.clone();
            bad["phase"] = json!(phase);
            if phase == "resumed" {
                assert!(build_confirmation(&bad, Some(&identity), Some(&package), Some(&stop)).is_ok());
            } else {
                assert_bad(&format!("phase {phase}"), bad);
            }
        }
        for state in ["issued", "claimed_unknown", "canceled", "confirmed_extra"] {
            let mut bad = view.clone();
            bad["start_intent"]["start_state"] = json!(state);
            assert_bad(&format!("start_state {state}"), bad);
        }
        for claimed in [json!(0), json!(null), json!(-1_i64), json!("200")] {
            let mut bad = view.clone();
            bad["start_intent"]["claimed_at_unix_ms"] = claimed;
            assert_bad("invalid claimed_at_unix_ms", bad);
        }
        for confirmed in [json!(0), json!(null), json!(199), json!("300")] {
            let mut bad = view.clone();
            bad["start_intent"]["confirmed_at_unix_ms"] = confirmed;
            assert_bad("invalid confirmed_at_unix_ms", bad);
        }
        {
            let mut equal = view.clone();
            equal["start_intent"]["confirmed_at_unix_ms"] = json!(200);
            assert!(build_confirmation(&equal, Some(&identity), Some(&package), Some(&stop)).is_ok());
        }
        for pointer in [
            "/start_intent",
            "/commit",
            "/source_release",
            "/owner",
            "/commit/new_owner",
        ] {
            let mut bad = view.clone();
            *bad.pointer_mut(pointer).unwrap() = Value::Null;
            assert_bad(&format!("missing {pointer}"), bad);
        }

        let mut bad = view.clone();
        bad["start_intent"]["intent_id"] = json!("intent-other");
        assert_bad("start intent id mismatch", bad);
        let mut bad = view.clone();
        bad["start_intent"]["runner_id"] = json!("runner-other");
        assert_bad("start runner mismatch", bad);
        let mut bad = view.clone();
        bad["start_intent"]["attempt_id"] = json!("attempt-other");
        assert_bad("start attempt mismatch", bad);
        let mut bad = view.clone();
        bad["start_intent"]["platform_instance_id"] = json!("instance-other");
        assert_bad("start platform mismatch", bad);
        let mut bad = view.clone();
        bad["start_intent"]["execution_epoch"] = json!(5);
        assert_bad("start epoch mismatch", bad);

        let mut bad = view.clone();
        bad["commit"]["new_epoch"] = json!(5);
        assert_bad("commit new epoch mismatch", bad);
        let mut bad = view.clone();
        bad["commit"]["old_epoch"] = json!(2);
        assert_bad("commit old epoch mismatch", bad);
        let mut bad = view.clone();
        bad["commit"]["start_intent_id"] = json!("intent-other");
        assert_bad("commit start intent id mismatch", bad);
        let mut bad = view.clone();
        bad["commit"]["manifest_digest"] = json!(crate::sha256_bytes(b"other"));
        assert_bad("commit manifest mismatch", bad);
        let mut bad = view.clone();
        bad["commit"]["new_owner"]["attempt_id"] = json!("attempt-other");
        assert_bad("commit new owner mismatch", bad);
        let mut bad = view.clone();
        bad["commit"]["new_owner"]["execution_epoch"] = json!(3);
        assert_bad("commit new owner epoch mismatch", bad);

        let mut bad = view.clone();
        bad["source_release"]["stop_proof_digest"] = json!(crate::sha256_bytes(b"other"));
        assert_bad("stop proof mismatch", bad);
        let mut bad = view.clone();
        bad["source_release"]["source_epoch"] = json!(2);
        assert_bad("source epoch mismatch", bad);
        let mut bad = view.clone();
        bad["source_release"]["manifest_digest"] = json!(crate::sha256_bytes(b"other"));
        assert_bad("release manifest mismatch", bad);
        let mut bad = view.clone();
        bad["source_release"]["source_runner_id"] = json!("runner-other");
        assert_bad("source runner mismatch", bad);

        let mut bad = view.clone();
        bad["owner"]["runner_id"] = json!("runner-other");
        assert_bad("owner runner mismatch", bad);
        let mut bad = view.clone();
        bad["owner_epoch"] = json!(5);
        assert_bad("owner epoch mismatch", bad);

        let error = build_confirmation(
            &view,
            Some(&identity),
            Some(&crate::sha256_bytes(b"other")),
            Some(&stop),
        )
        .unwrap_err();
        assert!(error.to_string().contains("manifest_digest"), "{error}");
        let error = build_confirmation(
            &view,
            Some(&identity),
            Some(&package),
            Some(&crate::sha256_bytes(b"other")),
        )
        .unwrap_err();
        assert!(error.to_string().contains("stop_proof_digest"), "{error}");
    }
}
