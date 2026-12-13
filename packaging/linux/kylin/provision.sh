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
PKGS='build-essential pkg-config libgtk-3-dev libgtk-3-bin libglib2.0-bin fonts-dejavu-core fonts-noto-core fonts-wqy-microhei librsvg2-bin squashfs-tools ca-certificates curl file'

printf 'deb http://mirror.nju.edu.cn/debian-archive/debian buster main\ndeb http://mirror.nju.edu.cn/debian-archive/debian-security buster/updates main\n' > /etc/apt/sources.list
# GzipIndexes is load-bearing: buster's apt 1.8 otherwise requests the 60 MB
# *uncompressed* index and this path drops that connection after 0 bytes.
printf 'Acquire::Check-Valid-Until "false";\nAcquire::Languages "none";\nAcquire::By-Hash "false";\nAcquire::GzipIndexes "true";\nAcquire::Retries "8";\nAcquire::http::Timeout "300";\nAcquire::http::Pipeline-Depth "%s";\n' "${PIPELINE:-10}" > /etc/apt/apt.conf.d/99-archive

echo "== apt-get update =="
for i in 1 2 3 4 5; do
  apt-get update && { echo "update ok on try $i"; break; }
  echo "update failed (try $i)"; sleep 10
  [ "$i" = 5 ] && exit 1
done

echo "== download =="
for i in 1 2 3 4 5 6 7 8; do
  # shellcheck disable=SC2086
  apt-get install -y --download-only $PKGS >/tmp/dl.log 2>&1 \
    && grep -c 'W: Failed to fetch\|E: Failed to fetch' /tmp/dl.log | grep -qx 0 \
    && { echo "download ok on try $i"; break; }
  echo "download incomplete (try $i):"; grep -E '^(Err|W: Failed|E: Failed)' /tmp/dl.log | tail -3
  sleep 15
  [ "$i" = 8 ] && exit 1
done

echo "== install =="
# Recommends are left on, exactly as Dockerfile.build does it: libgtk-3-0 pulls
# the settings schemas and the icon theme through them, and a bundle staged from
# a thinner install would not be the bundle CI ships.
# shellcheck disable=SC2086
apt-get install -y $PKGS 2>&1 | tail -3 || exit 1
dpkg -l | awk '/^ii/{print $2}' | grep -cE 'libgtk-3|libglib2.0-0|fonts-noto-core|fonts-wqy-microhei|squashfs-tools|rsvg' | sed 's/^/matched packages: /'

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
echo "  glibc    $(ldd --version | head -1)"
echo "  gcc      $(gcc --version | head -1)"
echo "  cargo    $(cargo --version)"
echo "  rustc    $(rustc --version)"
echo "  gtk      $(pkg-config --modversion gtk+-3.0)"
echo "  rsvg     $(command -v rsvg-convert)"
echo "  mksquashfs $(command -v mksquashfs)"
echo "  schemas  $(ls /usr/share/glib-2.0/schemas/*.xml | wc -l) xml files"
echo "PROVISION_DONE"
