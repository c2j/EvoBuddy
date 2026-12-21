# Handoff Package v1 + Barrier Interface Contract

Machine-readable companion: [`handoff-package-v1-barrier.json`](./handoff-package-v1-barrier.json) (same directory).
Producer/validator implementation: `crates/eb-handoff`.

Anchors: EvoRemote `docs/14-production-plan.md` rev 3.2 @ `fb392f5` §2 gap 4 / §6 (E2 execution rights); EvoRemote `docs/01-architecture.md` §5.2/§5.3; EvoPlugin-Spec PR#9 §6.7 and PR#10 registry; EvoBuddy #62 `eb-handoff` security baseline.

## 1. `capture_id` correlation identifier

- Definition: `cap_` + 32 lowercase hex characters = 128 random bits, issued once per barrier by the **barrier orchestrator**. Regex: `^cap_[0-9a-f]{32}$`.
- Generation (`generate_capture_id` / `BarrierSession::begin`): `getrandom::fill` 16 bytes, lowercase hex.
- Lifetime: exactly one barrier; never reused, never invented by the packer or category producers.
- Ownership: the orchestrator owns capture order. `BarrierSession` is a state machine with fixed order:
  1. `events` (`capture_seq = 0`, required)
  2. `provider_state` (`capture_seq = 1`, required)
  3. `workspace` (`capture_seq = 2`, required)
- Only `BarrierSession::seal()` produces a `SealedBarrier`; `write_package` accepts only `SealedBarrier`. A packer therefore cannot attach a fresh label to stale data ("不得对旧数据补标签放行").
- Every category capture — including an empty event segment — is bound to the same `capture_id`. An explicitly empty segment (`explicit_empty=true`, `coverage.from == coverage.to`, `events=[]`) still consumes the events stage and is sealed into the same barrier record; it is not a "no barrier" shortcut.

## 2. Barrier record and validation

`PackageManifest.barrier` (`BarrierRecord`) fields:

| Field | Meaning |
|---|---|
| `capture_id` | Barrier correlation identifier; must equal every binding's `capture_id` |
| `events.capture_seq` / `content_sha256` / `coverage {from,to}` | Event segment identity, digest, closed interval `[from, to)` |
| `provider_state.capture_seq` / `content_sha256` / `event_cursor` | Provider state digest and covered event cursor |
| `workspace.capture_seq` / `content_sha256` | Workspace snapshot digest (from embedded `HandoffManifest.files` + `deleted_paths`) |

`content_sha256` per category is the family digest `category_digest(category, files, deleted_paths)`:

```text
sha256( canonical_json { "category": "<name>",
                         "files": [ {path, size, sha256, executable} ... sorted ],
                         "deleted_paths": [ ... sorted ] } )
```

Paths are NFC-normalized before hashing/sorting. Workspace uses `handoff.files` (`workspace/<and path>` in archive) and `handoff.deleted_paths`; every other category uses its `CategoryRecord.files`. Both sides (writer and import verifier) recompute this digest and reject any mismatch.

Import/session invariants (violation ⇒ reject; no executable recovery state may be admitted merely because individual category hashes pass):

1. `capture_id` format valid and identical in record + all three bindings.
2. `capture_seq` fixed to Events=0, ProviderState=1, Workspace=2.
3. Three barrier hashes equal the recomputed category digests.
4. Event coverage closed and non-gapping: `from <= to`, event `seq` contiguous covering `[from,to)` exactly; `explicit_empty=false` with zero events is rejected; `explicit_empty=true` requires `from==to` and zero events.
5. `provider_state.event_cursor == events.coverage.to`, and `provider_state/meta.json` `provider_event_cursor` equals the same cursor. `<` ⇒ `ProviderStateStale`, `>` ⇒ `ProviderStateAhead`.
6. During capture, `capture_provider_state` enforces the same strict equality; a stale provider slice returns `ProviderStateStale` and the session remains at the provider stage (the orchestrator waits for provider persistence and retries under the same `capture_id`).
7. Workspace capture snapshots object identities (`dev/ino/size/nlink/mtime`) after hashing. `write_package` reopens each workspace file with `O_NOFOLLOW`, requires the captured identity, streams bytes, re-verifies size/hash and post-read identity; any change aborts and deletes the temp archive (`SourceChanged` / `WorkspaceChanged`).

### Misalignment probe (required semantics)

Adversarial probe requiring the issue to be caught even when **same `capture_id` + all three hashes are correct** but provider data is stale/misaligned:

- Source-side: provider export is delayed so `provider_event_cursor < events.coverage.to`; `capture_provider_state` must reject (`ProviderStateStale`) and no sealed barrier / package may be produced.
- Package-side: a crafted/tampered manifest with valid recomputed category digests and barrier hashes, equal `capture_id`s, but `provider_state.event_cursor < events.coverage.to` (or matching provider meta cursor stale) must be rejected by `PackageManifest::validate` / `verify_package`.
- Analogous probes with valid hashes: event seq gap/coverage mismatch (`EventSequenceMismatch`/`BarrierCoverageMismatch`), mismatched/missing `capture_id` (`BarrierCaptureIdMismatch`/`InvalidCaptureId`), swapped `capture_seq` (`BarrierCaptureOrder`), missing explicit-empty declaration (`MissingExplicitEmptyDeclaration`).

## 3. Category table (v1, aligned with EvoRemote PR#10 / docs/14 gap 4)

| Category | Disposition | Authority source | Missing behavior |
|---|---|---|---|
| `task_state` | required | Desktop task-state whitelist export (gap 1 quiescence orchestrator): goal, constraints, plan, current stage, completed/remaining work, recent user instruction | reject import |
| `provider_state` | required | `docs/11` provider adapter `session_portability` slice + meta (`provider_event_cursor`, `provider_revision`) | reject import |
| `workspace` | required | Gap 1 consistency snapshot after quiescence: tracked/selected untracked/uncommitted files, deleted records, perms/link rules in embedded `HandoffManifest` | reject import |
| `policy` | required | Desktop per-task policy (tool class allowlist, path prefixes, resource limits, network egress boundary, re-approval scopes); Controller validates digest | reject import |
| `secret_refs` | optional | Source packer emits references only (`{name, provider}`); server resolves/injects values | no injected creds; task may enter WaitingApproval/Blocked |
| `artifacts` | optional | `docs/11` artifact manifest (`logical_path`, `size`, `sha256`, `source`) | empty artifacts legal |
| `events` | required | Source event stream export under barrier; recoverable content snapshot + cursor; includes `tool_call` events | reject unless explicit empty segment declaration |
| `process_handles` | rejected | not portable (PID/process handles) | presence rejects import |
| `approval_responder` | rejected | not portable | presence rejects import |
| `open_socket` | rejected | not portable | presence rejects import |
| `home` | rejected | not portable (HOME state) | presence rejects import |

Unknown category names fail deserialization (closed enum / `deny_unknown_fields`).

### Events replace the tool ledger

Each `tool_call` event carries `tool_call_id`, `tool_class`, `exit_status`, `effect_confirmed`, `retry_allowed`. `effect_confirmed=false` emits `ReviewNotice::EffectUnconfirmed` ⇒ receiver marks `NeedsReview`; `retry_allowed=false` emits `ReviewNotice::RetryDisallowed` and is never auto-replayed. Non-`tool_call` events must not carry these fields.

## 4. Archive format (v1)

Producer: `write_package(dest, PackageIdentity, &SealedBarrier, &PackageInputs, ValidationLimits)`; consumers: `verify_package(reader, limits)` (no disk writes) and `unpack_package(reader, staging, limits)`.

Deterministic uncompressed single file (format version 1):

| Offset | Size | Content |
|---|---|---|
| 0 | 8 | ASCII magic `EBHOFF01` |
| 8 | 4 | `u32` BE format version (`1`) |
| 12 | 8 | `u64` BE manifest JSON byte length (bounded by 64 MiB) |
| 20 | N | `PackageManifest` canonical JSON, UTF-8 |
| 20+N | — | raw payload bytes for each archive entry in ascending archive-path byte order |

- Workspace file archive path: `workspace/<logical path>`. Category metadata paths: fixed (`task_state/task.json`, `provider_state/meta.json`, `provider_state/checkpoint.bin`, `policy/policy.json`, `events/segment.json`, optional `secret_refs/secret_refs.json`, `artifacts/artifacts.json`).
- `PackageManifest.digest()` hashes the canonicalized manifest JSON (`sha256:<hex>`). The writer returns it as `PackagedHandoff.manifest_digest`; verification recomputes it.
- Unknown magic/version, truncation, trailing bytes, size/hash mismatch, unknown fields, over-limit manifest, rejected category, missing required category, missing required category file all fail closed.
- Writer temp file: private `.{dest}.tmp-<random hex>` in destination directory, `create_new`, mode `0600`, published via `hard_link` (never overwrites existing/symlink destination), temp removed on success/failure.

### Unpacker safety

- Manifest is bounded, parsed and fully validated **before** any payload byte is consumed or written (structure, limits, paths, digests, barrier).
- Payloads stream in 64 KiB chunks with per-entry SHA-256 and exact size accounting.
- Extraction path checks: every archive path must pass `validate_logical_path` (no absolute path, no `..`/`.` segments, no backslash/colon/control, no Windows reserved names/trailing dot-space); path collisions checked NFC/case-insensitively during manifest validation.
- Staging must be absent or an empty real directory (symlink staging rejected; non-empty rejected). Directories created 0700; files created with `O_CREAT|O_EXCL|O_NOFOLLOW` and mode 0600 (0700 user-exec if executable); existing components are checked via `symlink_metadata` and symlink/non-directory destinations rejected. No symlinks are ever carried from the archive. Staging is disposable on any error.
- Roundtrip: `write_package` → bytes → `verify_package` / `unpack_package` returns equal `PackageManifest`, equal `manifest_digest`, valid review notices, and extracted workspace matches original bytes/permissions.

## 5. EvoRemote Runner consumption notes

1. Implement the orchestrator side issuing `capture_id` once per barrier and enforcing Events → ProviderState → Workspace after single-writer quiescence; wait for event durability and provider persistence through `coverage.to` before provider capture.
2. On import, validate archive + manifest + barrier before materializing anything; never admit executable state from individual category hashes alone.
3. On any misalignment/gap/missing-category/rejected-category failure, block import and route to `NeedsReview` with the validation error reason.
4. `effect_confirmed=false` tool calls require review; `retry_allowed=false` tool calls must not be automatically replayed.

## 6. Public API additions (for review)

New public API re-exported from `eb-handoff` (internal modules `package`, `barrier`, `archive` stay private):

- package: `PackageManifest`, `PackageCategory`, `CategoryDisposition`, `CategoryRecord`, `category_digest`, `metadata_paths`, `TaskState`, `TaskPolicy`, `ResourceLimits`, `SecretRef`, `ArtifactEntry`, `EventCoverage`, `EventRecord`, `EventsSegment`, `validate_events_segment`, `ProviderStateMeta`, `validate_provider_state_meta`, `ReviewNotice`, `PackageReview`, `PackageValidationError`, `PackageError`, schema/path/limit constants (`PACKAGE_SCHEMA_VERSION`, `MAX_CATEGORY_METADATA_BYTES`, `TASK_STATE_PATH`, `PROVIDER_META_PATH`, `PROVIDER_CHECKPOINT_PATH`, `POLICY_PATH`, `EVENTS_PATH`, `SECRET_REFS_PATH`, `ARTIFACTS_PATH`).
- barrier: `generate_capture_id`, `is_valid_capture_id`, `BarrierCategory`, `BarrierRecord`, `EventsBinding`, `ProviderStateBinding`, `WorkspaceBinding`, `BarrierSession`, `SealedBarrier`, `BarrierError`.
- archive: `write_package`, `verify_package`, `unpack_package`, `PackageIdentity`, `PackageInputs`, `PackagedHandoff`, `UnpackedPackage`, `ARCHIVE_MAGIC`, `ARCHIVE_FORMAT_VERSION`.

Existing #62 `HandoffManifest`/`validate`/`digest`/`collect_file_entries` semantics unchanged; only helper visibility widened to `pub(crate)` inside the crate. New dependency: `getrandom 0.4` for `capture_id` entropy. New `#[serde(deny_unknown_fields)]` payload/manifest types fail closed on unknown fields. `PackageCategory` includes 4 rejected v1 categories (`process_handles`, `approval_responder`, `open_socket`, `home`) whose presence rejects validation; unknown category strings are parse errors. `write_package` refuses to overwrite an existing destination (returns `DestinationExists`) via `create_new` + `hard_link`; workspace changes after capture return `SourceChanged`/`WorkspaceChanged`.
