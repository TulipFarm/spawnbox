#!/usr/bin/env bash
set -euo pipefail

KERNEL_VERSION="6.18.60"
KERNEL_SHA256="3c2f44ef6acc021a7ad444d9a2e6ec1ef488ff09368793d0004a6080f69d621e"

arch="${SPAWNBOX_ARCH:-$(uname -m)}"
case "$arch" in
  x86_64|amd64)
    arch="x86_64"
    karch="x86_64"
    ktarget="vmlinux"
    kimage="vmlinux"
    BASE_CONFIG_URL="https://raw.githubusercontent.com/firecracker-microvm/firecracker/v1.17.0/resources/guest_configs/microvm-kernel-ci-x86_64-6.18.config"
    BASE_CONFIG_SHA256="ba22401a0c7292a4c024ebcd10a562d4a1f1bfd2faed671406d3b159c0cf5215"
    ;;
  aarch64|arm64)
    arch="aarch64"
    karch="arm64"
    ktarget="Image"
    kimage="arch/arm64/boot/Image"
    BASE_CONFIG_URL="https://raw.githubusercontent.com/firecracker-microvm/firecracker/v1.17.0/resources/guest_configs/microvm-kernel-ci-aarch64-6.18.config"
    BASE_CONFIG_SHA256="${BASE_CONFIG_SHA256_ARM64:-}"
    echo "warning: building experimental ARM64 Firecracker kernel (untested on KVM hardware)" >&2
    ;;
  *)
    echo "unsupported arch: $arch" >&2
    exit 1
    ;;
esac

REQUIRED=(
  VIRTIO_NET VIRTIO_BLK VIRTIO_VSOCKETS EXT4_FS TMPFS DEVTMPFS OVERLAY_FS
  CGROUPS MEMCG CGROUP_PIDS NAMESPACES USER_NS NET_NS PID_NS
  VETH BRIDGE NF_TABLES NFT_MASQ BRIDGE_NETFILTER
  SECCOMP SECCOMP_FILTER FUSE_FS VMGENID VIRTIO_BALLOON PAGE_REPORTING IP_PNP
)

out="${1:?usage: build.sh <out-vmlinux> [work-dir]}"
work="${2:-$HOME/.cache/spawnbox/kernel}"
here="$(cd "$(dirname "$0")" && pwd)"
out="$(realpath -m "$out")"
mkdir -p "$work"
cd "$work"

tarball="linux-${KERNEL_VERSION}.tar.xz"
if [[ ! -f "$tarball" ]]; then
  curl -fsSL -o "$tarball.part" "https://cdn.kernel.org/pub/linux/kernel/v6.x/${tarball}"
  echo "${KERNEL_SHA256}  $tarball.part" | sha256sum -c -
  mv "$tarball.part" "$tarball"
fi
curl -fsSL -o base.config "$BASE_CONFIG_URL"
if [[ -n "$BASE_CONFIG_SHA256" ]]; then
  echo "${BASE_CONFIG_SHA256}  base.config" | sha256sum -c -
elif [[ "${SPAWNBOX_ALLOW_UNVERIFIED:-0}" == "1" ]]; then
  echo "warning: skipping base.config sha256 verification because SPAWNBOX_ALLOW_UNVERIFIED=1" >&2
else
  echo "error: BASE_CONFIG_SHA256_ARM64 is required for ${arch} (or set SPAWNBOX_ALLOW_UNVERIFIED=1)" >&2
  exit 1
fi

src="linux-${KERNEL_VERSION}"
rm -rf "$src"
tar -xf "$tarball"
cd "$src"
cp ../base.config .config
ARCH="$karch" scripts/kconfig/merge_config.sh -m .config "$here/spawnbox.config" >/dev/null
make -s ARCH="$karch" olddefconfig

missing=()
for option in "${REQUIRED[@]}"; do
  grep -q "^CONFIG_${option}=y" .config || missing+=("$option")
done
if (( ${#missing[@]} )); then
  echo "kernel config is missing: ${missing[*]}" >&2
  exit 1
fi

make -s -j"$(nproc)" ARCH="$karch" "$ktarget"
install -D -m 0644 "$kimage" "$out"
echo "built $out (Linux ${KERNEL_VERSION}, ${arch})"
