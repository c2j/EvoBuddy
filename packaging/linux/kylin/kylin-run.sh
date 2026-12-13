#!/bin/bash
# Verification legs that need a display, run against the bundle in this kit.
#
#   bash scripts/kylin-run.sh [path/to/app] [path/to/*.AppImage]
#
# Inside a container the kit is usually mounted at /kit, in which case the
# defaults below are already right. Screenshots land in ../kylin/ (tree) and
# ../kylin-appimage/.
set -uo pipefail
kit=$(CDPATH= cd -- "$(dirname -- "$0")/.." && pwd)
prefix=${1:-$kit/app}
appimage=${2:-$(ls "$kit"/*.AppImage 2>/dev/null | head -1)}
shots=$kit/kylin
shots_appimage=$kit/kylin-appimage
rm -rf "$shots" "$shots_appimage"; mkdir -p "$shots" "$shots_appimage"
if [ ! -x "$prefix/bin/evobuddy" ]; then
  echo "  找不到 $prefix/bin/evobuddy：在仓库里直接跑请先 bash $(dirname -- "$0")/make-kit.sh" >&2
  exit 1
fi

echo "== the host =="
grep -E '^(NAME|VERSION)=' /etc/os-release 2>/dev/null | tr '\n' ' '; echo
echo "  glibc   $(ldd --version | head -1)"
echo "  gtk     $(pkg-config --modversion gtk+-3.0 2>/dev/null || echo 'no gtk+-3.0 pkg-config')"
echo "  wayland $(ls /usr/bin/*weston* /usr/bin/wayland* 2>/dev/null | head -1 || echo 'no compositor here')"
echo "  fonts   $(find /usr/share/fonts -type f 2>/dev/null | wc -l) files"

echo "== what the bundle needs from this host =="
LD_LIBRARY_PATH="$prefix/lib" ldd "$prefix/bin/evobuddy" | awk '/=> \//{print $3}' \
  | grep -v "^$prefix/" | sed 's/^/    /'
echo "  unresolved: $(LD_LIBRARY_PATH="$prefix/lib" ldd "$prefix/bin/evobuddy" | grep -c 'not found')"
if command -v objdump >/dev/null; then
  echo "  GLIBC floor of the bundled binary: $(objdump -T "$prefix/bin/evobuddy" | grep -o 'GLIBC_[0-9.]*' | sort -V | tail -1)"
fi

# A release host deliberately ignores EVOBUDDY_PLUGIN_DIRS (debug-only), so the
# example goes where a user would put it.
export HOME=/tmp/kylin-home
rm -rf "$HOME"; mkdir -p "$HOME/.evobuddy/plugins"
cp -r "$kit/plugins/hello-workbench" "$HOME/.evobuddy/plugins/"
chmod +x "$HOME/.evobuddy/plugins/hello-workbench/bin/"*

echo "== backend handshake on this host =="
(printf '%s\n' \
  '{"jsonrpc":"2.0","id":1,"method":"system.init","params":{"protocol_version":1,"host_capabilities":["rpc.invoke","event.emit","host.action","file.ref"]}}' \
  '{"jsonrpc":"2.0","id":2,"method":"rpc.invoke","params":{"cmd":"blob.echo","args":{"hi":"kylin"}}}' \
  '{"jsonrpc":"2.0","id":3,"method":"rpc.invoke","params":{"cmd":"job.start","args":{"name":"push"}}}' ; sleep 4) \
  | timeout 30 "$HOME/.evobuddy/plugins/hello-workbench/bin/evobuddy-ext-workbench-example" --stdio 2>&1 | cut -c1-200 | sed 's/^/  /'

echo "== welcome route under Xvfb (tree) =="
xvfb-run -a --server-args="-screen 0 1920x1080x24" \
  env EB_SELFTEST=1 EB_ASSERT=1 EB_SHOT="$shots/00-welcome.png" "$prefix/run" 2>&1 | sed 's/^/  /'

echo "== plugin flow under Xvfb (tree) =="
# EB_ASSERT=1 so the workbench step's route check is an exit status, not a line.
xvfb-run -a --server-args="-screen 0 1920x1080x24" \
  env EB_PLUGIN_FLOW="$shots" EB_ASSERT=1 "$prefix/run" 2>&1 | sed 's/^/  /'

if [ -n "$appimage" ] && [ -f "$appimage" ]; then
  magic=$(head -c 10 "$appimage" | od -An -tx1 | tr -d ' \n')
  echo "== $(basename "$appimage"): magic $magic, $(stat -c %s "$appimage") bytes =="
  if "$appimage" --appimage-version >/dev/null 2>&1; then
    xvfb-run -a --server-args="-screen 0 1920x1080x24" \
      env EB_SELFTEST=1 EB_ASSERT=1 EB_SHOT="$shots_appimage/00-welcome.png" \
      "$appimage" --appimage-extract-and-run 2>&1 | sed 's/^/  /'
    xvfb-run -a --server-args="-screen 0 1920x1080x24" \
      env EB_PLUGIN_FLOW="$shots_appimage" EB_ASSERT=1 "$appimage" --appimage-extract-and-run 2>&1 | sed 's/^/  /'
    echo "== tree vs AppImage renders =="
    same=yes
    for f in "$shots"/*.png; do
      b=$(basename "$f")
      [ -f "$shots_appimage/$b" ] || { echo "  AppImage wrote no $b"; continue; }
      cmp -s "$f" "$shots_appimage/$b" || { same=no; echo "  differs: $b"; }
    done
    [ "$same" = yes ] && echo "  identical: the AppImage behaves exactly like the tree"
  else
    echo "  this environment refuses to run AppImage runtimes (an emulation layer)"
  fi
fi

echo "== renders =="
ls -la "$shots" | sed 's/^/  /'
