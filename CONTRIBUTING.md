# Contributing

Spawnbox is in M2. Keep changes small. The README describes what is
implemented.

## Local checks

Run these commands from the repository root before submitting a change:

```sh
cargo fmt --all -- --check
cargo clippy --workspace --all-targets --locked -- -D warnings
cargo test --workspace --locked
```

The guest agent ships as a static musl binary. If you change it, also run:

```sh
cargo clippy -p spawn-guest --all-targets --locked --target x86_64-unknown-linux-musl -- -D warnings
```

If you change the database, `deploy/backup.sh` or `spawn-api check-data`,
also run the `spawn-api` tests on Linux against Postgres, with a backup and
restore round trip, as the CI `postgres` job does. They need
`postgresql-client` of the server's major version or newer, `gnupg` and
`sqlite3`:

```sh
cargo build -p spawn-api --locked
SPAWNBOX_TEST_DATABASE_URL=postgres://postgres:password@localhost:5432/postgres \
SPAWNBOX_TEST_BACKUP=1 SPAWNBOX_TEST_API_BIN="$PWD/target/debug/spawn-api" \
  cargo test -p spawn-api --locked
```

Each test uses its own schema, and the round trip its own database.

`spawn-api`, `spawn-node` and the `spawn-egress` proxy only build their VM
and network code on Linux, so lint them on Linux too. If you change them,
run `scripts/m1-smoke.sh` on a KVM host with internet access (its egress
checks reach example.com, postman-echo.com, httpbin.org and github.com); if
you change `spawn-node` or the guest, also run `scripts/m0.sh`. If you
change `deploy/install.sh`, run it on a test host, run it again (upgrade),
then run it with `--uninstall` and `--purge`. Test both ways it runs: from
a source checkout, and from a release bundle (run `release.yml` by hand to
get one). Do not run the smoke test
while the installed service runs: they share the host's nftables table.
The smoke test needs `openssl` for its HTTPS checks. If you change how a
fleet places or starts sandboxes, also run `scripts/fleet_smoke.py` on two
hosts. If you change how builds are kept or made again, also run
`scripts/upgrade_smoke.py` from the last release to your build, with each
backend.

Add focused tests for changed behavior. Do not treat a macOS test pass or a
successful `doctor` run as proof that Firecracker works. Real VM tests must
run on a dedicated Linux KVM host and clean up only resources they created.

To make a release, set `version` in `Cargo.toml`, merge, then push a tag
such as `v0.4.0`. `.github/workflows/release.yml` builds the bundle and
publishes it; `install.sh` installs the latest release.

Never use production credentials or personal data in sandbox tests.
Do not add private infrastructure, secrets, or paid-service dependencies.

Unless explicitly stated otherwise, contributions to Spawnbox's own code
are provided under the project's MIT license.
