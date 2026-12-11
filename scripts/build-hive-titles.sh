#!/usr/bin/env bash
# Build the static hive-titles helper for agent containers.
#
# Agent containers often have no cargo and no curl. Copy the binary to a path
# every agent container can read (for example a shared read-only mount).
# Do not commit the binary.
#
#   scripts/build-hive-titles.sh
#
# Needs rustup, the musl target, and musl-gcc (`musl-tools` on Debian/Ubuntu).
set -euo pipefail

cd "$(dirname "$0")/.."
target="x86_64-unknown-linux-musl"
# nostr's idna_adapter needs Cargo 1.85+ (edition 2024).
if cargo --version | grep -Eq 'cargo 1\.(8[5-9]|9[0-9]|[1-9][0-9]{2,})\.'; then
  cargo_bin=(cargo)
  rustup target add "$target"
else
  cargo_bin=(cargo +stable)
  rustup target add --toolchain stable "$target"
fi
export CC_x86_64_unknown_linux_musl="${CC_x86_64_unknown_linux_musl:-musl-gcc}"
"${cargo_bin[@]}" build --manifest-path hive-titles/Cargo.toml --release --target "$target" --bin hive-titles
bin="hive-titles/target/${target}/release/hive-titles"
# A nested package keeps its target dir under hive-titles/ unless CARGO_TARGET_DIR is set.
if [[ ! -f "$bin" && -f "target/${target}/release/hive-titles" ]]; then
  bin="target/${target}/release/hive-titles"
fi
echo "built $bin"
file "$bin"
ldd_out=$(ldd "$bin" 2>&1 || true)
if ! grep -Eq 'not a dynamic executable|statically linked' <<<"$ldd_out"; then
  echo "error: $bin is dynamically linked" >&2
  printf '%s\n' "$ldd_out" >&2
  exit 1
fi
printf '%s\n' "$ldd_out"
echo "static: file reports static-pie and ldd reports no dynamic libraries"
