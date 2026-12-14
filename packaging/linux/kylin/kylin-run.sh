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

echo "== a plugin that arrives mid-run (tree) =="
# The Step 2 gate: this home starts with no plugin at all, the harness copies one in
# while the host runs, and a single 重新扫描 click must yield the row, the stack
# child and the live route. The leg deletes what it installed, so it needs a home of
# its own rather than the one the flow above filled.
shots_mount=$kit/kylin-mount
rm -rf "$shots_mount"; mkdir -p "$shots_mount"
mhome=/tmp/kylin-mount-home
rm -rf "$mhome"; mkdir -p "$mhome"
msrc=$(mktemp -d)
cp -R "$kit/plugins/hello-workbench" "$msrc/"
chmod +x "$msrc/hello-workbench/bin/"*
# A GTK window snapshot cannot see the pixels inside the XEmbed helper, so this leg
# runs on a display the script owns while a root grab records the page as drawn.
disp=:99
rm -f /tmp/.X99-lock
Xvfb $disp -screen 0 1920x1080x24 >/dev/null 2>&1 &
xpid=$!
sleep 2
frames=$shots_mount/x11-frames
mkdir -p "$frames"
(
  export DISPLAY=$disp
  for i in $(seq -w 1 60); do import -window root "$frames/$i.png" 2>/dev/null; sleep 0.3; done
) &
grab=$!
# The leg's own report goes to a file, not through a pipe: an orphaned
# eb-preview-helper inherits the pipeline's write end, and a reader such as sed then
# waits for an EOF that never arrives. timeout bounds the same inheritance from the
# other side, and the log is echoed once the leg is done.
leg_log=$shots_mount/leg.log
timeout 300 env DISPLAY=$disp HOME="$mhome" EB_PLUGIN_MOUNT="$msrc/hello-workbench" \
  EB_PLUGIN_SHOTS="$shots_mount" EB_ASSERT=1 "$prefix/run" >"$leg_log" 2>&1
echo "  leg exit: $? (124 = the host never finished the seven steps)"
sed 's/^/  /' "$leg_log"
kill $grab 2>/dev/null; wait $grab 2>/dev/null
# A container whose init does not reap leaves finished helpers as `Z`, and those
# are not leaks: count only the ones still running.
live_helpers() {
  ps -eo stat=,args= | awk '/[e]b-preview/ && substr($1, 1, 1) != "Z" { n++ } END { print n + 0 }'
}
echo "  helpers this host left behind: $(live_helpers)"
# Xvfb stays up for this: the helper refuses to run without an X11 display, and
# the two probes below are the ones a killed host cannot fake.
echo "== helper lifecycle (the helper this run extracted) =="
helper=/tmp/evobuddy-preview-$(id -u)/eb-preview-helper
if [ -x "$helper" ]; then
  probe=$(mktemp -d)
  # 1. Closing stdin is the host saying the pane is gone. The helper used to drop
  #    its stdin watch and stay mapped forever, holding its own stdout open.
  mkfifo "$probe/in"
  # `exec` so the pid we kill is the one holding the pipe open: a plain `sleep`
  # inside a subshell would survive its parent and the helper would see no EOF.
  ( printf 'PLUG_URL http://127.0.0.1:1/\n'; exec sleep 120 ) > "$probe/in" & writer=$!
  DISPLAY=:99 GDK_BACKEND=x11 "$helper" < "$probe/in" > "$probe/out" 2> "$probe/err" & hpid=$!
  n=0
  while [ $n -lt 50 ] && ! grep -q '^PLUG ' "$probe/out" 2>/dev/null; do
    sleep 0.2; n=$((n + 1))
  done
  if ! grep -q '^PLUG ' "$probe/out" 2>/dev/null; then
    echo "  SKIP: no PLUG line — $(tr '\n' ' ' < "$probe/out")$(tail -1 "$probe/err" 2>/dev/null)"
  else
    kill $writer 2>/dev/null; wait $writer 2>/dev/null
    n=0
    while [ $n -lt 30 ] && kill -0 $hpid 2>/dev/null; do sleep 0.2; n=$((n + 1)); done
    if kill -0 $hpid 2>/dev/null; then
      echo "  FAIL: the helper outlived its stdin (pid $hpid still mapped)"
    else
      wait $hpid; echo "  ok: closing stdin ended the helper with $?"
    fi
  fi
  kill $writer 2>/dev/null
  # 2. A host killed outright runs no teardown at all, so the window has to be tied
  #    to its spawner by PR_SET_PDEATHSIG. Only the helper is a child of `$parent`
  #    here — the pipe stays open in this shell, so this probe cannot pass on the
  #    EOF path above.
  mkfifo "$probe/in2"
  ( printf 'PLUG_URL http://127.0.0.1:1/\n'; exec sleep 120 ) > "$probe/in2" & writer2=$!
  ( DISPLAY=:99 GDK_BACKEND=x11 "$helper" < "$probe/in2" > "$probe/out2" 2>/dev/null &
    echo $! > "$probe/h2"
    wait ) & parent=$!
  n=0
  while [ $n -lt 50 ] && ! grep -q '^PLUG ' "$probe/out2" 2>/dev/null; do
    sleep 0.2; n=$((n + 1))
  done
  h2=$(cat "$probe/h2" 2>/dev/null)
  if [ -z "$h2" ] || ! grep -q '^PLUG ' "$probe/out2" 2>/dev/null; then
    echo "  SKIP: the second helper never embedded"
  else
    kill -9 $parent 2>/dev/null; wait $parent 2>/dev/null
    # The helper is no longer anyone's child once its spawner dies, and a
    # container init that does not reap leaves it as `Z`. A zombie is the death
    # this probe is about — `kill -0` alone would call it a survivor.
    n=0
    while [ $n -lt 20 ]; do
      st=$(ps -o stat= -p "$h2" 2>/dev/null | tr -d " ")
      case "$st" in ""|Z*) break ;; esac
      sleep 0.2; n=$((n + 1))
    done
    case "$st" in
      "") echo "  ok: the helper died with its parent and was reaped" ;;
      Z*) echo "  ok: the helper died with its parent (left as Z here: no reaper in this init)" ;;
      *) echo "  FAIL: the helper survived a SIGKILL of its parent (pid $h2, state $st)" ;;
    esac
  fi
  kill $hpid $h2 $writer2 2>/dev/null
  rm -rf "$probe"
else
  echo "  SKIP: $helper was never extracted — run the mount leg above first"
fi
echo "  helpers after both probes: $(live_helpers)"
pkill -f eb-preview-helper 2>/dev/null; kill $xpid 2>/dev/null; rm -f /tmp/.X99-lock
distinct=$shots_mount/x11-distinct
mkdir -p "$distinct"
md5sum "$frames"/*.png 2>/dev/null | awk '!seen[$1]++ {print $2}' | while read -r f; do
  cp "$f" "$distinct/$(basename "$f")"
done
echo "  frames $(ls "$frames" | wc -l | tr -d ' '), distinct renders $(ls "$distinct" | wc -l | tr -d ' ') $(ls "$distinct" | tr '\n' ' ')"
echo "  plugin root after the leg: '$(ls "$mhome/.evobuddy/plugins" 2>/dev/null | tr '\n' ' ')' — empty means the leg cleaned up"
rm -rf "$msrc" "$mhome"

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
      cmp -s "$f" "$shots_appimage/$b" && continue
      same=no
      # Byte equality alone cannot tell a behavioural change from the sidebar header's
      # 46-pixel transient, which also shows up between two runs of the same binary, so
      # report how far apart they are instead of only that they differ.
      if command -v compare >/dev/null; then
        ae=$(compare -metric AE "$f" "$shots_appimage/$b" null: 2>&1 | tr -dc '0-9')
        echo "  differs: $b — $ae px of $(identify -format '%wx%h' "$f")"
      else
        echo "  differs: $b"
      fi
    done
    [ "$same" = yes ] && echo "  identical: the AppImage behaves exactly like the tree"
  else
    echo "  this environment refuses to run AppImage runtimes (an emulation layer)"
  fi
fi

echo "== renders =="
ls -la "$shots" | sed 's/^/  /'
