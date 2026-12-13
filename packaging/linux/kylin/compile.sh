#!/bin/bash
# Compile the host and the plugin example inside the provisioned glibc-2.28
# container, with no crates.io traffic at all: the workspace and the example are
# pointed at a vendored source tree produced on the host.
set -euo pipefail
export RUSTUP_HOME=/usr/local/rustup CARGO_HOME=/usr/local/cargo PATH=/usr/local/cargo/bin:$PATH

mkdir -p /src && tar -xzf /eb-src.tar.gz -C /src
mkdir -p /src/.cargo /example/.cargo
printf '[source.crates-io]\nreplace-with = "vendored-sources"\n\n[source.vendored-sources]\ndirectory = "/vendor-crates"\n' > /src/.cargo/config.toml
cp /src/.cargo/config.toml /example/.cargo/config.toml
tar -xzf /example-src.tar.gz -C /example

echo "== toolchain =="
rustc --version
cargo --version
echo "  glibc $(ldd --version | head -1)"
echo "  gtk   $(pkg-config --modversion gtk+-3.0)"

# Full output goes to a log: a cargo error buried more than ~25 lines from the
# end is invisible in the tail, and this file is the only place the Linux build
# gets compiled (the macOS loop never touches the Linux-only modules).
echo "== host =="
cd /src
cargo build --release --bin evobuddy > /compile-host.log 2>&1 || {
  echo "  host build FAILED — errors:"; grep -E '^(error|warning: unused)' -A 6 /compile-host.log | tail -60
  exit 1; }
tail -12 /compile-host.log
ls -la /src/target/release/evobuddy

echo "== plugin example =="
cd /example
cargo build --release > /compile-example.log 2>&1 || {
  echo "  example build FAILED — errors:"; grep -E '^(error|warning: unused)' -A 6 /compile-example.log | tail -60
  exit 1; }
tail -8 /compile-example.log
ls -la /example/target/release/evobuddy-ext-workbench-example
echo "COMPILE_DONE"
