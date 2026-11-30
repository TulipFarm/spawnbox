# Changelog

All notable changes to `spawnbox` are documented in this file.

The format follows [Keep a Changelog](https://keepachangelog.com/en/1.1.0/),
and this crate adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [0.1.1] - 2026-11-30

### Fixed
- `ForwardClient::request` now sends the `x-spawnbox-target: <sandbox_id>:<port>` and `x-spawnbox-key` headers expected by `spawn-api`'s app-forward gateway.

## [0.1.0] - 2026-11-30

### Added
- `SpawnboxClient` async HTTP client for the Spawnbox control plane (`/v1`) with validated base URLs, bearer token authentication, typed `SpawnboxError`, automatic retries on `429`/`502`/`503`/`504` (`Retry-After` and jittered exponential backoff), and `404` -> `Ok(None)` lookups.
- High-level helpers for tenants (`ensure_tenant`), secrets (`upsert_secret`), templates (`ensure_template`), sandboxes (`create_sandbox`, `get_sandbox`, `list_sandboxes`, `delete_sandbox`), and command execution (`exec`).
- `ForwardClient` for streaming HTTP/SSE proxying through Spawnbox's app-forward listener with `x-spawnbox-target` and optional shared-secret headers.
- `encode_path_segment` helper for safe URL path construction.
