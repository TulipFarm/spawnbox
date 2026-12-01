# AGENTS.md — Spawnbox

> Open-source (Apache-2.0), self-hosted microVM sandbox runtime written in Rust (edition 2024).
> Firecracker is the default runtime target (Linux `x86_64`), with gVisor as the planned fallback.
> See [ARCHITECTURE.md](ARCHITECTURE.md) for the full design.

## Project Scope & Hard Rules

1. **Stay strictly open-source and self-hosted.** Spawnbox's own code uses Apache-2.0; third-party
   code retains its own licenses. Do not introduce private components, paid tiers, managed hosting,
   or a hosted control plane as a requirement. Never reference internal tickets or private repos.
2. **Never describe planned features as implemented.** Keep [README.md](README.md) capabilities and
   limitations accurate to what is actually built.
3. **Safety for sandbox testing.**
   - Real Firecracker tests require a dedicated Linux KVM host. Never substitute mocked checks for
     evidence of a successful VM boot.
   - Never run untrusted sandbox workloads on a personal or production machine.
4. **Unsafe code is gated.** Workspace lints deny `unsafe_op_in_unsafe_fn` and
   `clippy::undocumented_unsafe_blocks`. Every `unsafe` block must carry a single-line `// SAFETY:`
   comment.
5. **No code comments.** Non-directive comments are banned across `.rs`, `.sh`, `.py`, `.ts`,
   `.js`, and `.mjs` files and enforced by `python3 scripts/check-comments.py` against
   `scripts/comment-ratchet.json`. Only shebangs (`#!`), compiler/linter directives
   (`// SAFETY:`, `# shellcheck`, `# noqa`, `# type: ignore`, `@ts-expect-error`, etc.) are
   permitted. Record non-obvious architectural decisions and invariants in `docs/adr/`.
6. **Pinned toolchain & lockfile.** Use the Rust toolchain pinned in
   [`rust-toolchain.toml`](rust-toolchain.toml) (`1.100.0`). Commit `Cargo.lock` with dependency
   changes; avoid prereleases unless explicitly requested.
7. **One test process at a time.** Do not run concurrent test suites against shared local state.

## Repository Layout

| Path                    | Purpose                                                  |
| ----------------------- | -------------------------------------------------------- |
| `crates/spawn-api`      | Control/API layer                                        |
| `crates/spawn-node`     | Node daemon managing microVMs                            |
| `crates/spawn-guest`    | Guest agent inside microVMs                              |
| `crates/spawn-egress`   | Network egress policy enforcement                        |
| `crates/spawn-proto`    | Shared protocol definitions                              |
| `crates/spawn-bench`    | Sandbox benchmarks                                       |
| `crates/spawnbox`       | Official async Rust SDK (`spawnbox` crate on crates.io)  |
| `crates/spawnbox-cli`   | CLI client                                               |
| `guest/`, `templates/`  | Guest rootfs/kernel setup and sandbox templates          |
| `deploy/`, `scripts/`   | Deployment manifests and helper scripts                  |
| `site/`                 | Documentation/project site                               |

## Commands & Verification

```sh
cargo fmt --all -- --check
python3 scripts/check-comments.py
cargo clippy --workspace --all-targets --locked -- -D warnings
cargo test --workspace --locked
```

Run formatting, Clippy, and focused tests for changed behavior before opening a pull request.
