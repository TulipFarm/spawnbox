#!/usr/bin/env bash
set -euo pipefail

out="${1:?usage: build-artifacts.sh <dir>}"
repo="$(cd "$(dirname "$0")/.." && pwd)"
cd "$repo"
mkdir -p "$out"

for tool in debootstrap mkfs.ext4 ip nft; do
  command -v "$tool" >/dev/null || { echo "missing tool: $tool" >&2; exit 1; }
done

arch="${SPAWNBOX_ARCH:-$(uname -m)}"
case "$arch" in
  x86_64|amd64) arch="x86_64" ;;
  aarch64|arm64) arch="aarch64" ;;
  *) echo "unsupported arch: $arch" >&2; exit 1 ;;
esac

export SPAWNBOX_ARCH="$arch"
guest_target="${arch}-unknown-linux-musl"
cargo build --release --locked -p spawn-guest --target "$guest_target"

scripts/fetch-firecracker.sh "$out/bin"
if [[ "$arch" == "x86_64" ]]; then
  scripts/fetch-gvisor.sh "$out/bin"
else
  echo "note: skipping gVisor fetch on experimental ${arch} build" >&2
fi

kernel="$out/vmlinux"
if [[ ! -f "$kernel" || guest/kernel/build.sh -nt "$kernel" || guest/kernel/spawnbox.config -nt "$kernel" ]]; then
  guest/kernel/build.sh "$kernel"
fi

guest_bin="target/${guest_target}/release/spawn-guest"
rootfs="$out/rootfs.ext4"
if [[ ! -f "$rootfs" || "$guest_bin" -nt "$rootfs" || guest/images/debian/build.sh -nt "$rootfs" ]]; then
  guest/images/debian/build.sh "$guest_bin" "$rootfs"
fi
