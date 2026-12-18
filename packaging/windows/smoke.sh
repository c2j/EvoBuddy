#!/usr/bin/env bash
#
# Builds evobuddy for Windows with the MinGW-w64 (GNU) toolchain and runs the
# geometry selftest on this machine's desktop session.
#
# Runs inside an MSYS2 UCRT64 shell: .github/workflows/check.yml calls it, and
# packaging/windows/README.md is the local equivalent. The release *bundle* is
# .github/scripts/build-windows.sh; this script is the smoke path — build, make
# the binary startable, and fail unless the harness really attached.
#
#   EB_PROFILE=release packaging/windows/smoke.sh     # the release build
#   EB_SMOKE_TIMEOUT=900 packaging/windows/smoke.sh   # a slower machine
#   EB_SMOKE_LOG=/tmp/eb.log packaging/windows/smoke.sh
set -euo pipefail

target=x86_64-pc-windows-gnu
profile="${EB_PROFILE:-debug}"

# The runner's default Rust host is x86_64-pc-windows-msvc, so building the
# *-windows-gnu target looks like a cross build to the pkg-config crate, which
# then refuses to run. Allow it: the pkg-config on PATH is MSYS2's MinGW-w64
# one and already points at the right prefix.
export PKG_CONFIG_ALLOW_CROSS=1

echo "=== the host ==="
uname -a
cmd //c ver || true
echo "=== toolchain ==="
rustc --version
cargo --version
echo "=== gtk version ==="
pkg-config --modversion gtk+-3.0

echo "=== build ($profile) ==="
case "$profile" in
  debug)
    cargo build --locked -p evobuddy --bin evobuddy --target "$target"
    ;;
  release)
    cargo build --locked --release -p evobuddy --bin evobuddy --target "$target"
    ;;
  *)
    echo "EB_PROFILE must be debug or release, got '$profile'" >&2
    exit 2
    ;;
esac

exe="target/$target/$profile/evobuddy.exe"
[ -f "$exe" ] || { echo "no binary at $exe" >&2; exit 1; }

# The gnu binary imports WebView2Loader.dll, which is neither a MinGW DLL under
# $MSYSTEM_PREFIX nor on PATH: without it beside the executable the process dies
# before main() with STATUS_DLL_NOT_FOUND, which reads as "nothing happened".
# The file comes from webview2-com-sys, whose build.rs copies it to
# OUT_DIR/x64/ — the same source .github/scripts/build-windows.sh stages into
# the release zip. It is the loader, not the Evergreen runtime.
out_root="target/$target/$profile/build"
loader=$(find "$out_root" \
  \( -path '*/webview2-com-sys-*/out/x64/WebView2Loader.dll' \
  -o -path '*/webview2-com-sys/*/out/x64/WebView2Loader.dll' \) \
  -print 2>/dev/null | sort | head -n 1 || true)
if [ -z "$loader" ]; then
  echo "WebView2Loader.dll is not in webview2-com-sys OUT_DIR/x64 under $out_root" >&2
  exit 1
fi
cp -f "$loader" "$(dirname "$exe")/WebView2Loader.dll"
echo "staged $loader"

# dist/ is gitignored, and a repo-relative path avoids handing a Windows path
# (RUNNER_TEMP is D:\a\_temp) to an MSYS2 shell.
log="${EB_SMOKE_LOG:-dist/evobuddy-windows-selftest.log}"
mkdir -p "$(dirname "$log")"

# EB_ASSERT=1 turns the printed report into an exit status. The binary is a
# windows_subsystem="windows" GUI app, so its stdout only reaches a caller that
# hands it a handle — the pipe below is that handle.
echo "=== smoke: geometry selftest on the desktop session ==="
timeout "${EB_SMOKE_TIMEOUT:-600}" env EB_SELFTEST=1 EB_ASSERT=1 "$exe" 2>&1 | tee "$log"

# Not a second, weaker check: these fail the run when the harness never attached
# at all, which would otherwise pass as a silent zero-exit run.
grep -q 'css: parsed' "$log"
grep -q 'selftest: window' "$log"
grep -q 'selftest: assertions passed' "$log"

echo "=== selftest log: $log ==="
