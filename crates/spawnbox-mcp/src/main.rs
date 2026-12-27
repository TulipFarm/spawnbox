#![recursion_limit = "256"]

mod protocol;
mod tools;

use std::net::SocketAddr;
use std::sync::Arc;

use anyhow::{Context as _, Result};
use axum::extract::State;
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use clap::Parser;
use serde_json::Value;
use spawnbox::SpawnboxClient;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::TcpListener;

#[derive(Parser)]
#[command(
    name = "spawnbox-mcp",
    version,
    about = "MCP stdio and Streamable HTTP server for Spawnbox"
)]
struct Args {
    #[arg(long, env = "SPAWNBOX_URL", default_value = "http://127.0.0.1:8080")]
    url: String,

    #[arg(long, env = "SPAWNBOX_API_KEY", default_value = "")]
    api_key: String,

    #[arg(long, env = "SPAWNBOX_MCP_LISTEN")]
    listen: Option<SocketAddr>,

    #[arg(long, env = "SPAWNBOX_MCP_AUTH_TOKEN")]
    auth_token: Option<String>,
}

#[derive(Clone)]
struct HttpState {
    client: Arc<SpawnboxClient>,
    auth_token: Option<Arc<String>>,
}

fn router(state: HttpState) -> Router {
    Router::new()
        .route("/mcp", post(handle_mcp_http))
        .route("/healthz", get(|| async { "ok\n" }))
        .with_state(state)
}

async fn handle_mcp_http(
    State(state): State<HttpState>,
    headers: HeaderMap,
    body: String,
) -> Response {
    if let Some(expected) = &state.auth_token {
        let provided = headers
            .get(header::AUTHORIZATION)
            .and_then(|v| v.to_str().ok())
            .and_then(|v| v.strip_prefix("Bearer "));
        if provided != Some(expected.as_str()) {
            return (StatusCode::UNAUTHORIZED, "unauthorized\n").into_response();
        }
    }
    let trimmed = body.trim();
    if trimmed.is_empty() {
        return StatusCode::BAD_REQUEST.into_response();
    }
    match protocol::handle_line(trimmed, &state.client).await {
        Some(value) => Json::<Value>(value).into_response(),
        None => StatusCode::ACCEPTED.into_response(),
    }
}

#[tokio::main]
async fn main() -> Result<()> {
    let args = Args::parse();
    let client = Arc::new(SpawnboxClient::new(&args.url, &args.api_key)?);

    if let Some(addr) = args.listen {
        let state = HttpState {
            client,
            auth_token: args.auth_token.filter(|t| !t.is_empty()).map(Arc::new),
        };
        let listener = TcpListener::bind(addr)
            .await
            .with_context(|| format!("bind {addr}"))?;
        eprintln!("spawnbox-mcp listening on http://{addr}/mcp");
        axum::serve(listener, router(state)).await?;
        return Ok(());
    }

    let stdin = BufReader::new(tokio::io::stdin());
    let mut lines = stdin.lines();
    let mut stdout = tokio::io::stdout();

    while let Some(line) = lines.next_line().await? {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        if let Some(response) = protocol::handle_line(trimmed, &client).await {
            let mut bytes = serde_json::to_vec(&response)?;
            bytes.push(b'\n');
            stdout.write_all(&bytes).await?;
            stdout.flush().await?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_state(auth_token: Option<&str>) -> HttpState {
        HttpState {
            client: Arc::new(SpawnboxClient::new("http://127.0.0.1:9", "k").unwrap()),
            auth_token: auth_token.map(|t| Arc::new(t.to_owned())),
        }
    }

    #[tokio::test]
    async fn http_mcp_handles_initialize_and_auth() {
        let app = router(test_state(Some("secret-tok")));
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let client = reqwest::Client::new();
        let unauth = client
            .post(format!("http://{addr}/mcp"))
            .body(r#"{"jsonrpc":"2.0","id":1,"method":"ping"}"#)
            .send()
            .await
            .unwrap();
        assert_eq!(unauth.status(), reqwest::StatusCode::UNAUTHORIZED);

        let ok = client
            .post(format!("http://{addr}/mcp"))
            .bearer_auth("secret-tok")
            .header("content-type", "application/json")
            .body(r#"{"jsonrpc":"2.0","id":7,"method":"initialize","params":{}}"#)
            .send()
            .await
            .unwrap();
        assert_eq!(ok.status(), reqwest::StatusCode::OK);
        let body: Value = ok.json().await.unwrap();
        assert_eq!(body["id"], 7);
        assert_eq!(body["result"]["serverInfo"]["name"], "spawnbox-mcp");
    }
}
