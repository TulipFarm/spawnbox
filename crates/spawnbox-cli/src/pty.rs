use std::io::IsTerminal;
use std::sync::Arc;

use anyhow::{Context, Result, anyhow};
use futures_util::{SinkExt, StreamExt};
use serde_json::{Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::tungstenite::http::HeaderValue;
use tokio_tungstenite::tungstenite::{Error as WsError, Message};
use tokio_tungstenite::{
    Connector, MaybeTlsStream, WebSocketStream, connect_async_tls_with_config,
};

use crate::api::{Api, ApiError, seg};

type Socket = WebSocketStream<MaybeTlsStream<TcpStream>>;

pub struct Options<'a> {
    pub user: Option<&'a str>,
    pub cwd: Option<&'a str>,
    pub cmd: Option<&'a str>,
}

pub struct Attach {
    pub view: bool,
}

const DETACH: u8 = 0x1d;
const CTRL_C: u8 = 0x03;
const LEAVE_SCREEN: &[u8] =
    b"\x1b[?1047l\x1b[?1000l\x1b[?1002l\x1b[?1003l\x1b[?1006l\x1b[?2004l\x1b[?25h\x1b[m\r\n";

struct RawMode;

impl RawMode {
    fn enable() -> Result<Self> {
        crossterm::terminal::enable_raw_mode().context("set the terminal to raw mode")?;
        Ok(Self)
    }
}

impl Drop for RawMode {
    fn drop(&mut self) {
        let _ = crossterm::terminal::disable_raw_mode();
    }
}

pub async fn run(api: &Api, id: &str, options: &Options<'_>) -> Result<i32> {
    let (cols, rows) = size();
    let mut query = vec![("cols", cols.to_string()), ("rows", rows.to_string())];
    for (name, value) in [
        ("user", options.user),
        ("cwd", options.cwd),
        ("cmd", options.cmd),
    ] {
        query.extend(value.map(|value| (name, value.to_owned())));
    }
    let socket = connect(api, &format!("/v1/sandboxes/{}/pty", seg(id)), &query).await?;
    session(socket, None).await
}

pub async fn attach(api: &Api, id: &str, job: &str, attach: Attach) -> Result<i32> {
    let query = if attach.view {
        vec![("view", "true".to_owned())]
    } else if std::io::stdout().is_terminal() {
        let (cols, rows) = size();
        vec![("cols", cols.to_string()), ("rows", rows.to_string())]
    } else {
        Vec::new()
    };
    let path = format!("/v1/sandboxes/{}/jobs/{}/attach", seg(id), seg(job));
    let socket = connect(api, &path, &query).await?;
    session(socket, Some(attach)).await
}

pub fn size() -> (u16, u16) {
    crossterm::terminal::size().unwrap_or((80, 24))
}

async fn connect(api: &Api, path: &str, query: &[(&str, String)]) -> Result<Socket> {
    let mut url = url::Url::parse(&format!("{}{path}", api.base()))?;
    let secure = url.scheme() == "https";
    url.set_scheme(if secure { "wss" } else { "ws" })
        .map_err(|()| anyhow!("cannot make a WebSocket URL from {}", api.base()))?;
    if !query.is_empty() {
        url.query_pairs_mut().extend_pairs(query);
    }
    let mut request = url.as_str().into_client_request()?;
    let headers = request.headers_mut();
    headers.insert(
        "Authorization",
        HeaderValue::from_str(&format!("Bearer {}", api.key())).context("API key")?,
    );
    if let Some(step) = api.step() {
        headers.insert("X-Spawnbox-Step", HeaderValue::from_str(step)?);
    }
    let connector = if secure {
        use rustls_platform_verifier::ConfigVerifierExt;
        Some(Connector::Rustls(Arc::new(
            rustls::ClientConfig::with_platform_verifier()?,
        )))
    } else {
        None
    };
    match connect_async_tls_with_config(request, None, true, connector).await {
        Ok((socket, _)) => Ok(socket),
        Err(WsError::Http(response)) => {
            let status = response.status().as_u16();
            let body = response.body().clone().unwrap_or_default();
            let status = reqwest::StatusCode::from_u16(status)?;
            Err(ApiError::from_body(status, &body).into())
        }
        Err(error) => Err(error).with_context(|| format!("cannot reach {}", api.base())),
    }
}

async fn session(socket: Socket, attach: Option<Attach>) -> Result<i32> {
    let (mut sink, mut stream) = socket.split();
    let tty = std::io::stdin().is_terminal();
    let view = attach.as_ref().is_some_and(|attach| attach.view);
    let shows = std::io::stdout().is_terminal();

    let raw = if tty { Some(RawMode::enable()?) } else { None };
    let mut problem = None;
    let mut stdin = tokio::io::stdin();
    let mut stdout = tokio::io::stdout();
    let mut buf = vec![0u8; 16 * 1024];
    let mut stdin_open = tty || !view;
    let mut resized = resize_signal()?;

    loop {
        tokio::select! {
            message = stream.next() => {
                let message = match message {
                    Some(message) => message.context("the terminal connection broke")?,
                    None => return Err(closed(problem)),
                };
                match message {
                    Message::Binary(bytes) => {
                        stdout.write_all(&bytes).await?;
                        stdout.flush().await?;
                    }
                    Message::Text(text) => {
                        let value: Value = serde_json::from_str(&text).unwrap_or_default();
                        match value["type"].as_str() {
                            Some("exit") => {
                                let _ = sink.close().await;
                                drop(raw);
                                if value["timed_out"] == true {
                                    eprintln!("spawnbox: the job timed out");
                                }
                                return Ok(exit_code(&value));
                            }
                            Some("error") => {
                                problem = value["message"].as_str().map(str::to_owned);
                            }
                            Some("skipped") if !view && shows => {
                                sink.send(resize(size())).await?;
                            }
                            _ => {}
                        }
                    }
                    Message::Close(_) => return Err(closed(problem)),
                    _ => {}
                }
            }
            read = stdin.read(&mut buf), if stdin_open => {
                let n = read.context("read stdin")?;
                if n == 0 {
                    stdin_open = false;
                    continue;
                }
                let typed = &buf[..n];
                let leave = typed.iter().position(|byte| {
                    tty && attach.is_some() && (*byte == DETACH || (view && *byte == CTRL_C))
                });
                let typed = &typed[..leave.unwrap_or(n)];
                if !view && !typed.is_empty() {
                    sink.send(Message::binary(typed.to_vec())).await?;
                }
                if leave.is_some() {
                    let _ = sink.close().await;
                    if shows {
                        stdout.write_all(LEAVE_SCREEN).await?;
                        stdout.flush().await?;
                    }
                    drop(raw);
                    eprintln!("spawnbox: detached; the job continues");
                    return Ok(0);
                }
            }
            () = next_resize(&mut resized), if !view => {
                if let Ok(size) = crossterm::terminal::size() {
                    sink.send(resize(size)).await?;
                }
            }
        }
    }
}

fn resize((cols, rows): (u16, u16)) -> Message {
    Message::text(json!({"type": "resize", "cols": cols, "rows": rows}).to_string())
}

fn closed(problem: Option<String>) -> anyhow::Error {
    anyhow!(problem.unwrap_or_else(|| "the terminal closed without an exit status".to_owned()))
}

pub fn exit_code(exit: &Value) -> i32 {
    if let Some(code) = exit["exit_code"].as_i64() {
        return i32::try_from(code).unwrap_or(1);
    }
    exit["signal"]
        .as_i64()
        .and_then(|signal| i32::try_from(128 + signal).ok())
        .unwrap_or(1)
}

#[cfg(unix)]
type Resize = tokio::signal::unix::Signal;
#[cfg(not(unix))]
type Resize = ();

#[cfg(unix)]
fn resize_signal() -> Result<Resize> {
    use tokio::signal::unix::{SignalKind, signal};
    signal(SignalKind::window_change()).context("listen for terminal resizes")
}

#[cfg(not(unix))]
fn resize_signal() -> Result<Resize> {
    Ok(())
}

#[cfg(unix)]
async fn next_resize(signal: &mut Resize) {
    if signal.recv().await.is_none() {
        std::future::pending::<()>().await;
    }
}

#[cfg(not(unix))]
async fn next_resize(_: &mut Resize) {
    std::future::pending::<()>().await;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn exit_code_follows_shell_rules() {
        assert_eq!(exit_code(&json!({"exit_code": 3, "signal": null})), 3);
        assert_eq!(exit_code(&json!({"exit_code": null, "signal": 9})), 137);
        assert_eq!(exit_code(&json!({})), 1);
    }
}
