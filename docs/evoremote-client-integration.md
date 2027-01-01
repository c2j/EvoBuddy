# EvoRemote Controller Client Integration (M3-B2)

Integration of EvoBuddy with the EvoRemote Controller device-facing v1 API (EvoRemote PR#27):

- `GET /v1/observability` (read-only M3 observability snapshot, `schema_version = 1`)
- `GET /v1/tasks/{id}/approvals` (read-only pending approval queue, optional `?attempt_id=` filter)
- `POST /v1/tasks/{id}/approvals/batch-answer` (M2 batch approval answering, `MAX_BATCH_APPROVAL_ANSWERS = 64`)

## Implementation Handoff

- **Initial implementation (Z.AI glm-5.4)**: commit `b6fa925` adding `crates/eb-api/src/evoremote/{mod,http,json}.rs`, `crates/eb-api/tests/evoremote_client.rs`, and `crates/eb-api/src/lib.rs`, plus uncommitted host wiring in `crates/eb/src/remote.rs` and `crates/eb/src/main.rs` (stopped at Z.AI 5h quota during real-binary smoke testing).
- **Continuation & verification (antigravity gemini-helium)**: audited `b6fa925` and uncommitted host changes, ran real-binary smoke tests against a loopback mock, ran full workspace tests, fixed three issues found during verification (listed below), performed 4/4 `/tmp` mutation checks, wrote this document, and committed locally (no push/PR/merge).

## Boundaries

- Only `crates/eb-api/`, `crates/eb/`, and `docs/` were touched.
- `crates/eb-kernel`, `crates/eb-transfer`, and the EvoRemote repository were **not** modified.
- No new dependencies were added (`std` sockets + existing `serde`/`serde_json`/`zeroize`).

## Wiring

`crates/eb/src/main.rs` invokes `headless_remote()` before GTK initialization whenever the first argument is `remote`:

```text
evobuddy remote observability
evobuddy remote approvals --task <id> [--attempt <id>]
evobuddy remote batch-answer --task <id> --answers <file.json>
```

### Environment Variables

| Variable | Meaning |
| --- | --- |
| `EVOBUDDY_REMOTE_CONTROLLER_URL` | Required; `http://host[:port][/prefix]`, loopback or private by default |
| `EVOBUDDY_REMOTE_TOKEN` | Inline device bearer token (mutually exclusive with `_FILE`) |
| `EVOBUDDY_REMOTE_TOKEN_FILE` | Path to regular file holding token (≤ `MAX_BYTES + 2`; Unix mode must be owner-only, `mode & 0o077 == 0`) |
| `EVOBUDDY_REMOTE_LOOPBACK_ONLY` | `1` tightens policy to `HostPolicy::LoopbackOnly` (fail-closed: overrides `EVOBUDDY_REMOTE_ALLOW_PUBLIC_HOST` and rejects all public hosts) |
| `EVOBUDDY_REMOTE_ALLOW_PUBLIC_HOST` | Exact host name or IP literal permitted over plain HTTP (ignored when `EVOBUDDY_REMOTE_LOOPBACK_ONLY=1`) |
| `EVOBUDDY_REMOTE_TIMEOUT_MS` | Positive integer total timeout in milliseconds (default `30000`) |

### Exit Codes

| Exit | Meaning |
| --- | --- |
| `0` | Success (including empty queue and fully applied batch) |
| `1` | Controller unreachable, timed out, refused (401/403/404/429/5xx), or malformed/oversized response |
| `2` | Usage, configuration, host-policy, token-file, answers-file, or `batch_too_large` (>64) error; nothing sent |
| `3` | Partial batch application (`failed > 0`); full per-item JSON report printed on stdout |

## New Public API (`eb_api::evoremote`)

- **Constants**: `MAX_BATCH_APPROVAL_ANSWERS` (64), `OBSERVABILITY_SCHEMA_VERSION` (1), `MAX_WIRE_ID_BYTES` (128), `MAX_OPTION_ID_BYTES` (256), `DEFAULT_CONNECT_TIMEOUT` (5s), `DEFAULT_IO_TIMEOUT` (10s), `DEFAULT_TOTAL_TIMEOUT` (30s), `DEFAULT_MAX_RESPONSE_BYTES` (1 MiB), `HARD_MAX_RESPONSE_BYTES` (8 MiB).
- **Client & Config**: `ControllerClient`, `ClientConfig`, `HostPolicy`, `DeviceToken` (redacted `Debug`/`Display`, zeroized on drop), `is_valid_wire_id`.
- **Wire IDs & Models**: `ObservabilitySnapshot`, `ServiceStatus`, `TenantCounters`, `QuotaUsage`, `StorageQuota`, `Quotas`, `ObservabilityAlert`, `Severity`, `PendingApprovals`, `PendingApproval`, `ApprovalScope`, `ApprovalOption`, `BatchAnswerItem`, `BatchAnswerOutcome`, `BatchItemResult`, `ItemRejection`.
- **Errors**: `ClientError` (`Config`, `EndpointDenied`, `InvalidInput`, `BatchTooLarge`, `UnsupportedSchema`, `Transport`, `ResponseTooLarge`, `Protocol`, `Api`), `ApiError` (`RAW_CODE`, `envelope_is_valid`, `kind`), `ApiErrorKind` (`Unauthenticated`, `Forbidden`, `NotFound`, `RateLimited`, `Redirected`, `BatchTooLarge`, `Blocked`, `ClientError`, `ServerError`, `Other`), `TransportError`, `TransportKind` (`Resolve`, `Connect`, `TimedOut`, `Closed`, `Io`).
- **Outcome Semantics**: `ClientError::outcome_unknown()` distinguishes errors where nothing was sent or the Controller refused without mutating state from errors where the reply was lost/malformed/truncated or `authoritative_state_required == true` (e.g., 503 `service_blocked`).

## Issues Found & Fixed During Continuation

1. **`crates/eb-api/src/evoremote/json.rs`**: `Scanner::object_key` did not call `self.skip_ws()` before reading the key after a comma, rejecting RFC 8259 whitespace inside JSON objects (such as pretty-printed JSON or Python `json.dumps()` default output). Fixed by calling `self.skip_ws()` at the top of `object_key`, with regression test `evoremote::json::tests::accepts_rfc8259_whitespace_after_commas_in_objects`.
2. **`crates/eb-api/tests/evoremote_client.rs`**: Two negative test fixtures (`pending_approvals_distinguish_empty_filtered_missing_and_malformed` `"another task"` and `batch_answer_malformed_results_are_errors_with_an_unknown_outcome` `"repeated key"`) used `replacen` patterns that assumed `BTreeMap` key ordering from `serde_json::json!().to_string()`. Under `cargo test --workspace`, feature unification enabled `serde_json/preserve_order`, causing those fixtures to silently leave the JSON valid. Fixed to mutate `Value` directly and prepend `"total":2,` after `{`.
3. **`crates/eb/src/remote.rs`**: Removed a stray trailing quote in the `with_unknown_field` test fixture string (`"\"auto\":true\""` → `"\"auto\":true"`).
4. **`crates/eb/src/remote.rs` (`Scratch::new`)**: Replaced the `pid + nanos` directory name (which collided under parallel tests and triggered `remove_dir_all` on another test's live scratch directory) with a process-wide `AtomicU64` sequence counter combined with `pid + nanos`, exclusive creation via `DirBuilder::new().mode(0o700)` (plus `set_permissions(0o700)` on Unix), and a retry loop (up to 128 attempts) that generates a fresh name on `AlreadyExists` without ever deleting an existing directory. Audited `crates/eb-api/tests/evoremote_client.rs` and confirmed it performs no filesystem or temp-directory operations.

## PR#119 r1 Review Fixes

Addressed all findings from `/tmp/review-m3-b2-r1-verdict.md` (with regression tests, no new dependencies, no boundary changes):

1. **F1 (P2 blocking) — `decode_batch` count overflow** (`crates/eb-api/src/evoremote/mod.rs:923`): Replaced `wire.succeeded + wire.failed != wire.total` with `wire.succeeded.checked_add(wire.failed) != Some(wire.total)` so hostile counts return `ClientError::Protocol` with `outcome_unknown() == true` instead of panicking in debug builds or wrapping in release builds. Audited remaining arithmetic/indexing in `mod.rs` (only `answers.get(result.index)`-guarded `slots` access and `succeeded += 1` bounded by `answers.len() <= 64`). Added 4 regression cases to `batch_answer_malformed_results_are_errors_with_an_unknown_outcome` in `crates/eb-api/tests/evoremote_client.rs`.
2. **F2 (P3) — FIFO hang in `read_token_file` / `read_answers`** (`crates/eb/src/remote.rs`): Added `open_regular_file` helper used by both readers. It checks `std::fs::metadata(path)` (`is_file()`) before opening (following symlinks so a symlink to a regular file keeps working), opens with `libc::O_NONBLOCK` on Unix (already a `[target.'cfg(unix)'.dependencies]` dep), and re-checks post-open `file.metadata().is_file()` to close the TOCTOU window. Added regression tests for a `0600` FIFO (run in a thread with a 2 s timeout), directory rejection on `read_answers`, and symlink semantics (`0600` target accepted, `0644` target rejected, dangling rejected).
3. **F3 (P3) — `LoopbackOnly` vs `ALLOW_PUBLIC_HOST` precedence** (`crates/eb-api/src/evoremote/http.rs`, `crates/eb/src/remote.rs`): Tightened `policy_allows` to fail closed so `HostPolicy::LoopbackOnly` refuses all `Public` addresses even when allowlisted. Updated the unit test assertion in `http.rs` (`policy_admits_loopback_then_private_then_named_public_hosts`) and added an env-lookup regression in `remote.rs` verifying `EVOBUDDY_REMOTE_LOOPBACK_ONLY=1` + `EVOBUDDY_REMOTE_ALLOW_PUBLIC_HOST=8.8.8.8` is denied.
4. **F4 (nit) — non-canonical numeric hostnames** (`crates/eb-api/src/evoremote/http.rs`): Replaced the ASCII-digit-only pre-check in endpoint parsing with `is_numeric_label` so hex/octal/shorthand numeric forms (`0x7f.0.0.1`, `0X7F.0.0.1`, `0x7f000001`, `127.0.0x0.1`, `0177.0.0.1`, `127.0.1`, `2130706433`) are all rejected before DNS resolution as non-strict IPv4. Added regression cases to `base_url_rejects_what_could_smuggle_a_token_elsewhere`.

## Test Results

| Command | Result |
| --- | --- |
| `cargo test -p eb-api --lib evoremote::json` | 10 passed, 0 failed |
| `cargo test -p eb-api` | 266 lib passed, 19 `adversarial_paths` passed, 19 `evoremote_client` passed, 4 `real_fs_reading` passed |
| `cargo test -p evobuddy --bin evobuddy remote` | 11 passed, 0 failed |
| `cargo test --workspace --no-fail-fast` (initial run before fixture fix) | All crates passed except `eb-api --test evoremote_client` (17/19, 2 failures due to `serde_json/preserve_order` fixture issue above). `evobuddy`: 357 passed; `eb-handoff`: 51; `eb-kernel`: 53 lib + 10 acp + 5 audit_regression_69 + 46 kernel + 10 legacy_grant + 31 phase2 + 12 worktree; `eb-kernel-cli`: 5 lib + 15 cli + 11 operator; `eb-plugin-acp-agent`: 53; `eb-plugin-demo-agent`: 5; `eb-plugin-ext-loader`: 162 lib + 1 manifest_keys; `eb-transfer`: 4 lib + 18 flow + 9 primitives; all doc-tests 0 failed. |
| `cargo test -p evobuddy --bin evobuddy remote` (30 consecutive runs after `Scratch::new` fix) | 30/30 passed, 11 tests each, 0 failed |
| `cargo test -p eb-api` (after `Scratch::new` fix) | 266 lib + 19 `adversarial_paths` + 19 `evoremote_client` + 4 `real_fs_reading` passed, 0 failed |
| `cargo test --workspace --no-fail-fast` (after `Scratch::new` fix) | Exit 0, all crates and doc-tests passed (`evobuddy`: 357; `eb-api`: 266+19+19+4; `eb-handoff`: 51; `eb-kernel`: 53+10+5+46+10+31+12; `eb-kernel-cli`: 5+15+11; `eb-plugin-acp-agent`: 53; `eb-plugin-demo-agent`: 5; `eb-plugin-ext-loader`: 162+1; `eb-transfer`: 4+18+9) |
| `cargo test -p eb-api` (after PR#119 r1 fixes) | 266 lib + 19 `adversarial_paths` + 19 `evoremote_client` + 4 `real_fs_reading` passed, 0 failed |
| `cargo test -p evobuddy --bin evobuddy remote` (30 consecutive runs after PR#119 r1 fixes) | 30/30 passed, 11 tests each, 0 failed |
| `cargo test --workspace --no-fail-fast` (after PR#119 r1 fixes) | Exit 0, all crates and doc-tests passed (`evobuddy`: 357; `eb-api`: 266+19+19+4; `eb-handoff`: 51; `eb-kernel`: 53+10+5+46+10+31+12; `eb-kernel-cli`: 5+15+11; `eb-plugin-acp-agent`: 53; `eb-plugin-demo-agent`: 5; `eb-plugin-ext-loader`: 162+1; `eb-transfer`: 4+18+9) |

## Real-Binary Smoke Tests (`target/debug/evobuddy`)

Executed offline against a local Python `ThreadingHTTPServer` bound to `127.0.0.1:0` (18/18 passed):

| Case | Exit (exp) | Requests Sent | Notes |
| --- | --- | --- | --- |
| `observability 200 OK` | 0 (0) | 1 | Valid JSON, `tenant_id == "tenant-smoke"` |
| `observability 401 unauthenticated` | 1 (1) | 1 | Token absent from stdout/stderr |
| `observability 429 rate_limited` | 1 (1) | 1 | Structured `429 rate_limited` |
| `observability malformed JSON` | 1 (1) | 1 | `protocol_error` |
| `observability duplicate key JSON` | 1 (1) | 1 | `repeats the object key` |
| `observability timeout` (`200ms`) | 1 (1) | 1 | `TimedOut` |
| `observability connection refused` | 1 (1) | 0 | `Connect` |
| `observability public URL denied` | 2 (2) | 0 | `outside the loopback/private policy` |
| `approvals empty queue` | 0 (0) | 1 | `count == 0` |
| `approvals attempt filter` | 0 (0) | 1 | Wire path `/v1/tasks/task-1/approvals?attempt_id=attempt-2` |
| `approvals 404 task_not_found` | 1 (1) | 1 | Structured `404 task_not_found` |
| `batch-answer all ok` | 0 (0) | 1 | `succeeded == 1`, `failed == 0` |
| `batch-answer partial failure` | 3 (3) | 1 | `failed == 1`, rejection `approval_rejected` retained |
| `batch-answer 65 refused pre-wire` | 2 (2) | 0 | `batch_too_large` |
| `batch-answer 503 service_blocked` | 1 (1) | 1 | Prints `may have applied part of this batch` |
| `remote missing args usage` | 2 (2) | 0 | Usage printed |
| `token file chmod 600 OK` | 0 (0) | 1 | Valid snapshot |
| `token file chmod 644 denied` | 2 (2) | 0 | Refused requiring `chmod 600` |

## Mutation Verification (`/tmp/evobuddy-mut-verify`)

All 4 mutations were applied in an isolated `/tmp` copy (`CARGO_TARGET_DIR=/tmp/evobuddy-mut-target`), confirmed killed, and `/tmp` was removed. Source SHA-256 hashes in the repository remained unchanged.

| Mutation | Target | Result | Failed Test |
| --- | --- | --- | --- |
| M1: remove `Authorization: Bearer` header | `crates/eb-api/src/evoremote/http.rs` | KILLED (exit 101) | `observability_round_trips_against_a_loopback_mock` (`evoremote_client.rs:448`) |
| M2: `is_fully_succeeded()` always returns `true` | `crates/eb-api/src/evoremote/mod.rs` | KILLED (exit 101) | `evoremote::tests::batch_results_keep_every_rejection` (`mod.rs:2195`) |
| M3: disable `MAX_BATCH_APPROVAL_ANSWERS` (64) check | `crates/eb-api/src/evoremote/mod.rs` | KILLED (exit 101) | `batch_answer_refuses_oversized_batches_before_sending_anything` (`evoremote_client.rs:1124`) |
| M4: disable duplicate JSON key check | `crates/eb-api/src/evoremote/json.rs` | KILLED (exit 101) | `evoremote::json::tests::rejects_duplicate_keys_however_they_are_spelled` (`json.rs:472`) |

Verified post-mutation SHA-256:
- `0dc726933781b69bfb70dcb3c50022a5b6fb02a65b440907f246823aa87cedfc  crates/eb-api/src/evoremote/http.rs`
- `571e1f77eb5538f52f1b119358042493c61d4fe803f41e7579462740fc89c656  crates/eb-api/src/evoremote/mod.rs`
- `3cd2b0f07c142497e2d9db93232fe80464bd8c8f1dad3587225bbd7798818161  crates/eb-api/src/evoremote/json.rs`

## Honest Unverified Items

- **No live EvoRemote Controller / real Mars end-to-end run**: all transport, smoke, and integration tests ran against local loopback mocks only.
- **No GTK UI panels wired**: this task provides the host library (`eb_api::evoremote`) and the headless `evobuddy remote …` CLI entry point executed before GTK init; full GTK UI views for observability/batch-answer were not built.
- **Linux CI not yet run**: all verification above ran on macOS.
- **DNS resolution timeout**: `std::net::ToSocketAddrs` has no timeout API; IP literals bypass DNS entirely.
