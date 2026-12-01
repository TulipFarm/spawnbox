#!/usr/bin/env bash
set -euo pipefail

work="${1:-$HOME/.cache/spawnbox/m0}"
artifacts="${SPAWNBOX_ARTIFACTS:-$HOME/.cache/spawnbox/artifacts}"
repo="$(cd "$(dirname "$0")/.." && pwd)"
cd "$repo"

scripts/build-artifacts.sh "$artifacts"
cargo build --release --locked -p spawn-bench

sudo target/release/spawn-bench m0 \
  --firecracker "$artifacts/bin/firecracker" \
  --jailer "$artifacts/bin/jailer" \
  --kernel "$artifacts/vmlinux" \
  --rootfs "$artifacts/rootfs.ext4" \
  --work-dir "$work/run" \
  "${@:2}"
