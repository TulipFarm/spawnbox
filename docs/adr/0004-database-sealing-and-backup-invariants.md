# ADR-0004: Database Sealing, Downgrade Protection, and Atomic Backups

## Context

`spawn-api` stores tenant secrets, sandbox environment variables, and CA keys sealed under `secrets.key` in SQLite or Postgres. Running an older binary against a newer database or taking an inconsistent backup under load can corrupt or leak sensitive state.

## Decision

1. **Sealed storage and downgrade guards (`crates/spawn-api/src/db.rs`, `reseal.rs`)**:
   - Columns holding sealed environment data were renamed from legacy `saved` layouts and Postgres installs a schema-version downgrade trigger so older binaries fail at startup instead of silently dropping sealed env or overwriting `schema_version` with a lower number.
   - SQLite enables `PRAGMA secure_delete = ON` so freed pages are zeroed and rewriting plaintext env into sealed form leaves no plaintext copy on disk.
   - If `secrets.key` is wrong on startup, sealed rows are left untouched rather than overwritten so restarting with the correct key recovers the sandbox intact.
2. **Atomic snapshot backups and lease-aware restore (`deploy/backup.sh`, `crates/spawn-api/src/check.rs`)**:
   - SQLite backups use `VACUUM INTO` (a single consistent read snapshot) rather than `sqlite3 .backup` (which restarts on every concurrent write under a busy server and can time out).
   - Postgres restores materialize the full SQL output before executing inside a single transaction (with `--force` dropping and recreating the schema in the same transaction so tables from a newer version do not survive beside an older `schema_version`).
   - Restoring into Postgres refuses while any primary holds the leader lease unless `--ignore-lease` is explicitly passed.

## Consequences

- Older binaries cannot corrupt sealed state on accidental downgrade.
- Live backups complete predictably under write load and restores are atomic and lease-safe.
