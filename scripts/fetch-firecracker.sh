#!/usr/bin/env bash
set -euo pipefail

FIRECRACKER_VERSION="v1.17.0"
arch="${SPAWNBOX_ARCH:-$(uname -m)}"
case "$arch" in
  x86_64|amd64) arch="x86_64" ;;
  aarch64|arm64) arch="aarch64" ;;
  *) echo "unsupported arch: $arch" >&2; exit 1 ;;
esac

dest="${1:?usage: fetch-firecracker.sh <dest-dir>}"
mkdir -p "$dest"
cd "$dest"

if [[ ! -x firecracker ]]; then
  base="https://github.com/firecracker-microvm/firecracker/releases/download/${FIRECRACKER_VERSION}"
  tarball="firecracker-${FIRECRACKER_VERSION}-${arch}.tgz"
  curl -fsSLO "${base}/${tarball}"
  curl -fsSLO "${base}/${tarball}.sha256.txt"
  sha256sum -c "${tarball}.sha256.txt"
  tar -xzf "$tarball"
  release="release-${FIRECRACKER_VERSION}-${arch}"
  install -m 0755 "${release}/firecracker-${FIRECRACKER_VERSION}-${arch}" firecracker
  install -m 0755 "${release}/jailer-${FIRECRACKER_VERSION}-${arch}" jailer
  rm -rf "$tarball" "${tarball}.sha256.txt" "$release"
fi

./firecracker --version | head -1
