# Handoff Package v1 + Barrier Interface Contract

Machine-readable companion: [`handoff-package-v1-barrier.json`](./handoff-package-v1-barrier.json) (same directory).
Producer/validator implementation: `crates/eb-handoff`.

Anchors: EvoRemote `docs/14-production-plan.md` rev 3.2 @ `fb392f5` §2 gap 4 / §6 (E2 execution rights); EvoRemote `docs/01-architecture.md` §5.2/§5.3; EvoPlugin-Spec PR#9 §6.7 and PR#10 registry; EvoBuddy #62 `eb-handoff` security baseline.

## 1. `capture_id` correlation identifier

- Definition: `cap_` + 32 lowercase hex characters = 128 random bits, issued once per barrier by the **barrier orchestrator**. Regex: `^cap_[0-9a-f]{32}$`.
- Issuance API (orchestrator authority): `CaptureIdIssuer::issue() -> Result<CaptureId, BarrierError>` is the only public minting path (`getrandom::fill` 16 bytes, lowercase hex), and `CaptureId::parse(existing)` validates an externally issued value. `BarrierSession::begin(capture_id: CaptureId, limits)` requires the orchestrator-supplied `CaptureId` and uses it verbatim; the session never generates an identifier and no public free-function generator exists.
- Lifetime: exactly one barrier; never reused, never invented by the packer or category producers.
- Ownership: the orchestrator owns capture order. `BarrierSession` is a state machine with fixed order:
  1. `events` (`capture_seq = 0`, required)
  2. `provider_state` (`capture_seq = 1`, required)
  3. `workspace` (`capture_seq = 2`, required)
- Only `BarrierSession::seal()` produces a `SealedBarrier`; `write_package` accepts only `SealedBarrier`. Combined with the orchestrator-supplied `CaptureId`, a packer cannot mint a capture ID itself or attach a fresh label to stale data ("不得对旧数据补标签放行").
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
7. Workspace capture snapshots **object identity** after hashing: `ObjectIdentity { dev, ino, created (btime when supported), generation (Linux FS_IOC_GETVERSION when supported) }`. `size` and `mtime` are content metadata and are deliberately not identity evidence; an in-place content change is a new content version caught by exact size + SHA-256, while object replacement revokes the snapshot. `write_package` reopens each workspace file with `O_NOFOLLOW`, requires the captured object identity and `nlink <= 1`, tracks observed-missing history per logical path (ENOENT/symlink at reopen marks the path missing and rejects it as `SourceChanged` even if it later reappears), streams bytes, and re-verifies size/hash and post-read identity; any change aborts and deletes the temp archive (`SourceChanged` / `WorkspaceChanged`). On Linux ext4, inode reuse can preserve `dev/ino` and coarse `btime/mtime` across delete/recreate; the inode generation discovered via `FS_IOC_GETVERSION` distinguishes the reallocated object. Where that ioctl is unsupported (e.g. tmpfs), `generation` is `None` and the remaining identity fields plus observed-missing history apply.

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
| `workspace` | required | Gap 1 consistency snapshot after quiescence: regular-file snapshot with executable bit + deleted path records in embedded `HandoffManifest`; see §3.1 for accepted/rejected forms (no Git metadata/worktrees/submodules/LFS contents) | reject import |
| `policy` | required | Desktop per-task policy (tool class allowlist, path prefixes, resource limits, network egress boundary, re-approval scopes); Controller validates digest | reject import |
| `secret_refs` | optional | Source packer emits references only (`{name, provider}`); server resolves/injects values | no injected creds; task may enter WaitingApproval/Blocked |
| `artifacts` | optional | `docs/11` artifact manifest (`logical_path`, `size`, `sha256`, `source`) | empty artifacts legal |
| `events` | required | Source event stream export under barrier; recoverable content snapshot + cursor; includes `tool_call` events | reject unless explicit empty segment declaration |
| `process_handles` | rejected | not portable (PID/process handles) | presence rejects import |
| `approval_responder` | rejected | not portable | presence rejects import |
| `open_socket` | rejected | not portable | presence rejects import |
| `home` | rejected | not portable (HOME state) | presence rejects import |

Unknown category names fail deserialization (closed enum / `deny_unknown_fields`).

### 3.1 Workspace forms accepted and rejected (v1)

The workspace category is a regular-file snapshot, not a Git object-store or filesystem clone. `docs/01-architecture.md` §5.3 requires unsupported forms to be explicit and rejected in preflight; `capture_workspace` enforces this before a `SealedBarrier` can be produced.

| Form | v1 behavior | Error |
|---|---|---|
| Regular file (empty or non-empty) | accepted; archive path `workspace/<logical>`; receiver materializes mode `0600`/`0700` (executable bit only) | — |
| Deleted logical path | accepted as metadata record in `handoff.deleted_paths`, no payload | — |
| Empty workspace | accepted (`files=[]`, `deleted_paths=[]`) | — |
| Executable bit | encoded as `executable` bool; other permission bits not encoded | — |
| Symlink | rejected preflight (collector) | `CollectionError::UnsupportedEntry` (`BarrierError::WorkspaceCollection`) |
| Hardlink (`nlink > 1`) | rejected preflight | `CollectionError::UnsupportedEntry` |
| FIFO/socket/device/special file | rejected preflight | `CollectionError::UnsupportedEntry` |
| Unsafe/non-portable logical path (absolute, traversal, control chars, Windows reserved/trailing dot-space, non-UTF8, NFC/case collision, file/dir conflict) | rejected preflight | `ValidationError` / `CollectionError` |
| Git worktree or submodule metadata (`.git` path component or `.gitmodules` file) | rejected preflight | `BarrierError::UnsupportedWorkspaceForm` |
| Git LFS pointer payload (prefix `version https://git-lfs.github.com/spec/v1`) | rejected preflight; pointers are never dereferenced | `BarrierError::UnsupportedWorkspaceForm` |
| Special permission bits (`mode & 0o7000`: setuid/setgid/sticky) | rejected preflight | `BarrierError::UnsupportedWorkspaceForm` |

Not represented in v1: Git worktree linked directories/commondir, submodule repositories, `.git` object store/history/branches/reflogs, Git LFS object contents, symlinks/hardlinks/special files, ownership, ACLs, xattrs, timestamps, and permission bits other than executable. POSIX backslash bytes in filenames are legal and preserved (never rewritten to `/`). Upstream Git worktree/submodule/Git-LFS state must be migrated separately or rejected by the orchestrator, not smuggled through the workspace snapshot.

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

### Unpacker safety and validation phases

Validation is explicitly split into two phases:

1. **Structural validation (pre-materialization)** — the bounded manifest prefix is parsed and `manifest.validate(limits)` runs **before** any payload byte is consumed or written: archive magic/version/manifest length, manifest schema/limits, category table/dispositions, path validation/NFC/case collisions, category digests, barrier hashes/order/`capture_id`, barrier coverage and barrier provider-cursor alignment.
2. **Payload streaming + semantic payload validation** — payloads stream in 64 KiB chunks with per-entry SHA-256 and exact size accounting and trailing-byte rejection; only after the complete stream does `validate_payload_metadata` check `task_state`, `policy`, `events` (+ review notices), `provider_state/meta.json` cursor equality (`ProviderStateStale`/`Ahead`) and optional `secret_refs`/`artifacts`. `verify_package` writes nothing and rejects at this phase without disk effects.

`unpack_package` materializes each payload entry into staging **during phase 2 streaming**, so a semantic payload rejection (e.g. a stale `provider_state/meta.json` cursor whose manifest hashes are all valid) is returned after staging files have been materialized. Staging is disposable on any error and the caller must discard it; no executable state may be admitted before both phases pass.

- Extraction path checks: every archive path must pass `validate_logical_path` (no absolute path, no `..`/`.` segments, no backslash/colon/control, no Windows reserved names/trailing dot-space); path collisions are checked NFC/case-insensitively during manifest validation.
- Staging must be absent or an empty real directory (symlink staging rejected; non-empty rejected). On Unix, `Extractor::prepare` walks the staging path component-by-component from `/` (or cwd for relative paths) using `openat` with `O_DIRECTORY|O_NOFOLLOW`, creates missing components with `mkdirat` mode 0700, rejects any symlink component or non-directory ancestor, checks emptiness through the opened directory fd (`fdopendir`), and anchors all subsequent `mkdirat`/`openat`/`fstatat` operations to that fd. Thus an absent staging such as `<base>/link/child` with `link -> outside` is rejected with `StagingSymlink` and creates nothing outside. Callers must pass a canonical staging path without symlink ancestors (e.g. resolve `/var` or `/tmp` aliases on macOS). Files are created with `openat(O_CREAT|O_EXCL|O_NOFOLLOW, 0600)` and set to 0700 if executable; symlink/non-directory destinations are rejected. No symlinks are ever carried from the archive.
- Roundtrip: `write_package` → bytes → `verify_package` / `unpack_package` returns equal `PackageManifest`, equal `manifest_digest`, valid review notices, and extracted workspace matches original bytes/permissions.

## 5. EvoRemote Runner consumption notes

1. Implement the orchestrator side issuing `capture_id` once per barrier via `CaptureIdIssuer::issue()` (or `CaptureId::parse` of an externally issued ID) and enforcing Events → ProviderState → Workspace after single-writer quiescence; wait for event durability and provider persistence through `coverage.to` before provider capture.
2. On import, run structural validation on the manifest before materializing anything; then verify payload bytes/hashes and semantic payload validation; never admit executable state from individual category hashes alone. Discard staging on any `unpack_package` error because semantic payload failures can occur after phase-2 materialization.
3. On any misalignment/gap/missing-category/rejected-category failure, block import and route to `NeedsReview` with the validation error reason.
4. `effect_confirmed=false` tool calls require review; `retry_allowed=false` tool calls must not be automatically replayed.
5. On Unix pass a canonical staging path with no symlink ancestors; never pre-create a symlink parent for staging.
6. Workspace transport covers regular files + executable bit + deleted paths only; reject Git worktree/submodule metadata, LFS pointers, symlinks/hardlinks/special files and special permission bits at capture preflight (v1 does not carry Git history or LFS objects).

## 6. Public API additions (for review)

New public API re-exported from `eb-handoff` (internal modules `package`, `barrier`, `archive` stay private):

- package: `PackageManifest`, `PackageCategory`, `CategoryDisposition`, `CategoryRecord`, `category_digest`, `metadata_paths`, `TaskState`, `TaskPolicy`, `ResourceLimits`, `SecretRef`, `ArtifactEntry`, `EventCoverage`, `EventRecord`, `EventsSegment`, `validate_events_segment`, `ProviderStateMeta`, `validate_provider_state_meta`, `ReviewNotice`, `PackageReview`, `PackageValidationError`, `PackageError`, schema/path/limit constants (`PACKAGE_SCHEMA_VERSION`, `MAX_CATEGORY_METADATA_BYTES`, `TASK_STATE_PATH`, `PROVIDER_META_PATH`, `PROVIDER_CHECKPOINT_PATH`, `POLICY_PATH`, `EVENTS_PATH`, `SECRET_REFS_PATH`, `ARTIFACTS_PATH`).
- barrier: `CaptureId`, `CaptureIdIssuer`, `is_valid_capture_id`, `BarrierCategory`, `BarrierRecord`, `EventsBinding`, `ProviderStateBinding`, `WorkspaceBinding`, `BarrierSession`, `SealedBarrier`, `BarrierError`.
- archive: `write_package`, `verify_package`, `unpack_package`, `PackageIdentity`, `PackageInputs`, `PackagedHandoff`, `UnpackedPackage`, `ARCHIVE_MAGIC`, `ARCHIVE_FORMAT_VERSION`.

Changes/removals and deliberate tightenings for review:

- `generate_capture_id()` (r0 public free function) is removed. Issuance is typed: `CaptureId` (parse/display/as_str) and `CaptureIdIssuer::issue()`. Breaking signature change: `BarrierSession::begin` now takes `(CaptureId, ValidationLimits)` and returns `Self` (no `Result`; invalid IDs fail at `CaptureId::parse`/issuer).
- New `BarrierError::UnsupportedWorkspaceForm { path, form }`; workspace capture now rejects `.git` components, `.gitmodules`, Git-LFS pointer payloads and setuid/setgid/sticky bits preflight, and records `ObjectIdentity` (`dev/ino/btime/Linux i_generation`) instead of `(dev/ino/size/nlink/mtime)`.
- `SealedBarrier` tracks observed-missing workspace paths; writer rejects missing/reappeared paths as `SourceChanged` and re-verifies identity/hash/size before and after streaming.
- Unix unpacker staging is openat-anchored and rejects any symlink component in the staging path (including absent parents); requires canonical staging path without symlink ancestors.
- New `cfg(unix)` direct dependency: `libc 0.2` (openat/mkdirat/fstatat/fdopendir/fchmod/ioctl). Existing `getrandom 0.4` for capture_id entropy.

Existing #62 `HandoffManifest`/`validate`/`digest`/`collect_file_entries` semantics unchanged; only helper visibility widened to `pub(crate)` inside the crate. New `#[serde(deny_unknown_fields)]` payload/manifest types fail closed on unknown fields. `PackageCategory` includes 4 rejected v1 categories (`process_handles`, `approval_responder`, `open_socket`, `home`) whose presence rejects validation; unknown category strings are parse errors. `write_package` refuses to overwrite an existing destination (returns `DestinationExists`) via `create_new` + `hard_link`; workspace changes after capture return `SourceChanged`/`WorkspaceChanged`.
