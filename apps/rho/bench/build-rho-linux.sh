#!/usr/bin/env bash
# Build static Linux rho binaries for Harbor task containers.
# Usage: build-rho-linux.sh [all|aarch64|x86_64]
set -euo pipefail

bench_dir="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
root="$(cd "$bench_dir/../../.." && pwd)"
out="$bench_dir/bin"
targets="${1:-all}"
mkdir -p "$out"

have_zig=0
if [[ "$(uname -s)" == "Darwin" ]]; then
  if [ -x /opt/homebrew/bin/zig ]; then
    PATH="/opt/homebrew/bin:$PATH"
  fi
  if command -v zig >/dev/null 2>&1 && cargo --list 2>/dev/null | grep -q zigbuild; then
    have_zig=1
  fi
fi

build_one() {
  local arch="$1" platform="$2" rust_target="$3"
  if [ "$have_zig" -eq 1 ]; then
    echo "building rho for $arch ($rust_target) with cargo-zigbuild"
    rustup target add "$rust_target" >/dev/null 2>&1 || true
    (cd "$root" && cargo zigbuild --locked --release -p rho --target "$rust_target")
    cp "$root/target/$rust_target/release/rho" "$out/rho-linux-$arch"
    chmod 755 "$out/rho-linux-$arch"
    return
  fi
  echo "building rho for $arch ($rust_target) on $platform"
  docker run --rm --platform "$platform" \
    -v "$root":/src -w /src \
    -v rho-bench-cargo-registry:/usr/local/cargo/registry \
    -e "RUST_TARGET=$rust_target" \
    -e "ARCH=$arch" \
    rust:1-bookworm bash -ec '
      set -euo pipefail
      apt-get update >/dev/null
      apt-get install -y --no-install-recommends musl-tools >/dev/null
      rustup target add "$RUST_TARGET" >/dev/null
      upper="$(printf "%s" "$RUST_TARGET" | tr "a-z-" "A-Z_")"
      export "CARGO_TARGET_${upper}_LINKER=musl-gcc"
      export "CC_${RUST_TARGET//-/_}=musl-gcc"
      cargo build --locked --release -p rho --target "$RUST_TARGET"
      cp "target/$RUST_TARGET/release/rho" "/src/apps/rho/bench/bin/rho-linux-$ARCH"
      chmod 755 "/src/apps/rho/bench/bin/rho-linux-$ARCH"
    '
}

case "$targets" in
  all)
    build_one aarch64 linux/arm64 aarch64-unknown-linux-musl
    build_one x86_64 linux/amd64 x86_64-unknown-linux-musl
    ;;
  aarch64)
    build_one aarch64 linux/arm64 aarch64-unknown-linux-musl
    ;;
  x86_64)
    build_one x86_64 linux/amd64 x86_64-unknown-linux-musl
    ;;
  *)
    echo "usage: $0 [all|aarch64|x86_64]" >&2
    exit 2
    ;;
esac

echo "built:"
ls -lh "$out"/rho-linux-*
