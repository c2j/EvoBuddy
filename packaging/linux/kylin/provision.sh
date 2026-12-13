#!/bin/bash
# Provision the glibc-2.28 build environment inside a long-lived container so a
# flaky mirror costs a retry, not an hour: downloaded .debs stay in
# /var/cache/apt/archives across attempts, which a Dockerfile layer cannot do
# after a failed RUN.
#
# The package set, the toolchain and the AppImage tools are identical to
# packaging/linux/Dockerfile.build; only the transport differs (NJU's Debian
# archive mirror, because archive.debian.org is ~100x slower from here).
set -u
# The retry loops below assert their own status (`cmd && { …; break; }` followed
# by an explicit exit on the last attempt), so a blanket `set -e` would abort on
# an intended-to-retry failure. Pipefail is safe and wanted: it lets the
# `| tail -3` install log keep the real apt status.
set -o pipefail
PKGS='build-essential pkg-config libgtk-3-dev libgtk-3-bin libglib2.0-bin fonts-dejavu-core fonts-noto-core fonts-wqy-microhei librsvg2-bin squashfs-tools ca-certificates curl file'

printf 'deb http://mirror.nju.edu.cn/debian-archive/debian buster main\ndeb http://mirror.nju.edu.cn/debian-archive/debian-security buster/updates main\n' > /etc/apt/sources.list
# GzipIndexes is load-bearing: buster's apt 1.8 otherwise requests the 60 MB
# *uncompressed* index and this path drops that connection after 0 bytes.
# Pipeline-Depth matches Dockerfile.build.kit, where 0 is load-bearing for the
# same mirror; override with PIPELINE=N to experiment.
printf 'Acquire::Check-Valid-Until "false";\nAcquire::Languages "none";\nAcquire::By-Hash "false";\nAcquire::GzipIndexes "true";\nAcquire::Retries "8";\nAcquire::http::Timeout "300";\nAcquire::http::Pipeline-Depth "%s";\n' "${PIPELINE:-0}" > /etc/apt/apt.conf.d/99-archive

echo "== apt-get update =="
for i in 1 2 3 4 5; do
  if apt-get update; then
    echo "update ok on try $i"
    break
  fi
  echo "update failed (try $i)"
  if [ "$i" = 5 ]; then
    exit 1
  fi
  sleep 10
done

echo "== download =="
for i in 1 2 3 4 5 6 7 8; do
  # shellcheck disable=SC2086
  if apt-get install -y --download-only $PKGS >/tmp/dl.log 2>&1; then
    # `grep -c` exits 1 when it prints a plain 0, so compare the count rather
    # than chaining greps now that the script runs under pipefail.
    failures=$(grep -c 'W: Failed to fetch\|E: Failed to fetch' /tmp/dl.log || true)
    if [ "${failures:-1}" = 0 ]; then
      echo "download ok on try $i"
      break
    fi
  fi
  echo "download incomplete (try $i):"
  grep -E '^(Err|W: Failed|E: Failed)' /tmp/dl.log | tail -3 || true
  if [ "$i" = 8 ]; then
    exit 1
  fi
  sleep 15
done

echo "== install =="
# Recommends are left on, exactly as Dockerfile.build does it: libgtk-3-0 pulls
# the settings schemas and the icon theme through them, and a bundle staged from
# a thinner install would not be the bundle CI ships.
# shellcheck disable=SC2086
apt-get install -y $PKGS 2>&1 | tail -3 || exit 1
dpkg -l | awk '/^ii/{print $2}' | grep -cE 'libgtk-3|libglib2.0-0|fonts-noto-core|fonts-wqy-microhei|squashfs-tools|rsvg' | sed 's/^/matched packages: /' || true

echo "== rustup =="
export RUSTUP_HOME=/usr/local/rustup CARGO_HOME=/usr/local/cargo PATH=/usr/local/cargo/bin:$PATH \
       RUSTUP_DIST_SERVER=https://rsproxy.cn RUSTUP_UPDATE_ROOT=https://rsproxy.cn/rustup
for i in 1 2 3; do
  curl --proto '=https' --tlsv1.2 -sSf https://rsproxy.cn/rustup-init.sh -o /tmp/rustup-init.sh \
    && sh /tmp/rustup-init.sh -y --profile minimal --default-toolchain stable --no-modify-path \
    && { echo "rustup ok on try $i"; break; }
  echo "rustup failed (try $i)"; sleep 10
  [ "$i" = 3 ] && exit 1
done

echo "== appimage tools =="
for i in 1 2 3; do
  case "$(uname -m)" in
    aarch64|arm64) appimage_arch=aarch64 ;;
    *)             appimage_arch=x86_64 ;;
  esac && curl -fL --retry 5 -o /usr/local/bin/appimagetool \
      "https://github.com/AppImage/appimagetool/releases/download/continuous/appimagetool-$appimage_arch.AppImage" \
    && mkdir -p /usr/local/lib/appimage \
    && curl -fL --retry 5 -o "/usr/local/lib/appimage/runtime-$appimage_arch" \
      "https://github.com/AppImage/type2-runtime/releases/download/continuous/runtime-$appimage_arch" \
    && chmod +x /usr/local/bin/appimagetool "/usr/local/lib/appimage/runtime-$appimage_arch" \
    && { echo "appimage tools ok on try $i"; break; }
  echo "appimage tools failed (try $i)"; sleep 10
  [ "$i" = 3 ] && exit 1
done

echo "== sanity =="
# A silently partial provision (no gcc, no gtk metadata) only shows up much later,
# deep in a link step, so fail here instead of printing a clean PROVISION_DONE.
missing=""
for probe in gcc pkg-config cargo rustc rsvg-convert mksquashfs; do
  command -v "$probe" >/dev/null || missing="$missing $probe"
done
if [ -n "$missing" ]; then
  echo "PROVISION_FAILED: missing$missing" >&2
  exit 1
fi
if ! pkg-config --modversion gtk+-3.0 >/dev/null 2>&1; then
  echo "PROVISION_FAILED: no gtk+-3.0 development metadata" >&2
  exit 1
fi
echo "  glibc    $(ldd --version | head -1)"
echo "  gcc      $(gcc --version | head -1)"
echo "  cargo    $(cargo --version)"
echo "  rustc    $(rustc --version)"
echo "  gtk      $(pkg-config --modversion gtk+-3.0)"
echo "  rsvg     $(command -v rsvg-convert)"
echo "  mksquashfs $(command -v mksquashfs)"
echo "  schemas  $(find /usr/share/glib-2.0/schemas -name '*.xml' 2>/dev/null | wc -l | tr -d ' ') xml files"
echo "PROVISION_DONE"
