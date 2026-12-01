#!/usr/bin/env bash
set -euo pipefail

SUITE="trixie"
MIRROR="https://deb.debian.org/debian"
PACKAGES="bash,ca-certificates,coreutils,curl,git,iproute2,libatomic1,openssh-client,procps,sudo"

NODE_VERSION="26.13.1"
NODE_SHA256="5c063e46bab0fbc1c17cc445d7ff129cbdcd0471be6ed83b6ab864f8143bc864"
PYTHON_VERSION="3.15.2"
PYTHON_BUILD="20261110"
PYTHON_SHA256="ad23d1b73fac26440b0306ae06911031344c49a90ec19716c8362e7fa40cae43"

guest_bin="${1:?usage: build.sh <spawn-guest-binary> <out.ext4>}"
out="${2:?usage: build.sh <spawn-guest-binary> <out.ext4>}"

root="$(mktemp -d)"
downloads="$(mktemp -d)"
trap 'sudo rm -rf "$root" "$downloads"' EXIT

arch="${SPAWNBOX_ARCH:-$(uname -m)}"
case "$arch" in
  x86_64|amd64)
    deb_arch="amd64"
    node_arch="x64"
    py_arch="x86_64"
    node_sha="$NODE_SHA256"
    py_sha="$PYTHON_SHA256"
    ;;
  aarch64|arm64)
    deb_arch="arm64"
    node_arch="arm64"
    py_arch="aarch64"
    node_sha="${NODE_SHA256_ARM64:-}"
    py_sha="${PYTHON_SHA256_ARM64:-}"
    echo "warning: building experimental ARM64 rootfs (untested on KVM hardware)" >&2
    ;;
  *)
    echo "unsupported arch: $arch" >&2
    exit 1
    ;;
esac

fetch() {
  curl -fsSL --retry 3 -o "$downloads/$3" "$1"
  if [[ -n "$2" ]]; then
    echo "$2  $downloads/$3" | sha256sum -c --quiet
  elif [[ "${SPAWNBOX_ALLOW_UNVERIFIED:-0}" == "1" ]]; then
    echo "warning: skipping sha256 verification for $3 because SPAWNBOX_ALLOW_UNVERIFIED=1" >&2
  else
    echo "error: missing sha256 checksum for $3 on ${arch} (set NODE_SHA256_ARM64/PYTHON_SHA256_ARM64 or SPAWNBOX_ALLOW_UNVERIFIED=1)" >&2
    exit 1
  fi
}

sudo debootstrap --arch="$deb_arch" --variant=minbase --include="$PACKAGES" "$SUITE" "$root" "$MIRROR"
sudo install -D -m 0755 "$guest_bin" "$root/usr/local/bin/spawn-guest"

fetch "https://nodejs.org/dist/v${NODE_VERSION}/node-v${NODE_VERSION}-linux-${node_arch}.tar.xz" "$node_sha" node.tar.xz
sudo tar -xJf "$downloads/node.tar.xz" -C "$root/usr/local" --strip-components=1 --no-same-owner \
  --exclude='*/CHANGELOG.md' --exclude='*/LICENSE' --exclude='*/README.md'

fetch "https://github.com/astral-sh/python-build-standalone/releases/download/${PYTHON_BUILD}/cpython-${PYTHON_VERSION}+${PYTHON_BUILD}-${py_arch}-unknown-linux-gnu-install_only_stripped.tar.gz" \
  "$py_sha" python.tar.gz
sudo tar -xzf "$downloads/python.tar.gz" -C "$root/usr/local" --strip-components=1 --no-same-owner
for link in python:python3 pip:pip3; do
  [[ -e "$root/usr/local/bin/${link%%:*}" ]] || sudo ln -s "${link#*:}" "$root/usr/local/bin/${link%%:*}"
done
sudo chroot "$root" node --version
sudo chroot "$root" python3 --version
echo "spawnbox" | sudo tee "$root/etc/hostname" >/dev/null

sudo chroot "$root" useradd --create-home --uid 1000 --shell /bin/bash user
echo "user ALL=(ALL) NOPASSWD:ALL" | sudo tee "$root/etc/sudoers.d/user" >/dev/null
sudo chmod 0440 "$root/etc/sudoers.d/user"
sudo install -d -o 1000 -g 1000 "$root/workspace"

sudo install -d "$root/spawn/upper" "$root/spawn/layer" "$root/spawn/newroot" "$root/spawn/oldroot" \
  "$root/spawn/vol/0" "$root/spawn/vol/1" "$root/spawn/vol/2" "$root/spawn/vol/3"

echo "nameserver 172.16.0.1" | sudo tee "$root/etc/resolv.conf" >/dev/null
printf '127.0.0.1 localhost\n' | sudo tee "$root/etc/hosts" >/dev/null
sudo rm -rf "$root"/var/cache/apt/archives/*.deb "$root"/var/lib/apt/lists/*

used_mib="$(sudo du -sm "$root" | cut -f1)"
size_mib=$(( used_mib * 5 / 4 + 64 ))
rm -f "$out"
sudo mkfs.ext4 -q -F -L spawnbox-root -d "$root" "$out" "${size_mib}M"
sudo chown "$(id -u):$(id -g)" "$out"
echo "built $out (${size_mib} MiB)"
