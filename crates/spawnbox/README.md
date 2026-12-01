# spawnbox

Official async Rust HTTP client SDK for the self-hosted [Spawnbox](https://github.com/TulipFarm/spawnbox) microVM sandbox runtime.

## Installation

```sh
cargo add spawnbox
```

Requires Rust `1.85+` (MSRV pinned to `1.100.0` in the workspace) and a Tokio runtime.

## Features

- **`SpawnboxClient`**: async HTTP client for `/v1` APIs with automatic retries on transient errors (`429`, `502`, `503`, `504`, honoring `Retry-After`) and `404`-to-`Option::None` mapping.
- **Full resource helpers**: `ensure_tenant`, `ensure_template` (create + poll until ready), `upsert_secret` (create + `409` PATCH fallback), `create_sandbox`, `get_sandbox`, `list_sandboxes`, `exec`, `delete_sandbox`, and more.
- **`ForwardClient`**: low-latency streaming HTTP forwarding to sandbox ports via the Spawnbox edge/forwarder (`x-spawnbox-target` and `x-spawnbox-key`), including Server-Sent Events (SSE).

## Quickstart

```rust,no_run
use std::time::Duration;
use serde_json::json;
use spawnbox::{ForwardClient, Method, SpawnboxClient};

#[tokio::main]
async fn main() -> spawnbox::Result<()> {
    let client = SpawnboxClient::new("http://127.0.0.1:8080", "sbx_api_key")?;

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

## Documentation & License

- API docs: [docs.rs/spawnbox](https://docs.rs/spawnbox)
- Spawnbox server & API reference: [github.com/TulipFarm/spawnbox](https://github.com/TulipFarm/spawnbox)
- License: [Apache-2.0](https://github.com/TulipFarm/spawnbox/blob/main/LICENSE)
