# Issue #100 — Artifact maximise evidence

All logs in this directory were captured on Linux (Debian `rust:bookworm`
container) under `xvfb-run -a --server-args="-screen 0 1920x1080x24"` with
`dbus-run-session`, using the debug binary built from the branch worktree. The
default design window is 1440×868; `EB_WINDOW_WIDTH` / `EB_WINDOW_HEIGHT` set the
extra sizes.

## Layout fix (original PR #101 scope)

| File | Contents |
| --- | --- |
| `before-maximised.png` | Xvfb screenshot before the fix (`EB_ARTIFACT=1 EB_ARTIFACT_MAX=1 EB_MAX_SHOT=...`). |
| `after-maximised.png` | Xvfb screenshot after the fix. |
| `geometry-after.txt` | `EB_ARTIFACT=1 EB_ARTIFACT_MAX=1 EB_ASSERT=1` output on the committed fix: 1440×868 before / maximised / restored / drag clamps / task-switch reset. |
| `geometry-before.txt` | Pre-fix comparison at 1440×868. |
| `artifact-max-1600x900.txt` | `EB_ARTIFACT=1 EB_ARTIFACT_MAX=1 EB_ASSERT=1 EB_WINDOW_WIDTH=1600 EB_WINDOW_HEIGHT=900` (full log). |
| `artifact-max-1920x1000.txt` | Same probe with `EB_WINDOW_WIDTH=1920 EB_WINDOW_HEIGHT=1000` (full log). |

### Provenance note for `geometry-before.txt` (C1)

`geometry-before.txt` was collected from a **temporary, uncommitted working tree
that also carried layout debug instrumentation**. The `layout: ...` /
`measure ...` lines in that file are output from those temporary debug prints
and are **not emitted by the committed binary**, so the file cannot be
reproduced verbatim from a clean checkout. The `artifact-max:` lines, the
before/after screenshots and the failing geometry they show are real; only the
extra `layout:`/`measure` diagnostic lines depend on the uncommitted
instrumentation. The after-fix evidence is reproducible from the committed
binary with the commands below.

### Extra window sizes (C2)

`artifact-max-1600x900.txt` and `artifact-max-1920x1000.txt` are the two extra
sizes:

| Window | Before outer-pos / detail | Maximised outer-pos / detail | Restored | Left clamp outer-pos / detail / messages | Right clamp outer-pos / detail / messages | Task-switch reset |
| --- | --- | --- | --- | --- | --- | --- |
| 1440×868 | 920 / 519 | 280 / 1159 | 920 / 519 | 897 / 542 / 537 | 1017 / 422 / 657 | 920 / 519 |
| 1600×900 | 1020 / 579 | 280 / 1319 | 1020 / 579 | 897 / 702 / 537 | 1177 / 422 / 752 | 1020 / 579 |
| 1920×1000 | 1340 / 579 | 280 / 1639 | 1340 / 579 | 1125 / 794 / 752 | 1497 / 422 / 752 | 1340 / 579 |

Both extra-size runs end in `selftest: assertions passed` and
`artifact-max: OK` with exit code 0.

## Permission surfaces while maximised (P2 fix and probe)

While the panel is maximised, the conversation stack (and the composer anchor
inside it) is hidden. Two surfaces now keep approvals reachable:

- **Host popover**: `Runner` keeps the composer as the primary anchor but falls
  back to an always-mapped 1×1 pass-through `EventBox` in a window-level
  `GtkOverlay` when the primary anchor is unmapped.
- **Inline approval card**: the same window-level overlay mirrors the current
  task's pending permission card while the transcript is covered, using the
  same `conversation::permission_card` builder and resolver as the in-transcript
  card. It is removed when answered or when the panel restores.
- The new `EB_PERMISSION_MAX` probe in `crates/eb/src/selftest.rs` checks: the
  maximised layout, inline card mapping/geometry/title/Allow button and click
  delivery, popover mapping/geometry/anchor alignment/title/scope/Allow button
  and click delivery through the kernel bridge, FakeAgent completion while
  still maximised, and clean restore. CI runs it in
  `.github/workflows/check.yml`.

| File | Contents |
| --- | --- |
| `permission-max.txt` | Full `EB_PERMISSION_MAX=1 EB_FAKE_AGENT=1 EB_FAKE_PERMISSION_ASK=1` log at 1440×868: inline card 265×94 at 588,750; popover 532×161 at 454,696 anchored to fallback anchor 720,843 (`anchored=true`); decision delivered; fake stream finishes; restore OK. |
| `linux-probes.txt` | Summary of all Linux probes on the final branch binary: `EB_PERMISSION_MAX` (`permission-max: OK`), `EB_ARTIFACT_MAX` (`selftest: assertions passed`, `artifact-max: OK`), `EB_PANEL_RESTORE` (`panel-restore: OK`), 33-step `EB_CLICK_ASSERT` (`click: assertions passed (33 steps)`), `EB_ARTIFACT` (`selftest: assertions passed`) — all exit 0. |

### Mutation validation

- `permission-max-mutation-no-overlay.txt`: with the maximised overlay disabled
  (inline card not mounted), the new probe fails at phase 2:
  `ASSERT FAILED: inline permission card not mounted in the window overlay while maximised`.
- `permission-max-mutation-no-fallback-initial.txt`: with the fallback anchor
  disabled, the popover regressed to the hidden composer's stale anchor
  (334,553) but the **initial** probe only checked that it was inside the
  window and clickable, so it passed. This exposed a weak probe body.
- `permission-max-mutation-no-fallback.txt`: after strengthening the probe to
  compare the popover centre/bottom against the mapped fallback anchor, the
  same mutation fails at phase 4:
  `ASSERT FAILED: permission popover is not anchored to the mapped fallback anchor: popover at 334,553 alloc 532x161 bottom 714, anchor at 720,843 center 720.5`.

Reverting the mutations and rebuilding produces the green logs above.

## Reproduction commands

From the worktree inside the Linux container (or CI `linux-smoke`):

```bash
cargo build -p evobuddy --bin evobuddy

# P2 probe
state="$(mktemp -d)"
timeout 180 xvfb-run -a --server-args="-screen 0 1920x1080x24" \
  dbus-run-session -- env EB_PERMISSION_MAX=1 \
  EB_FAKE_AGENT=1 EB_FAKE_PERMISSION_ASK=1 \
  EB_FAKE_AGENT_DELAY_MS=10 EB_FAKE_AGENT_CHUNKS=2 \
  EB_STATE="$state/tasks.json" EVOBUDDY_KERNEL_DIR="$state/kernel" \
  ./target/debug/evobuddy
rm -rf "$state"

# Original layout probe
state="$(mktemp -d)"
timeout 180 xvfb-run -a --server-args="-screen 0 1920x1080x24" \
  dbus-run-session -- env EB_ARTIFACT=1 EB_ARTIFACT_MAX=1 EB_ASSERT=1 \
  EB_STATE="$state/tasks.json" EVOBUDDY_KERNEL_DIR="$state/kernel" \
  ./target/debug/evobuddy
rm -rf "$state"

# Other existing probes
EB_PANEL_RESTORE=1 EB_ASSERT=1 ...
EB_CLICK=1 EB_CLICK_ASSERT=1 EB_ASSERT=1 ...
EB_ARTIFACT=1 EB_ASSERT=1 ...
```

Workspace tests on the branch worktree: `cargo test --workspace` — 862 passed,
0 failed, 0 ignored across 34 test binaries.
