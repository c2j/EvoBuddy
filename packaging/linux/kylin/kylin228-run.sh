#!/bin/bash
# The glibc-floor leg, for a Kylin that has no X server at all — e.g. Kylin
# Linux Advanced Server V10, aarch64, glibc 2.28. Nothing here needs a display;
# what it establishes is that the loader accepts every symbol version the bundle
# asks for, and that the plugin backend completes its handshake on that glibc.
#
#   bash scripts/kylin228-run.sh [path/to/app]
set -uo pipefail
kit=$(CDPATH= cd -- "$(dirname -- "$0")/.." && pwd)
prefix=${1:-$kit/app}
if [ ! -x "$prefix/bin/evobuddy" ]; then
  echo "  找不到 $prefix/bin/evobuddy：在仓库里直接跑请先 bash $(dirname -- "$0")/make-kit.sh" >&2
  exit 1
fi

echo "== the host =="
grep -E '^(NAME|VERSION)=' /etc/os-release 2>/dev/null | tr '\n' ' '; echo
echo "  glibc $(ldd --version | head -1)"
echo "  X     $(command -v Xvfb >/dev/null && echo present || echo absent)"
echo "  gtk   $(ls /usr/lib64/libgtk-3.so.0 /usr/lib/aarch64-linux-gnu/libgtk-3.so.0 2>/dev/null | head -1 || echo absent)"

echo "== libraries the bundle takes from this host =="
LD_LIBRARY_PATH="$prefix/lib" ldd "$prefix/bin/evobuddy" | awk '/=> \//{print $3}' \
  | grep -v "^$prefix/" | sed 's/^/    /'
echo "  unresolved: $(LD_LIBRARY_PATH="$prefix/lib" ldd "$prefix/bin/evobuddy" | grep -c 'not found')"
echo "  (glibc, the loader and the NSS modules are the intended host share — see packaging/linux/README.md)"

echo "== does the loader accept the binary? =="
# No display, so this must fail. The point is *how*: a floor violation says
# "version GLIBC_2.xx not found"; reaching GTK's display check means every
# symbol version resolved and every bundled library loaded.
out=$(env -u DISPLAY HOME=/tmp "$prefix/run" 2>&1 | grep -v 'no version information available' || true)
echo "$out" | head -4 | sed 's/^/    /'
if echo "$out" | grep -qE 'GLIBC_2\.[3-9][0-9]* not found|version .GLIBC'; then
  echo "  FAIL: the bundle asks for symbols newer than this host's glibc"
elif echo "$out" | grep -qi 'cannot open display\|Unable to init server'; then
  echo "  ok: reached GTK with no symbol-version rejection"
else
  echo "  inconclusive: neither a glibc error nor a display error"
fi

echo "== plugin backend handshake on this glibc =="
backend=$kit/plugins/hello-workbench/bin/evobuddy-ext-workbench-example
chmod +x "$backend" 2>/dev/null || true
(printf '%s\n' \
  '{"jsonrpc":"2.0","id":1,"method":"system.init","params":{"protocol_version":1,"host_capabilities":["rpc.invoke","event.emit","host.action","file.ref"]}}' \
  '{"jsonrpc":"2.0","id":2,"method":"rpc.invoke","params":{"cmd":"blob.echo","args":{"hi":"kylin"}}}' \
  '{"jsonrpc":"2.0","id":3,"method":"rpc.invoke","params":{"cmd":"job.start","args":{"name":"push"}}}' ; sleep 4) \
  | timeout 30 "$backend" --stdio 2>&1 | cut -c1-200 | sed 's/^/  /'

echo "== a plain run must not create the disabled-state file =="
ls -la /tmp/.evobuddy/plugin-state.json 2>/dev/null | sed 's/^/    /' \
  || echo "    absent — as expected (only an actual disable writes it)"
