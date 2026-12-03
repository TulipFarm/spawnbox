#!/usr/bin/env bash
set -euo pipefail

repo=TulipFarm/spawnbox
version=""
yes=false

usage() {
  cat <<USAGE
Usage: scripts/release.sh [X.Y.Z] [--yes]

Tags origin/main with vX.Y.Z (defaulting to the workspace Cargo.toml version)
and pushes the tag to trigger the GitHub Actions Release workflow.
USAGE
}

for arg in "$@"; do
  case "$arg" in
    --) ;;
    v[0-9]* | [0-9]*)
      version=${arg#v}
      [[ $version =~ ^[0-9]+\.[0-9]+\.[0-9]+$ ]] || { echo "Version $arg is not X.Y.Z." >&2; exit 2; }
      ;;
    -y | --yes) yes=true ;;
    -h | --help) usage; exit 0 ;;
    *) usage >&2; exit 2 ;;
  esac
done

command -v gh >/dev/null || { echo "Install the GitHub CLI: https://cli.github.com" >&2; exit 1; }
gh auth status --hostname github.com >/dev/null 2>&1 || { echo "Run gh auth login first." >&2; exit 1; }

if [ -n "$(git status --porcelain)" ]; then
  echo "Working tree is not clean. Commit or stash changes before releasing." >&2
  exit 1
fi

remote=$(git remote -v | awk -v r="$repo" '{ u = tolower($2); sub(/\.git$/, "", u) }
  $3 == "(fetch)" && (u ~ ("[/:]" tolower(r) "$")) { print $1; exit }')
[ -n "$remote" ] || { echo "No git remote points at $repo." >&2; exit 1; }
git fetch --quiet --tags "$remote" main

head=$(git rev-parse HEAD)
main_sha=$(git rev-parse "$remote/main")
if [ "$head" != "$main_sha" ]; then
  echo "HEAD (${head:0:7}) does not match ${remote}/main (${main_sha:0:7}). Check out main first." >&2
  exit 1
fi

if [ -z "$version" ]; then
  version=$(awk '/^\[workspace\.package\]/{in_pkg=1; next} /^\[/{in_pkg=0} in_pkg && /^version = /{gsub(/"/, "", $3); print $3; exit}' Cargo.toml)
fi
[ -n "$version" ] || { echo "Could not read workspace version from Cargo.toml." >&2; exit 1; }
tag="v${version}"

if git rev-parse -q --verify "refs/tags/${tag}" >/dev/null; then
  echo "Tag ${tag} already exists." >&2
  exit 1
fi

code=$(git log -1 --format=%H --invert-grep --grep='^chore(release):' "$head")
ci=$(gh run list --repo "$repo" --workflow ci.yml --commit "$code" --json status,conclusion \
  --jq 'if any(.[]; .conclusion == "success") then "success"
        elif any(.[]; .status != "completed") then "running"
        else "failed" end')
case "$ci" in
  success) ;;
  running) echo "CI is still running on ${code:0:7}. Try again when it passes." >&2; exit 1 ;;
  *) echo "CI has not passed on ${code:0:7}: https://github.com/$repo/actions/workflows/ci.yml" >&2; exit 1 ;;
esac

echo "Releasing Spawnbox ${tag} from ${head:0:7}"

if ! $yes; then
  read -r -p "Push tag ${tag} to trigger the GitHub Release workflow? [y/N] " answer
  [[ $answer =~ ^[Yy]$ ]] || { echo "Cancelled."; exit 1; }
fi

git tag --annotate "$tag" --message "Spawnbox ${tag}"
git push "$remote" "refs/tags/${tag}"
echo "Pushed ${tag}: https://github.com/${repo}/actions/workflows/release.yml"
