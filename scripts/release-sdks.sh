#!/usr/bin/env bash
set -euo pipefail

cd "$(dirname "$0")/.."

args=()

for arg in "$@"; do
  case "$arg" in
    --) ;;
    --dry-run) args+=("--dry-run") ;;
    -y | --yes) args+=("--yes") ;;
    -h | --help)
      cat <<USAGE
Usage: scripts/release-sdks.sh [--dry-run] [--yes]

Runs the Rust (spawnbox), TypeScript (@tulipfarm/spawnbox), and Python (spawnbox-sdk) SDK releases.
USAGE
      exit 0
      ;;
    *)
      echo "Unknown argument: $arg" >&2
      exit 2
      ;;
  esac
done

./scripts/release-sdk-rust.sh "${args[@]}"
./scripts/release-sdk-ts.sh "${args[@]}"
./scripts/release-sdk-python.sh "${args[@]}"
