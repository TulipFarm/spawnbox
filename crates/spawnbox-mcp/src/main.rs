mod protocol;
mod tools;

use std::sync::Arc;

use anyhow::Result;
use clap::Parser;
use spawnbox::SpawnboxClient;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

#[derive(Parser)]
#[command(
    name = "spawnbox-mcp",
    version,
    about = "MCP stdio server for Spawnbox"
)]
struct Args {
    #[arg(long, env = "SPAWNBOX_URL", default_value = "http://127.0.0.1:8080")]
    url: String,

    #[arg(long, env = "SPAWNBOX_API_KEY", default_value = "")]
    api_key: String,
}

#[tokio::main]
async fn main() -> Result<()> {
    let args = Args::parse();
    let client = Arc::new(SpawnboxClient::new(&args.url, &args.api_key)?);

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
