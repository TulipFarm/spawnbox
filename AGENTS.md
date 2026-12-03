# Spawnbox — Agent Guide

`CLAUDE.md` symlinks `AGENTS.md` — always edit `AGENTS.md`.

Open-source (Apache-2.0), self-hosted microVM sandbox runtime in Rust (edition 2024). Firecracker is the default runtime target (Linux `x86_64`). Full design: [ARCHITECTURE.md](ARCHITECTURE.md).

## Architectural Invariants

1. **Strictly open-source & self-hosted:** Apache-2.0 (third-party code keeps its own licenses). Never introduce private components, paid tiers, or a required hosted control plane; never reference internal tickets or private repos.
2. **Accurate docs only:** keep [README.md](README.md) capabilities and limitations faithful to what is implemented — never describe unbuilt features as live.
3. **Sandbox testing safety:** real Firecracker tests require a dedicated Linux KVM host (never substitute mocks as proof of VM boot). Never run untrusted sandbox workloads on personal or production machines. Run one test process at a time against shared local state.
4. **Gated `unsafe`:** workspace lints deny `unsafe_op_in_unsafe_fn` and `clippy::undocumented_unsafe_blocks`. Every `unsafe` block must carry a single-line `// SAFETY:` comment.
5. **No code comments:** `python3 scripts/check-comments.py` (`scripts/comment-ratchet.json`) bans non-directive comments across `.rs`, `.sh`, `.py`, `.ts`, `.js`, `.mjs`. Keep only shebangs and compiler/linter directives (`// SAFETY:`, `# shellcheck`, `# noqa`, `@ts-expect-error`). Record architectural decisions in `docs/adr/`.
6. **Pinned toolchain & lockfile:** use [`rust-toolchain.toml`](rust-toolchain.toml) (`1.100.0`); commit `Cargo.lock` with dependency changes; avoid prereleases unless explicitly requested.

## Repository Layout

```
crates/
  spawn-api/       Control/API layer
  spawn-node/      Node daemon managing microVMs
  spawn-guest/     Guest agent running inside microVMs
  spawn-egress/    Network egress policy enforcement
  spawn-proto/     Shared protocol definitions
  spawn-bench/     Sandbox benchmarks
  spawnbox/        Official async Rust SDK (`spawnbox` on crates.io)
  spawnbox-cli/    CLI client
guest/, templates/ Guest rootfs/kernel setup & sandbox templates
deploy/, scripts/  Deployment manifests, helper scripts, `check-comments.py`
site/              Documentation/project site
```

## Commands

```sh
cargo fmt --all -- --check
python3 scripts/check-comments.py
cargo clippy --workspace --all-targets --locked -- -D warnings
cargo test --workspace --locked
```

Run formatting, Clippy, comment check, and focused tests before opening a PR. Release from the repo root via `pnpm release`, `pnpm release:sdk:rust`, `pnpm release:sdk:ts`, `pnpm release:sdk:python`, or `pnpm release:sdks` (SDK commands support `--dry-run`).
