#!/bin/bash
# Assemble a self-contained Kylin verification kit out of what the repository
# already produced: the Debian 10 bundle in dist/, the reference plugin example,
# and the three on-machine check scripts. The result is a directory you can tar,
# scp to a Phytium/Kunpeng Kylin box, and run scripts without any network.
#
#   bash make-kit.sh [kit-dir]              # default: <repo>/../evobuddy-kylin-kit
#
# Inputs it reads (all optional overrides via the environment):
#   DIST           built bundle dir, default <repo>/dist
#   EXAMPLE        the standalone example repo, default <repo>/../evobuddy-ext-workbench-example
#   LINUX_BACKEND  an aarch64 binary built on glibc <= 2.28 for the example's backend.
#                  Without it the script reuses a backend already in the kit dir and,
#                  if there is none, stops: the example repo's own bin/ is a Mach-O
#                  binary from the macOS dev loop and would not load on Kylin.
set -uo pipefail

here=$(CDPATH= cd -- "$(dirname -- "$0")" && pwd)
root=$(CDPATH= cd -- "$here/../../.." && pwd)
dist=${DIST:-$root/dist}
example=${EXAMPLE:-$root/../evobuddy-ext-workbench-example}
kit=${1:-$root/../evobuddy-kylin-kit}

fail() { echo "make-kit: $*" >&2; exit 1; }

[ -x "$dist/app/bin/evobuddy" ] || fail "no $dist/app/bin/evobuddy — run packaging/linux/package.sh first"
case "$(od -An -tx1 -N4 "$dist/app/bin/evobuddy" | tr -d ' ')" in
  7f454c46*) ;;
  *) fail "$dist/app/bin/evobuddy is not an ELF binary" ;;
esac
[ -f "$example/plugin.json" ] || fail "no $example/plugin.json — the example repo is not where it should be"

echo "== staging $kit =="
mkdir -p "$kit"/{app,plugins/hello-workbench,scripts,evidence}
rm -rf "$kit/app"; cp -a "$dist/app" "$kit/app"
cp -f "$dist"/*.tar.gz "$dist"/*.AppImage "$dist"/*.sha256 "$kit"/ 2>/dev/null || true
cp -f "$dist"/render-*.png "$kit/evidence/" 2>/dev/null || true
cp -f "$here"/kylin-run.sh "$here"/kylin228-run.sh "$here"/kylin-two-intents.sh "$kit/scripts/"
chmod 755 "$kit"/scripts/*.sh
cp -f "$here"/kit-README.md "$kit/README.md"
cp -f "$here"/kylin-TWO-INTENTS.md "$kit/TWO-INTENTS.md"

# The docs name the kit tarball after the source head they were built from, so
# the staged copies carry the real short hash rather than the template's stub.
head_short=$(git -C "$root" rev-parse --short HEAD 2>/dev/null || echo "")
if [ -n "$head_short" ]; then
  sed -i '' "s/__HEAD__/$head_short/g" "$kit/README.md" "$kit/TWO-INTENTS.md" 2>/dev/null \
    || sed -i "s/__HEAD__/$head_short/g" "$kit/README.md" "$kit/TWO-INTENTS.md"
  echo "  docs stamped with head $head_short"
else
  echo "  WARNING: no git head; the docs keep the __HEAD__ stub"
fi

echo "== plugin example =="
rm -rf "$kit/plugins/hello-workbench"
mkdir -p "$kit/plugins/hello-workbench/bin"
cp -R "$example/plugin.json" "$example/web-dist" "$kit/plugins/hello-workbench/"
backend=${LINUX_BACKEND:-}
if [ -z "$backend" ] && [ -f "$kit/plugins/hello-workbench/bin/evobuddy-ext-workbench-example" ]; then
  echo "  reusing the backend already staged in the kit"
elif [ -z "$backend" ]; then
  rm -rf "$kit"
  fail "no aarch64 backend for the example. Build it on the glibc-2.28 base (see README.md) and
       re-run with LINUX_BACKEND=/path/to/evobuddy-ext-workbench-example"
else
  cp -f "$backend" "$kit/plugins/hello-workbench/bin/evobuddy-ext-workbench-example"
fi
chmod 755 "$kit/plugins/hello-workbench/bin/"*

if command -v objdump >/dev/null 2>&1; then
  floor=$(objdump -T "$kit/plugins/hello-workbench/bin/evobuddy-ext-workbench-example" 2>/dev/null \
    | grep -o 'GLIBC_[0-9.]*' | sort -V | tail -1)
  echo "  backend glibc floor: ${floor:-unknown}"
  case "$floor" in GLIBC_2.2[0-8]|GLIBC_2.1*|GLIBC_2.0*) ;; *)
    echo "  WARNING: the backend needs $floor — Kylin Server V10 (glibc 2.28) will refuse it" ;;
  esac
else
  echo "  no objdump on PATH; the floor is checked by scripts/kylin-run.sh on the target"
fi

echo "== result =="
du -sh "$kit"
ls "$kit" | sed 's/^/  /'
echo "next: tar czf ../$(basename "$kit").tar.gz --exclude app -h $(basename "$kit")"
