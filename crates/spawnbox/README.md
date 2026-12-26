# spawnbox

Official async Rust HTTP client SDK for the self-hosted [Spawnbox](https://github.com/TulipFarm/spawnbox) microVM sandbox runtime.

## Requirements

- Rust edition 2024 (workspace MSRV `1.100.0`)
- A Tokio runtime (`tokio`)
- A running [Spawnbox](https://github.com/TulipFarm/spawnbox) server

## Install

```sh
cargo add spawnbox
```

## Quick start

```rust,no_run
use std::time::Duration;
use serde_json::json;
use spawnbox::{ForwardClient, Method, SpawnboxClient};

#[tokio::main]
async fn main() -> spawnbox::Result<()> {
    let base_url = std::env::var("SPAWNBOX_URL").unwrap_or_else(|_| "http://127.0.0.1:8080".into());
    let api_key = std::env::var("SPAWNBOX_API_KEY").unwrap_or_default();
    let client = SpawnboxClient::new(base_url, api_key)?;

    client.ensure_tenant("default", None).await?;
    client
        .ensure_template(
            "python-dev",
            &json!({ "name": "python-dev", "base": "base" }),
            Duration::from_secs(2),
            60,
        )
        .await?;

    let sandbox = client
        .create_sandbox(&json!({ "template": "python-dev" }))
        .await?;
    let sandbox_id = sandbox["id"].as_str().unwrap();

    let exec_result = client
        .exec(sandbox_id, &json!({ "cmd": ["python3", "--version"] }))
        .await?;
    println!("{exec_result}");

    let forward = ForwardClient::new("http://127.0.0.1:8082", Some("fwd_key".into()))?;
    let resp = forward
        .request(Method::GET, sandbox_id, 8000, "/events")
        .header("Accept", "text/event-stream")
        .send()
        .await?;
    println!("forward status: {}", resp.status());

    client.delete_sandbox(sandbox_id).await?;
    Ok(())
}
```

## Configuration & environment variables

- `SpawnboxClient::new(base_url, api_key)` validates the `http`/`https` URL, strips trailing slashes, and appends `/v1` if not already present. When `api_key` is non-empty it is sent as `Authorization: Bearer <api_key>`.
- `SpawnboxClient::with_max_retries(max_retries)` overrides the default retry limit (`8`). Transient responses (`429`, `502`, `503`, `504`) are retried automatically, honoring `Retry-After` (in seconds) or falling back to exponential backoff (`100ms` base, `10s` cap, plus up to `50ms` jitter).
- `ForwardClient::new(forward_url, forward_api_key)` validates the forwarder URL and sends `x-spawnbox-target: <sandbox_id>:<port>` (plus `x-spawnbox-key` when `forward_api_key` is `Some` and non-empty).
- Neither client reads environment variables automatically; pass values such as `SPAWNBOX_URL` and `SPAWNBOX_API_KEY` from `std::env::var`.

## API reference

### `SpawnboxClient` — resource helpers

| Method | Signature | Description |
| --- | --- | --- |
| `base_url` | `(&self) -> &str` | Normalized `/v1` API base URL |
| `ensure_tenant` | `(&self, tenant: &str, quotas: Option<Value>) -> Result<()>` | Ensure a tenant exists (creates if missing, ignores `409`) |
| `ensure_template` | `(&self, name: &str, spec: &Value, poll_interval: Duration, max_polls: usize) -> Result<String>` | Return ready build ID, or create template and poll until `ready` |
| `upsert_secret` | `(&self, name: &str, spec: &Value, auth_override: Option<&str>) -> Result<()>` | `POST /secrets`, falling back to `PATCH /secrets/{name}` on `409` |
| `create_sandbox` | `(&self, spec: &Value) -> Result<Value>` | Create a sandbox (`POST /sandboxes`) |
| `get_sandbox` | `(&self, sandbox_id: &str) -> Result<Option<Value>>` | Fetch a sandbox, or `Ok(None)` on `404` |
| `list_sandboxes` | `(&self) -> Result<Vec<Value>>` | List sandboxes (`GET /sandboxes`) |
| `delete_sandbox` | `(&self, sandbox_id: &str) -> Result<bool>` | Delete a sandbox (`Ok(false)` on `404`) |
| `exec` | `(&self, sandbox_id: &str, spec: &Value) -> Result<Value>` | Execute a command (`POST /sandboxes/{id}/exec`) |
| `start_job` | `(&self, sandbox_id: &str, spec: &Value) -> Result<Value>` | Start a background job. A repeat with the same `id` and fields gives the same job; without `id`, the client makes one |
| `list_jobs` | `(&self, sandbox_id: &str) -> Result<Option<Vec<Value>>>` | List the jobs of a sandbox (`Ok(None)` on `404`) |
| `get_job` | `(&self, sandbox_id: &str, job_id: &str) -> Result<Option<Value>>` | Fetch a job (`Ok(None)` on `404`) |
| `cancel_job` | `(&self, sandbox_id: &str, job_id: &str) -> Result<Option<Value>>` | Stop a job (`Ok(None)` on `404`) |
| `job_output` | `(&self, sandbox_id: &str, job_id: &str, stream: JobStream, offset: u64, wait_s: u32) -> Result<Option<JobOutput>>` | Read up to 1 MiB of output, and wait up to `wait_s` seconds for it |
| `upload_archive` | `(&self, sandbox_id: &str, remote_path: &str, tar_zst: Bytes, user: Option<&str>, auth_override: Option<&str>) -> Result<Value>` | Upload and extract a `.tar.zst` archive (`PUT /sandboxes/{id}/files:archive`) |
| `download_archive` | `(&self, sandbox_id: &str, remote_path: &str, user: Option<&str>, auth_override: Option<&str>) -> Result<Option<Bytes>>` | Download a `.tar.zst` archive (`Ok(None)` on `404`) |

```rust,no_run
use bytes::Bytes;
use serde_json::json;
use spawnbox::SpawnboxClient;

async fn archives_and_secrets(client: &SpawnboxClient, sandbox_id: &str, tar_zst: Bytes) -> spawnbox::Result<()> {
    client
        .upsert_secret("API_TOKEN", &json!({ "name": "API_TOKEN", "value": "secret" }), None)
        .await?;

    let summary = client
        .upload_archive(sandbox_id, "/workspace", tar_zst, None, None)
        .await?;
    println!("{summary}");

    if let Some(archive) = client.download_archive(sandbox_id, "/workspace", None, None).await? {
        println!("downloaded {} bytes", archive.len());
    }
    Ok(())
}
```

### `SpawnboxClient` — low-level HTTP methods

For any `/v1` endpoint not wrapped by a helper (such as files, snapshots, forks, pause/resume, ports, services, volumes, or events), use the low-level methods. Every method maps `404` to `Ok(None)` (or `Ok(false)` for `delete`), supports an optional `auth_override: Option<&str>`, and applies the same retry policy.

| Method | Signature |
| --- | --- |
| `call` | `(&self, method: Method, path: &str, body: Option<Bytes>, content_type: Option<&str>, auth_override: Option<&str>) -> Result<Option<Response>>` |
| `get_json` | `(&self, path: &str, auth_override: Option<&str>) -> Result<Option<Value>>` |
| `send_json` | `(&self, method: Method, path: &str, body: &impl Serialize, auth_override: Option<&str>) -> Result<Option<Value>>` |
| `post_json` | `(&self, path: &str, body: &impl Serialize, auth_override: Option<&str>) -> Result<Option<Value>>` |
| `put_json` | `(&self, path: &str, body: &impl Serialize, auth_override: Option<&str>) -> Result<Option<Value>>` |
| `patch_json` | `(&self, path: &str, body: &impl Serialize, auth_override: Option<&str>) -> Result<Option<Value>>` |
| `delete` | `(&self, path: &str, auth_override: Option<&str>) -> Result<bool>` |

Use `spawnbox::encode_path_segment` when interpolating user-supplied identifiers into paths:

```rust,no_run
use serde_json::json;
use spawnbox::{SpawnboxClient, encode_path_segment};

async fn snapshot(client: &SpawnboxClient, sandbox_id: &str) -> spawnbox::Result<()> {
    let path = format!("/sandboxes/{}:snapshot", encode_path_segment(sandbox_id));
    let res = client.post_json(&path, &json!({ "name": "checkpoint-1" }), None).await?;
    println!("{res:?}");
    Ok(())
}
```

### `ForwardClient` & re-exports

`spawnbox` re-exports `reqwest::{Method, RequestBuilder, Response}`. `ForwardClient` builds streaming `reqwest::RequestBuilder` calls (including SSE) targeting a sandbox port through the Spawnbox forwarder:

- `ForwardClient::new(forward_url: impl AsRef<str>, forward_api_key: Option<String>) -> Result<Self>`
- `ForwardClient::forward_url(&self) -> &str`
- `ForwardClient::request(&self, method: Method, sandbox_id: &str, port: u16, path: &str) -> RequestBuilder`

## Error handling

All fallible methods return `spawnbox::Result<T>` (`std::result::Result<T, SpawnboxError>`). `SpawnboxError` variants:

- `SpawnboxError::InvalidUrl(String)` — malformed URL, missing host, or non-`http`/`https` scheme
- `SpawnboxError::Http(reqwest::Error)` — transport or response-body error
- `SpawnboxError::Json(serde_json::Error)` — JSON serialization/deserialization error
- `SpawnboxError::Api { status, code, message }` — non-2xx API response (other than `404` mapped to `None`/`false`)
- `SpawnboxError::TemplateBuildFailed { template, state }` — template build entered a terminal non-`ready` state
- `SpawnboxError::Timeout(String)` — `ensure_template` exceeded `max_polls`

```rust,no_run
use spawnbox::{SpawnboxClient, SpawnboxError};

async fn inspect(client: &SpawnboxClient, id: &str) {
    match client.get_sandbox(id).await {
        Ok(Some(sb)) => println!("found: {sb}"),
        Ok(None) => println!("not found"),
        Err(SpawnboxError::Api { status, code, message }) => {
            eprintln!("API error {status} ({code}): {message}");
        }
        Err(err) => eprintln!("request failed: {err}"),
    }
}
```

## Documentation & license

- API docs: [docs.rs/spawnbox](https://docs.rs/spawnbox)
- Spawnbox server & API reference: [github.com/TulipFarm/spawnbox](https://github.com/TulipFarm/spawnbox)
- License: [MIT](https://github.com/TulipFarm/spawnbox/blob/main/LICENSE)

---

## More from TulipFarm

<p align="center">
  <a href="https://tulipfarm.ai">
    <picture>
      <source media="(prefers-color-scheme: dark)" srcset="https://tulipfarm.ai/banners/tulipfarm-readme-footer-dark.svg" />
      <img src="https://tulipfarm.ai/banners/tulipfarm-readme-footer.svg" alt="TulipFarm — Build and run business operations with agents" width="100%" />
    </picture>
  </a>
</p>

| Project | Description |
| --- | --- |
| [**TulipFarm**](https://github.com/TulipFarm/tulipfarm) | Open-source workspace for business operations with agents, records, knowledge & workflows |
| [**Spawnbox**](https://github.com/TulipFarm/spawnbox) | Self-hosted microVM sandboxes (Firecracker & gVisor) for AI agents, written in Rust |
| [**Huntsman**](https://github.com/TulipFarm/huntsman) | Self-hosted Go + Lightpanda web scraper with Firecrawl-compatible API & MCP server |
| [**Keep**](https://github.com/TulipFarm/keep) | Open-source memory and knowledge server for AI agents, written in Rust |
| [**Sprõut**](https://github.com/TulipFarm/sprout) | Accessible React 19 + Base UI + Tailwind CSS 4 component library |
