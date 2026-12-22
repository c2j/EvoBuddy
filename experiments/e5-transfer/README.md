# E5 transfer productionization — one-click transfer + source quiescence orchestration

Scope delivered (docs/14 E5): EvoBuddy UI one-click entry, source quiescence
orchestration, E1 handoff packaging, Q4-style source fence (durable marker +
read-only handle), E2 Controller client/orchestrator, Controller receipt
confirmation, and the "no manual script steps" acceptance gate. Runner-side
execution is out of scope; EvoRemote was used read-only as the Controller
reference implementation.

## Code map

- `crates/eb-transfer/` — new workspace crate:
  - `evidence.rs`: quiescence evidence schema v1, fail-closed validation,
    disk re-hash, stop-proof digest, external-writer probe
    (Linux `/proc/<pid>/fd`+`fdinfo`, macOS `lsof`).
  - `fence.rs`: `FenceMarker` (`state=handoff_fenced`, epoch, stop-proof and
    package digests, marker digest), exclusive atomic marker persistence, and
    `ReadOnlySourceHandle` (`O_RDONLY|O_DIRECTORY|O_NOFOLLOW`, dev/ino pinned,
    kernel flag + object identity re-verification).
  - `events.rs` + `bundle.rs`: real transcript-to-event-segment conversion,
    E1 `write_package`/`verify_package` under a `capture_id` barrier, and the
    E2 handoff package schema/validator.
  - `client.rs`: E2 Controller HTTP client (Bearer auth, envelope requests,
    deterministic idempotency keys, >=64 KiB chunking, validate credential,
    source-release with stop proof, commit, GET reconciliation, confirmation).
  - `gate.rs`: `FlowPlan`/`FlowStep`/`assert_no_manual_steps`; canonical plan
    is trigger + 5 automatic stages; any `Manual` step fails with
    `ManualStepPresent`.
  - `orchestrator.rs`: journaled one-click flow
    `Quiesce -> Pack -> Fence -> Transfer -> ControllerConfirm`; private atomic
    writes, in-process + cross-process locks, disk evidence/archive/fence
    re-verification on resume, lost-reply reconciliation, needs_review fail
    closed.
- `crates/eb/src/transfer.rs` — host snapshot source (quiesce via router,
  supervisor, ACP agents and session flush; transcript/task/policy snapshot),
  env configuration, worker thread, status JSON, dialog/silent reporting.
- `crates/eb/src/sidebar.rs`, `workspace_ui.rs`, `shell.rs` — task menu entry
  `Transfer to Remote…` (`TaskAction::Transfer`) routed to
  `transfer::start`; exposed action closure used by the headless harness.
- `crates/eb/src/process_supervisor.rs` — `active()`, `quiesce_all()` with
  verified managed child/group stop evidence.
- `crates/eb/src/router.rs`, `agent.rs`, `kernel_bridge.rs`, `state.rs` —
  agent/router quiesce, in-flight turn guard, state flush with digest,
  kernel cursor/event flush/pending-host-request evidence.
- `crates/plugins/eb-plugin-acp-agent/src/process_tree.rs`, `lib.rs` —
  process-tree stop-and-verify evidence and `AcpAgent::quiesce()`.
- `crates/eb/src/selftest.rs` — headless harness: `EB_TRANSFER_TASK=<index>`
  triggers the same sidebar `run_task_action(TaskAction::Transfer, index)`
  after 200 ms; `EB_TRANSFER_CHILD_TREE=1` spawns a real managed child tree
  before triggering so quiescence stop evidence is exercised.
- `crates/eb-transfer/examples/manual_step_probe.rs` — counterexample probe.

## Real end-to-end run (final code, 2026-12-22)

Host: macOS (aarch64), `target/debug/evobuddy` built from this worktree.
Controller: actual EvoRemote `e2-controller` daemon in a Linux Docker container
(image built from read-only reference sources plus the wrapper in
`controller-image/`), listening on `127.0.0.1:18443`, authority data persisted
at `/data/authority.json`.

Run setup: source workspace under `/tmp/evobuddy-e5-e2e/workspace` with
`README.md`, `src/plan.md`, `notes/todo.txt`; seeded task state in
`state/tasks.json`/`workspaces.json` (copies in `results/source-*.json`).
The harness spawned a live managed child tree (`sleep 300` children), triggered
the one-click action, and the entire flow ran without manual script steps.

Result (see `results/status.json`, `results/transfer-report.json`,
`results/quiescence-evidence.json`, `results/fence-marker.json`,
`results/controller-migration-view.json`, `results/controller-audit.json`):

- Flow gate: `gate_passed=true`; plan = trigger + `quiesce`, `pack`, `fence`,
  `transfer`, `controller_confirm` (all `automatic`, zero manual steps).
- Quiescence evidence (`schema_version=1`):
  - `in_flight_turns=0`.
  - Flush: `state_saved=true`, state sha256
    `sha256:93b8daa1ac3bfd1a17c5c071c22521119c47ce7a9cbbb0c8c961ac20d92321c0`,
    `kernel_cursor=1`, `kernel_events_flushed=true`,
    `pending_host_requests=0`.
  - Managed process stop evidence: root/group pid `27476`, observed pids
    `[27476]`, `alive_pids=[]`, `verified_stopped=true`.
  - `acp_processes=[]`, `all_processes_stopped=true`.
  - External writer probe: macOS `lsof` checked, `active_writers=[]`.
- Capture/package:
  - `capture_id=cap_9d53d5aeb54845a2250d60d3fedb3af0`.
  - E1 manifest digest
    `sha256:6040c8364c66e5567a73f156dfd8d25e52718fe911ffdbb93f9bd9b62f74b395`.
  - E2 package digest/sha256
    `sha256:420cd209a909feabb26edd4e7464842fcbba938ceccc2fad28249788bdd978d9`
    (1668 bytes); archive sha256
    `sha256:18a85f40632ba22bb181ee4f42a8b28aff7d5452f04220a6ec991b35399ea472`
    (4391 bytes).
  - Stop proof digest
    `sha256:36aa94455c0ce5cf3a70898aab67ff6df79e26285df0e5d6258257305ba4ebbb`.
- Fence marker: `state=handoff_fenced`, `source_epoch=fenced_epoch=1`,
  `read_only_handle.access_mode=O_RDONLY`, `fd_flags=0`,
  `verified_read_only=true`, dev/ino `16777232/454418461`, marker digest
  `sha256:a7a202ff89d7d2d3cfabd3cf632c35cacd70a2536a3aa6a7dbfa62af4007a8fe`.
- Controller receipt (13 audit events):
  - Phase `committed`; owner `remote_runner`/`evoremote-target-runner`,
    attempt `evoremote-attempt-1`, `execution_epoch=2`; source owner
    `local_runner`/`evobuddy-source-desktop`, epoch 1.
  - Commit `old_epoch=1 -> new_epoch=2`, credential
    `cred_a3462a9e7cf43e4834d8ce3f0caeb462`.
  - Start intent `intent_3110d600519139d956648487af1e1fa1`,
    `start_state=issued`, runner `evoremote-target-runner`.
  - Audit shows Ready credential issued, source-release stop proof accepted,
    and execution right committed epoch 1 -> 2.

Reproduction assets: `controller-image/Dockerfile` and
`controller-image/e5-controller-daemon.rs` are the wrapper added in a temporary
copy of `<EvoRemote>/e2-controller` for the container image; `results/` holds
the exported run evidence and test/mutation logs. The controller is started
with `CONTROLLER_BIND=0.0.0.0:18443`, `CONTROLLER_DATA=/data/authority.json`,
`CONTROLLER_DEVICE_TOKEN`/`CONTROLLER_PAIRING_TOKEN` from the run environment,
and a host bind mount for `/data`.

## Counterexample probe (no manual script steps)

`cargo run -p eb-transfer --example manual_step_probe` emits
`results/manual-step-probe.json`:

- Canonical `FlowPlan::one_click_transfer()` -> `accepted=true`.
- Plan with step 3 replaced by
  `FlowStep::manual("evoremote-controller upload --manual")` -> `rejected=true`,
  `error.variant=ManualStepPresent`, `step_index=3`, verdict `pass`.
- The probe exits 1 if the manual plan is not rejected.

## Tests, Linux semantics and mutations

- Host: `cargo test --workspace` exit 0; log in `results/workspace-tests.txt`.
  Includes `eb-transfer` 12 flow + 9 primitive tests, `eb-plugin-acp-agent`
  53 tests, `evobuddy` 342 tests, `eb-handoff` 51 tests, and all other
  workspace crates; tests were only added, none removed.
- Linux container (aarch64 Debian bookworm, rustc 1.100.1):
  `cargo test -p eb-transfer -p eb-handoff` -> 51 + 12 + 9 passed
  (`results/linux-tests.txt`); `cargo test -p eb-plugin-acp-agent` -> 53
  passed (`results/linux-plugin-tests.txt`). The first Linux run exposed two
  platform issues that were fixed: Linux-only `OsString` formatting in
  `evidence.rs`, and baseline `eb-handoff` hardcoded x86_64 `O_NOFOLLOW` /
  `O_NONBLOCK` values (aarch64 symlinks were being followed). `open_flags()`
  now uses `libc::O_NONBLOCK | libc::O_NOFOLLOW`, preserving E1 semantics on
  all Unix targets. Mars blocked annotation in
  `experiments/e4-spike/deployment-checklist.md` §7 was left untouched; Linux
  semantics were verified via the container path.
- Mutations (temporarily reverted then restored byte-for-byte; logs in
  `results/mutation-*.txt`):
  1. Bypass `ManualStepPresent` rejection in `gate.rs` -> gate test failed
     (exit 101) and counterexample probe exited 1.
  2. Skip `alive_pids` / `verified_stopped` checks in
     `ProcessStopEvidence::validate` -> quiescence validation test failed
     (exit 101); valid-evidence flow test still passed.
  Restored files match the hashes recorded in each log.

## Public API / behavior disclosures for review

- New crate `eb-transfer` (workspace member): public modules
  `bundle`, `client`, `events`, `evidence`, `fence`, `gate`, `orchestrator`
  plus re-exports; public schema constants (`EVIDENCE_SCHEMA_VERSION`,
  `FENCE_SCHEMA_VERSION`, `JOURNAL_SCHEMA_VERSION`, etc.); `TransferError`
  with stable `code()` values; new `FlowPlan`/`FlowStep`/`GateError` gate API;
  `TransferOrchestrator`, `TransferSettings`, `QuiesceSource`, client and
  package APIs.
- `eb-plugin-acp-agent`: new `AcpAgent::quiesce() -> Result<Vec<ProcessStopReport>, String>`;
  `ProcessStopReport` and `ProcessTree` are publicly re-exported; new public
  `ProcessTree::{root_pid, group_id, stop_and_verify}` and Unix process-tree
  verification (Linux `/proc` zombie filtering).
- Host crate (`evobuddy`): new `TaskAction::Transfer` enum variant;
  `Agent::{begin_transfer, end_transfer, is_transfer_active, transfer_flush_evidence}`;
  `AgentRouter::quiesce_all` and free `quiesce_all()`;
  `ProcessSupervisor::{active, quiesce_all}`; `KernelBridge::{latest_cursor,
  buffered_event_count, pending_host_requests}`; `state::SaveEvidence` and
  `state::save_checked`; new `EB_TRANSFER_*` environment configuration and
  selftest harness variables.
- `eb-handoff`: no public signatures removed or changed; `open_flags()` now
  derives flags from `libc` instead of hardcoded architecture constants
  (fixes aarch64 Linux symlink refusal; contract behavior unchanged).
- Frozen boundary: `crates/eb-kernel` and its wire schema were not modified;
  E1 `capture_id` barrier contract semantics were not regressed; EvoRemote was
  not modified.

## Cleanup

The fixed paths used for the run were cleaned up and verified absent:
`docker rm -f evobuddy-e5-controller`, and removal of
`/tmp/evobuddy-e5-e2e`, `/tmp/evobuddy-e5-ctrl-build.MlHJb0`,
`/tmp/evobuddy-e5-ctrl-ctx-path`, plus the temporary build logs. The spawned
harness child pid `27476` was also verified gone.
