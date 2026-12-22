# E5 transfer productionization — one-click transfer + source quiescence orchestration

Scope delivered (docs/14 E5): EvoBuddy UI one-click entry, source quiescence
orchestration, E1 handoff packaging, Q4-style source fence (durable marker +
read-only handle), E2 Controller client/orchestrator, Controller receipt
confirmation, and the "no manual script steps" acceptance gate. Runner-side
execution is out of scope; EvoRemote was used read-only as the Controller
reference implementation.

This revision resolves the 118-r1 review findings and the 118-r2 CI follow-up:
target `Resumed` acceptance, a held source-freeze window, concurrent test-harness
lifecycle stability, Linux external-writer fail-closed probing, symlink-safe
evidence loading, complete process-tree classification and documented
configuration dependencies. The follow-up CI fixes regenerate the compliance
manifest for `eb-transfer@0.7.42`, gate the `eb-handoff` `open_flags` import on
Unix for the Windows target, refine the Linux probe for non-root runners while
keeping exposed workspaces fail-closed, close the private-workspace foreign-UID
writable-handle fail-open with kernel read-lease validation, skip unreaped
zombie tasks, fix the Windows `evobuddy` E0282 type annotation, make the kernel
spawn/shutdown regression test deterministic under scheduler load, and refresh
mutation logs from the final head hashes.

## Review-finding fixes

- **P1-1 target `Resumed` acceptance (not just commit/start intent).** The
  orchestrator now performs target activation after commit:
  `POST /internal/runners/register` with the target pairing credential,
  then `POST /internal/runners/{id}/start/claim` and
  `POST /internal/runners/{id}/start/ack` with the returned runner
  credential and `confirmed_resumed=true`. Target registration is preflighted
  before source release/commit authority mutation; if it fails, authority is
  not moved. The authoritative confirmation GET must report `phase=resumed`,
  `start_state=confirmed`, a bound intent/attempt/runner/platform instance,
  and positive `claimed_at`/`confirmed_at` timestamps with
  `confirmed_at >= claimed_at`. Resumed validation of a persisted
  `Confirmed` journal entry enforces the same fields.
- **P1-2 held source-freeze window.** Quiescence is no longer an instantaneous
  snapshot. `QuiesceSource` gained `begin_held_freeze` / `verify_held_freeze` /
  `end_held_freeze`; evidence schema v3 records `freeze_window` (`held`,
  `new_turns_blocked`, `child_spawns_blocked`, `state_writes_blocked`,
  `workspace_tree_digest`, detail). The host enters the freeze before flush
  (`Agent::begin_transfer`), blocks new turns, scheduled dispatches, managed
  child spawns and normal state writes (privileged one-shot
  `save_transfer_flush` only), takes a streaming NFC-normalised workspace tree
  digest, and stays frozen until the worker outcome is delivered. The
  orchestrator calls the source `end_held_freeze` hook on every outcome; the
  host freeze itself is released by `Agent::end_transfer` when the UI receives
  the outcome. Immediately before source-release/commit the orchestrator
  rechecks the active freeze, marker, read-only handle, persisted evidence,
  package digests, workspace tree digest and external writers in the pre-commit
  critical section; any drift fails closed before authority moves. No local
  validation runs between the commit request and target activation/
  confirmation; a resumed attempt re-runs the pre-commit checks before
  confirming.
- **P2-1 default-concurrent test stability.** Root cause was the in-memory
  `MockController` test server, not the production client: its listener was
  nonblocking (macOS accepted sockets can inherit `O_NONBLOCK`) and connection
  handling was not isolated per connection, so partial/stalled connections
  could stall or drop concurrent requests. Each connection now gets its own
  thread with an explicit blocking socket and `TCP_NODELAY`, the accept loop
  tolerates transient errors, and `Drop` joins the listener and all
  connection threads. Regression:
  `mock_controller_serves_concurrent_clients_despite_stalled_connections`.
- **P2-2 Linux external-writer fail-closed (zombie + lease refinement).**
  The probe fails closed on unreadable `/proc` metadata instead of silently
  trusting it, with the following refinements:
  - Dead/zombie `/proc/<pid>` entries (`State:` first char `Z`/`X`/`x`) hold
    no file descriptors and are skipped before and during inspection (re-checked
    if an fd entry/read fails or disappears), so unreaped defunct processes in a
    non-root container no longer break quiescence.
  - A workspace is private only when some current-UID-owned directory on its
    canonical path has mode `& 0o077 == 0` (verified against the live
    filesystem; euid 0 never qualifies).
  - Readable `/proc/<pid>/fd` metadata is always inspected: a readable
    foreign-UID process holding a writable handle under the workspace is still
    reported in `active_writers` and is never exempted.
  - Unreadable `/proc` metadata on a private workspace (other-UID entries,
    including root-owned entries when running non-root, and same-UID or
    unidentifiable `PermissionDenied` entries) is not blindly exempted. It
    triggers a recursive kernel read-lease sweep of every regular file in the
    canonical workspace: open read-only with `O_NOFOLLOW|O_CLOEXEC`, acquire
    `F_SETLEASE`/`F_RDLCK`, then release with `F_UNLCK`. Linux refuses a read
    lease with `EAGAIN` while any process holds a writable open handle on the
    inode, so the sweep detects a pre-existing foreign-UID writable handle
    opened before the workspace became private, a same-UID non-dumpable writer,
    and writers hidden by unreadable `/proc`. Refusal or any open/lease/release
    error yields `checked=false` with an explicit fail-closed detail; success
    records the validated regular-file count.
  - Exposed workspaces (no private current-UID-owned path component) still fail
    closed on any unreadable entry; there is no exemption or lease fallback.
    Hard uncertainty also fails closed without lease fallback:
    non-PermissionDenied metadata errors, unreadable metadata for a handle
    already known to point into the workspace (`fdinfo`/flags), missing or bad
    fdinfo flags, and unsupported lease errors all yield `checked=false`.
  Quiescence and the pre-commit gate reject unsupported, unchecked or non-empty
  probes. Ten Linux-only tests cover unreadable fd directory,
  comm/fdlink/fdinfo, private vs exposed foreign-UID entries, filesystem
  privacy detection, same-UID `PermissionDenied` lease validation (clean,
  writable-handle blocked, clean after drop), zombie entry skipped even when
  the workspace is exposed, readable foreign-UID writable handle reported,
  private-workspace pre-existing writable handle blocked then clean, and a
  real non-dumpable helper caught through actual `/proc` lease validation.
  The manual container check in
  `results/linux-p2-2-foreign-writer-lease.txt` also shows `F_SETLEASE`
  returning errno 11 against a uid 65534 handle opened before `chmod 0700`.
- **P2-3 symlink-safe persistent evidence loading.** `secure_fs.rs` adds
  descriptor-anchored reads using `openat`/`O_NOFOLLOW` (parent directory and
  final component), `fstat` identity/size checks and content reads on the same
  pinned descriptor. `FenceStore::load`, `TransferJournal::load`,
  `load_evidence`, packed-artifact verification and
  `QuiescenceEvidence::validate_against_disk` all use it, closing
  check-then-read symlink/replacement windows; state and workspace reads are
  descriptor/path-identity checked too. Final or parent symlinks are refused
  fail-closed.
- **P2-4 process-tree enumeration.** `ProcessTree` tracks descendants through
  `/proc` (Linux) or `proc_listchildpids` (macOS) and classifies them as
  `in_group` or `escaped` (unknown group fails closed as escaped), with the
  root separate. `ProcessStopEvidence` requires `root_stopped`, observed
  `in_group_pids` and `escaped_pids` (disjoint, observed, neither root), empty
  `alive_pids` and `verified_stopped`. Host supervisor/router/plugin evidence
  carries all three classes; a live child tree in the real run reports root plus
  two in-group descendants. Linux liveness now parses `/proc/<pid>/stat` to
  ignore unreaped zombies (`Z`/`X`/`x`) and verify start time, covering
  containers whose PID 1 does not reap.
- **P3 environment boundary and transient GET retry.** See the dependency list
  below. `get_migration` retries once on a network/connection error (HTTP
  protocol/status errors are not retried), so one dropped GET reply does not
  abort a journaled run; regression test and mutation are included.
- **CI follow-up (PR #118 head, including 118-r2 findings).**
  - Linux non-root flow failures (13/18) reproduced under CI-like conditions
    (`uid=1000 gid=1000`, `umask 022`, world-traversable `TMPDIR=/tmp/ci-world`)
    with active foreign-UID, same-UID different-GID, same-UID non-dumpable and
    un-reaped zombie processes. Root causes were fail-closed on zombie/unreadable
    `/proc` metadata and a fail-open where the private-workspace exemption missed
    a pre-existing foreign-UID writable handle. Fixes are the zombie skip,
    readable foreign-handle reporting, kernel read-lease validation for private
    workspaces, and continued fail-closed behavior for exposed workspaces.
  - Windows smoke `E0282` at `reports.sort_by_key(|report| report.root_pid)` in
    `crates/eb/src/process_supervisor.rs` fixed with an explicit
    `Vec<eb_transfer::ProcessStopEvidence>` annotation; `cargo check -p evobuddy
    --target x86_64-pc-windows-gnu` exits 0 (see evidence below).
  - Linux smoke `eb-kernel` test
    `spawn_returning_after_shutdown_never_announces_a_running_worker` failed
    under scheduler delay with `bogus running transition: [(11, Registered,
    Running), (15, Running, CancelUnconfirmed)]`. It was a wall-clock test race
    (spawn could finish before `shutdown()` began), not a production kernel bug;
    the test now holds `spawn()` in flight with a Condvar `SpawnGate` until
    after `shutdown()` convergence while keeping the existing assertions.
  - Regenerated compliance manifest via
    `python3 packaging/generate_compliance.py`; `SBOM.json` and
    `THIRD_PARTY_NOTICES.md` are unchanged for the current head.

## Code map

- `crates/eb-transfer/` — new workspace crate:
  - `evidence.rs`: quiescence evidence schema v3, fail-closed validation,
    held-freeze window evidence, streaming workspace tree digest, disk
    re-hash, stop-proof digest, external-writer probe (Linux `/proc/<pid>/fd` +
    `fdinfo` fail-closed with zombie skip + private-workspace kernel
    read-lease validation, macOS `lsof`).
  - `secure_fs.rs`: descriptor-anchored symlink-refusing reads/stat/hashing.
  - `fence.rs`: `FenceMarker` (`state=handoff_fenced`, epoch, stop-proof and
    package digests, marker digest), exclusive atomic marker persistence, and
    `ReadOnlySourceHandle` (`O_RDONLY|O_DIRECTORY|O_NOFOLLOW`, dev/ino pinned,
    kernel flag + object identity re-verification).
  - `events.rs` + `bundle.rs`: real transcript-to-event-segment conversion,
    E1 `write_package`/`verify_package` under a `capture_id` barrier, and the
    E2 handoff package schema/validator.
  - `client.rs`: E2 Controller HTTP client (Bearer auth, envelope requests,
    deterministic idempotency keys, >=64 KiB chunking, validate credential,
    source-release with stop proof, commit, target runner register/claim/ack,
    GET reconciliation/retry, Resumed confirmation validation).
  - `gate.rs`: `FlowPlan`/`FlowStep`/`assert_no_manual_steps`; canonical plan
    is trigger + 5 automatic stages; any `Manual` step fails with
    `ManualStepPresent`.
  - `orchestrator.rs`: journaled one-click flow
    `Quiesce -> Pack -> Fence -> Transfer -> ControllerConfirm`; private atomic
    writes, in-process + cross-process locks, held-freeze pre-commit rechecks,
    disk evidence/archive/fence re-verification on resume, lost-reply
    reconciliation, target activation, needs_review fail closed.
- `crates/eb/src/transfer.rs` — host snapshot source (held freeze, quiesce via
  router, supervisor, ACP agents and session flush; transcript/task/policy
  snapshot), env configuration, worker thread, status JSON, dialog/silent
  reporting.
- `crates/eb/src/sidebar.rs`, `workspace_ui.rs`, `shell.rs` — task menu entry
  `Transfer to Remote…` (`TaskAction::Transfer`) routed to
  `transfer::start`; exposed action closure used by the headless harness.
- `crates/eb/src/process_supervisor.rs` — `active()`, `quiesce_all()` with
  verified managed process-tree evidence; spawn refusal while the held freeze
  is active.
- `crates/eb/src/router.rs`, `agent.rs`, `state.rs` — agent/router quiesce,
  in-flight turn guard, held transfer freeze (new-turn/spawn/state-write
  blocking and one-shot flush) with flush digest, kernel cursor/event
  flush/pending-host-request evidence.
- `crates/plugins/eb-plugin-acp-agent/src/process_tree.rs`, `lib.rs` —
  process-tree tracking/classification, stop-and-verify evidence and
  `AcpAgent::quiesce()`.
- `crates/eb/src/selftest.rs` — headless harness: `EB_TRANSFER_TASK=<index>`
  triggers the same sidebar `run_task_action(TaskAction::Transfer, index)`
  after 200 ms; `EB_TRANSFER_CHILD_TREE=1` spawns a real managed child tree
  before triggering so quiescence stop evidence is exercised.
- `crates/eb-transfer/examples/manual_step_probe.rs` — counterexample probe.

## Configuration and deployment boundary (P3)

The one-click entry reads deployment-specific target configuration from the
environment. There are intentionally **no built-in defaults** for the
Controller URL, target image digest or target pairing credential: these bind a
real deployment and must be supplied. Missing/empty values fail in the
`prepare` phase before any Controller authority mutation, and the transfer
guard is released.

Required:

- `EVOBUDDY_TRANSFER_CONTROLLER_URL` — Controller base URL (the client parses
  host/port/base path; no default).
- `EVOBUDDY_TRANSFER_IMAGE_DIGEST` — target image digest, valid `sha256:...`.
- `EVOBUDDY_TRANSFER_TARGET_PAIRING_TOKEN` — target pairing credential used
  to register the target runner and confirm `Resumed`; non-empty, no CR/LF.

Optional (defaults shown):

- `EVOBUDDY_TRANSFER_TOKEN` — device bearer token for external Controller
  routes. The client accepts absence for mock/unauthenticated deployments,
  but the bundled EvoRemote daemon requires the configured device token; there
  is no built-in production token.
- `EVOBUDDY_TRANSFER_WORK_DIR` — default `$HOME/.evobuddy/transfer`.
- `EVOBUDDY_TRANSFER_SOURCE_EPOCH` — default `1`.
- `EVOBUDDY_TRANSFER_POLICY_VERSION` — default `1`.
- `EVOBUDDY_TRANSFER_CONTROLLER_TIMEOUT_MS` — default `30000`.
- `EVOBUDDY_TRANSFER_TASK_ID`, `EVOBUDDY_TRANSFER_EXECUTION_ID`,
  `EVOBUDDY_TRANSFER_MIGRATION_ID` — derived stable wire IDs
  (`stable_wire_id`) from the task session/workspace seed.
- `EVOBUDDY_TRANSFER_SOURCE_PLATFORM` — default `<OS>-<ARCH>`.
- `EVOBUDDY_TRANSFER_AGENT_ID` — default `evobuddy-acp-agent`.
- `EVOBUDDY_TRANSFER_AGENT_VERSION` — default crate package version.
- `EVOBUDDY_TRANSFER_SOURCE_RUNNER_ID` — default `evobuddy-desktop`.
- `EVOBUDDY_TRANSFER_SOURCE_ATTEMPT_ID` — default `evobuddy-attempt-1`.
- `EVOBUDDY_TRANSFER_TARGET_RUNNER_ID` — default `evoremote-runner`.
- `EVOBUDDY_TRANSFER_TARGET_ATTEMPT_ID` — default `evoremote-attempt-1`.
- `EVOBUDDY_TRANSFER_PLATFORM_INSTANCE_ID` — default
  `evoremote-instance-1`.

Headless harness variables (testing only): `EB_SELFTEST`, `EB_STATE`,
`EB_TRANSFER_TASK`, `EB_TRANSFER_CHILD_TREE`, `EVOBUDDY_TRANSFER_STATUS`,
`EVOBUDDY_TRANSFER_SILENT`. The wrapper in `controller-image/` also has local
test defaults (`device-token-e5-transfer`, `pairing-token-e5-transfer`) which
are not production defaults.

Controller dependency boundary: the target Controller must implement the E2
migration/upload/validate/source-release/commit/confirmation contract **and**
the EvoRemote internal runner routes (`/internal/runners/register`,
`/internal/runners/{id}/start/claim`, `/internal/runners/{id}/start/ack`) with
the `Committed -> Resumed` transition and confirmed start-intent view. A
Controller without these routes is rejected during target registration
preflight before source release/commit.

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
the one-click action, and the entire flow ran without manual script steps to
target confirmation.

Result (see `results/status.json`, `results/transfer-report.json`,
`results/quiescence-evidence.json`, `results/fence-marker.json`,
`results/controller-migration-view.json`, `results/controller-audit.json`,
`results/controller-events.json`, `results/transfer-journal.json`):

- Flow gate: `gate_passed=true`; plan = trigger + `quiesce`, `pack`, `fence`,
  `transfer`, `controller_confirm` (all `automatic`, zero manual steps).
- Quiescence evidence (`schema_version=3`):
  - `in_flight_turns=0`.
  - Flush: `state_saved=true`, state sha256
    `sha256:5f219226a351877e2e621c25eb5b3e45c47ac0355ccc48a20b4075236d926960`,
    `kernel_cursor=1`, `kernel_events_flushed=true`,
    `pending_host_requests=0`.
  - Held freeze window: `held=true`, `new_turns_blocked=true`,
    `child_spawns_blocked=true`, `state_writes_blocked=true`, workspace tree
    digest
    `sha256:ec4eb93043e8020bd98bad09898a61e2381ea8114585a0f318319d71574ea6d6`,
    detail `host held freeze active: new turns, scheduled dispatches, managed
    child spawns and state writes are blocked; one-shot state flush completed`.
  - Managed process tree: root/group pid `83747`, observed pids
    `[83747, 83748, 83749]`, `root_stopped=true`, `in_group_pids=[83748,
    83749]`, `escaped_pids=[]`, `alive_pids=[]`, `verified_stopped=true`;
    spawned pids were verified absent after the run.
  - `acp_processes=[]`, `all_processes_stopped=true`.
  - External writer probe: macOS `lsof` checked, `active_writers=[]`.
- Capture/package:
  - `capture_id=cap_0f1d26121aff902ca60f9d3ffa1a2afd`.
  - E1 manifest digest
    `sha256:d6ab7143d8f5010b1b7ac5d954162dca34030e99866e319efde71ea38652d156`.
  - E2 package digest/sha256
    `sha256:edbd962e4e3e6b1b1eb6ecd8e367f63a349fdc05c29da91f0e5da03bac027b99`
    (1668 bytes); archive sha256
    `sha256:9b1128e70f1f12b79423ecadf79bbec1b13a6963289a97bcc2f709f9f49b46ab`
    (4226 bytes).
  - Stop proof digest
    `sha256:5ed4af9966728494a203ec2ac68a5f8d9a1a2dcbae1ee03775df30a2edf0b1e7`.
- Fence marker: `state=handoff_fenced`, `source_epoch=fenced_epoch=1`,
  `read_only_handle.access_mode=O_RDONLY`, `fd_flags=0`,
  `verified_read_only=true`, dev/ino `16777232/454570937`, marker digest
  `sha256:5783655ef0b0cf8296ee249fa8007cc7695574d380d6d94431a765dd0005272d`.
- Controller receipt and target confirmation (17 audit events, 5 events):
  - Target activation: runner `evoremote-target-runner` registered
    (`runner_registered`, audit seq 10), start intent claimed
    (`claim_start`, seq 15, `start_state=claimed_unknown`, claimed at
    `1797929018714`), acknowledged
    (`ack_start`, seq 16-17, claimed/confirmed at
    `1797929018714`/`1797929018718`, `start_state=confirmed`).
  - Final phase `resumed`, `state_version=8`, owner
    `remote_runner`/`evoremote-target-runner`, attempt `evoremote-attempt-1`,
    `execution_epoch=2`, credential
    `cred_6a1485a75e8dbf2df220c2b2af4aa2f6`, start intent
    `intent_882bb47c5f03013ee885442f9a5a5440`.
  - Commit `old_epoch=1 -> new_epoch=2` at `1797929018701`; source release
    stop proof accepted at `1797929018611`; migration view
    `start_intent.start_state=confirmed` with positive ordered timestamps.
  - Controller events: `migration_created`, `validated_ready`,
    `source_released`, `execution_committed`, `execution_resumed`.
- Local persisted confirmation/journal both record `phase=resumed`,
  `start_state=confirmed`, the claimed/confirmed timestamps and the bound
  target runner/attempt/platform instance; resume validation rejects a
  `Confirmed` journal missing any of them.

Reproduction assets: `controller-image/Dockerfile` and
`controller-image/e5-controller-daemon.rs` are the wrapper added in a temporary
copy of `<EvoRemote>/e2-controller` for the container image; `results/` holds
the exported run evidence and test/mutation logs. The controller is started
with `CONTROLLER_BIND=0.0.0.0:18443`, `CONTROLLER_DATA=/data/authority.json`,
`CONTROLLER_DEVICE_TOKEN`/`CONTROLLER_PAIRING_TOKEN`/`CONTROLLER_TENANT`
matching the host environment, and a host bind mount for `/data`.

## Counterexample probe (no manual script steps)

`cargo run -p eb-transfer --example manual_step_probe` emits
`results/manual-step-probe.json`:

- Canonical `FlowPlan::one_click_transfer()` -> `accepted=true`.
- Plan with step 3 replaced by
  `FlowStep::manual("evoremote-controller upload --manual")` -> `rejected=true`,
  `error.variant=ManualStepPresent`, `step_index=3`, verdict `pass`.
- The probe exits 1 if the manual plan is not rejected.

## Tests, Linux semantics and mutations

- Host final-head workspace tests: `cargo test --workspace` on macOS (aarch64)
  exit 0, 38 test binaries, 1103 passed / 0 failed
  (`results/workspace-tests-final.txt`). Counts include `eb-transfer` 4 lib
  tests (macOS; 14 on Linux, including 10 Linux-only probe tests), 18 flow + 9
  primitive tests, `eb-plugin-acp-agent` 53 tests (54 on Linux), `evobuddy`
  346 tests, `eb-handoff` 51 tests, `eb-kernel` lib 53 plus integration suites
  46/10/5/31/12, and all other workspace crates; tests were only added, none
  removed. Earlier concurrent-round logs (`results/workspace-tests.txt`,
  `results/workspace-tests-concurrent-rounds.txt`,
  `results/workspace-tests-ci-fixes.txt`) are from the preceding 118-r1 head.
- Linux container (aarch64 Debian bookworm, rustc 1.100.1, final head): run as
  non-root `uid=1000 gid=1000`, `umask 022`, `TMPDIR=/tmp/ci-world` under a
  world-traversable path with live foreign-UID (65534), same-UID different-GID
  (1000:65534), same-UID non-dumpable and unreaped zombie processes present:
  - `cargo test -p eb-handoff -p eb-transfer` exit 0: 51 `eb-handoff` + 14
    `eb-transfer` lib + 18 flow + 9 primitives passed
    (`results/linux-tests-ci-sim.txt`).
  - Five default-concurrent `cargo test -p eb-transfer --test flow` rounds each
    passed 18/18 (`results/linux-flow-rounds-ci-sim.txt`).
  - `cargo test -p eb-kernel --test kernel` passed 46/46, and the
    spawn/shutdown regression passed 10/10 repeated runs
    (`results/linux-kernel-ci-sim.txt`).
  - `cargo test -p eb-plugin-acp-agent` passed 54/54
    (`results/linux-plugin-tests-ci-sim.txt`).
  - Manual kernel read-lease check: uid 65534 writer holding an `r+` handle
    opened while workspace was 0755, then workspace tightened to 0700; uid 1000
    `F_SETLEASE`/`F_RDLCK` refused with errno 11 (`EAGAIN`), and succeeded after
    the writer exited (`results/linux-p2-2-foreign-writer-lease.txt`).
- Windows target check (final head): `DOCS_RS=1
  WINDRES=/tmp/eb-win-tools/windres AR=/tmp/eb-win-tools/ar cargo check -p
  evobuddy --target x86_64-pc-windows-gnu` exit 0
  (`results/windows-check-evobuddy.txt`). `DOCS_RS=1` lets gtk-rs sys crates
  skip native pkg-config probes, and temporary `WINDRES`/`AR` stub scripts
  (windres creates an empty output file; ar touches the requested archive)
  stand in for absent MSYS2/GTK cross tools because `cargo check` type-checks
  without linking. This covers the `evobuddy` Windows cfg path where E0282
  occurred; the earlier `results/windows-check-libs.txt` was library-only, and
  the final Linux logs cover the remaining crates.
- Platform issues fixed in this work: Linux-only `OsString` formatting in
  `evidence.rs`; baseline `eb-handoff` hardcoded x86_64
  `O_NOFOLLOW`/`O_NONBLOCK` flags (now `libc` flags); Linux `alive_same` zombie
  handling for containers whose PID 1 does not reap; Windows cfg gate for the
  Unix `open_flags` import; explicit Windows `Vec` type at
  `process_supervisor.rs`; deterministic `SpawnGate` for the kernel
  spawn-after-shutdown test.
- Mutations (temporarily reverted then restored byte-for-byte; each log records
  the tested file's `before_sha256`, `mutated_sha256`, restored
  `after_sha256` and `verdict=RED_EXPECTED_PASS`; all final P2-2 and
  stop-evidence logs record the current `crates/eb-transfer/src/evidence.rs`
  hash `ebac54e34ab548b8f95af0820b90b28aea3d2e42cf0f0b52eb527456f7c50a68`):
  - P1-1 confirmation phase guard removed -> client lib test failed.
  - P1-1 journal `Confirmed` phase/start-state/timestamp validation removed ->
    flow test `orchestrator_confirmed_journal_requires_resumed_target_evidence`
    failed.
  - P1-2 pre-commit held-freeze/disk rechecks dropped -> both
    `orchestrator_precommit_recheck*` flow tests failed.
  - P1-2 host freeze unlock guard removed -> host
    `transfer_freeze_blocks_ui_state_mutations_and_allows_exactly_one_flush`
    failed.
  - P2-1 MockController connection handling serialized -> concurrent
    stalled-connection test failed.
  - P2-2 Linux probe reports `checked=true` on unreadable entries -> 3
    fail-closed tests failed (`results/mutation-p2-2-linux-fail-closed.txt`).
  - P2-2 private-workspace check removed -> non-root flow suite reproduced
    5 passed / 13 failed, showing exposed workspaces stay fail-closed
    (`results/mutation-p2-2-linux-nonroot.txt`).
  - P2-2 kernel read-lease validation bypassed -> 3 probe tests failed
    (non-dumpable external writer, same-UID permission-denied lease validation,
    private-workspace pre-existing writable handle)
    (`results/mutation-p2-2-ci-lease.txt`).
  - P2-2 zombie/dead proc skip disabled -> zombie unreadable-fd test failed
    (`results/mutation-p2-2-ci-zombie-skip.txt`).
  - P2-3 `O_NOFOLLOW`/`AT_SYMLINK_NOFOLLOW` removed -> secure_fs lib test and
    flow tamper-probe symlink test failed.
  - P2-4 descendant classification skipped -> plugin process-tree quiesce test
    failed; Linux zombie filter removed -> Linux zombie test failed.
  - P3 `get_migration` network retry removed -> dropped-GET flow test failed.
  - Gate mutation remains valid at the current `gate.rs` hash
    (`results/mutation-1-gate.txt`), and the stop-evidence mutation is refreshed
    from the final head (`results/mutation-2-stop-evidence.txt`: primitive
    validation test fails, flow stays green on valid evidence).

## Public API / behavior disclosures for review

- New crate `eb-transfer` (workspace member): public modules `bundle`,
  `client`, `events`, `evidence`, `fence`, `gate`, `orchestrator` plus
  re-exports; schema constants (`EVIDENCE_SCHEMA_VERSION=3`,
  `FENCE_SCHEMA_VERSION`, `JOURNAL_SCHEMA_VERSION`); `TransferError` with
  stable `code()` values; `FlowPlan`/`FlowStep`/`GateError`;
  `TransferOrchestrator`, `TransferSettings`, `QuiesceSource`, client and
  package APIs.
- New/changed public API in this revision: `FreezeWindowEvidence`,
  `workspace_tree_digest`, `QuiescenceEvidence::freeze_window`; evidence schema
  bumped to v3 and old schema versions are rejected; `ProcessStopEvidence`
  gained `root_stopped`, `in_group_pids`, `escaped_pids` with stricter
  validation; `QuiesceSource` gained the held-freeze methods;
  `ControllerConfig::with_target_pairing_token`; `RunnerRegistration`,
  `StartClaimOutcome`, `StartAckOutcome`;
  `ControllerClient::{register_runner, claim_start, ack_start,
  activate_target}`; `TransferConfirmation` gained `start_state`,
  `start_claimed_at_unix_ms`, `start_confirmed_at_unix_ms`, `start_runner_id`,
  `start_attempt_id`, `platform_instance_id`; `get_migration` retries once on
  a network error; new private `secure_fs` module backs all persistent
  evidence/package/fence/state loaders with `O_NOFOLLOW` descriptor reads;
  new dependency `unicode-normalization = "0.1"` for NFC workspace digests.
- `eb-plugin-acp-agent`: new public `AcpAgent::quiesce() -> Result<Vec<ProcessStopReport>, String>`;
  `ProcessStopReport` gained `root_stopped`, `in_group_pids`, `escaped_pids`;
  `ProcessTree` is publicly re-exported with `prepare_command`, `attach`,
  `send_term`, `send_kill`, `terminate`, `detach`, `root_pid`, `group_id`,
  `stop_and_verify`; process-tree classification and Linux zombie/start-time
  liveness behavior.
- Host crate (`evobuddy`): new `TaskAction::Transfer` enum variant;
  `Agent::{begin_transfer, end_transfer, is_transfer_active,
  transfer_flush_evidence}`; `AgentRouter::quiesce_all` and free
  `quiesce_all()`; `ProcessSupervisor::{active, quiesce_all}`;
  `KernelBridge::{latest_cursor, buffered_event_count,
  pending_host_requests}`; `state::SaveEvidence` and `state::save_checked`;
  crate-internal held-freeze guards (`begin_transfer_freeze`,
  `begin_transfer_freeze_paths`, `end_transfer_freeze`,
  `transfer_freeze_active`, `with_unfrozen`, `save_transfer_flush`) and
  supervisor spawn refusal while frozen; new `EB_TRANSFER_*`/`EVOBUDDY_TRANSFER_*`
  environment configuration and selftest harness variables.
- `eb-handoff`: no public signatures removed or changed; `open_flags()` now
  derives flags from `libc` instead of hardcoded architecture constants
  (fixes aarch64 Linux symlink refusal; contract behavior unchanged). The
  `archive.rs` `open_flags` import is `#[cfg(unix)]`, matching the function's
  Unix-only definition; no Unix behavior changes.
- `eb-transfer` Linux probe behavior (refinement, disclosed): dead/zombie
  tasks (`State` `Z`/`X`/`x`) are skipped; readable `/proc` writable handles
  (including foreign UID) are reported; unreadable `/proc` metadata on an
  exposed workspace always fails closed; on a private workspace
  (current-UID-owned path component with no group/other permission), unreadable
  proc metadata triggers kernel read-lease validation of every regular
  workspace file, which fails closed (`checked=false`) while any writable open
  handle exists, including pre-existing foreign-UID handles and unreadable
  same-UID/non-dumpable processes. Lease open/acquire/release errors fail
  closed.
- Windows/E0282 fix: `crates/eb/src/process_supervisor.rs` now annotates the
  `reports` vector explicitly as `Vec<eb_transfer::ProcessStopEvidence>`; no
  behavior change, verified by the Windows target check of `evobuddy`.
- Frozen boundary (disclosed per AGENTS #20): production `crates/eb-kernel/src`
  and its wire schema were not modified. The frozen **test** file
  `crates/eb-kernel/tests/kernel.rs` was modified: replaced wall-clock
  `SlowSpawnHoldFactory` with Condvar `SpawnGate`/`GatedSpawnHoldFactory` and
  held `spawn()` until after `shutdown()` convergence in
  `spawn_returning_after_shutdown_never_announces_a_running_worker`. All
  existing assertions remain; the change removes a scheduler-load timing race
  that let spawn finish first and take the valid Running path. E1 `capture_id`
  barrier contract semantics were not regressed; EvoRemote was not modified.

## Cleanup

After the final logs were captured, the CI-simulation container
`eb-e5-ci-sim` (including its zombie, foreign-UID, different-GID and
non-dumpable test processes) was removed with `docker rm -f eb-e5-ci-sim` and
verified absent from `docker ps -a`; earlier containers
`evobuddy-e5-controller`, `eb-e5-linux-tests` and `eb-e5-linux-nonroot` are
also absent. Host scratch files were removed: `/tmp/eb-win-tools`,
`/tmp/run_eb_mutations.py`, `/tmp/update_readme.py`,
`/tmp/p2_2_foreign_lease.py`, `/tmp/final-*.log`, `/tmp/sim-flow-*.log`,
`/tmp/sim-*-fixed.log`, `/tmp/eb-p2-2-foreign-lease-*`,
`/tmp/macos-workspace-tests.log`, `/tmp/evobuddy-windows-check.log`,
`/tmp/ci-51024667472.log`, `/tmp/adv3-root-path` and `/tmp/compliance.log`.
Prior run fixed paths (`/tmp/evobuddy-e5-e2e`,
`/tmp/evobuddy-e5-ctrl-build.EGpihc`, `/tmp/evobuddy-e5-ctrl-ctx-path`) and
spawned harness child pids (`83747`, `83748`, `83749`) remain absent. Evidence
logs under `experiments/e5-transfer/results/` are retained.
