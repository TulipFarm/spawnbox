use std::sync::Arc;
use std::time::{Duration, Instant};

use axum::extract::rejection::QueryRejection;
use axum::extract::ws::{Message, WebSocket, WebSocketUpgrade};
use axum::extract::{Extension, Path, Query, State};
use axum::response::Response;
use serde::Deserialize;
use serde_json::{Value, json};
use spawn_proto::guest::v1::{JobStatus, PtySize};
use tokio::sync::mpsc;
use tokio::task::JoinSet;

use crate::events::Origin;
use crate::model::{ApiError, TtySize};
use crate::runtime::jobs::Attachment;
use crate::server::AppState;
use crate::terminal::{ClientMessage, error_frame, frame};

const REPLAY: u64 = 256 * 1024;
const WAIT_MS: u32 = 30_000;
const PING_EVERY: Duration = Duration::from_secs(30);
const SILENCE: Duration = Duration::from_secs(90);
const SEND_TIMEOUT: Duration = Duration::from_secs(30);
const MAX_MESSAGE: usize = 1 << 20;
const TYPED_AHEAD: usize = 16;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AttachQuery {
    offset: Option<u64>,
    cols: Option<u32>,
    rows: Option<u32>,
    #[serde(default)]
    pub view: bool,
    #[serde(rename = "session_token")]
    _session_token: Option<String>,
}

impl AttachQuery {
    fn size(&self) -> Result<Option<PtySize>, ApiError> {
        let size = match (self.cols, self.rows) {
            (None, None) => return Ok(None),
            (Some(cols), Some(rows)) => TtySize { cols, rows },
            _ => return Err(ApiError::invalid("cols and rows go together")),
        };
        if self.view {
            return Err(ApiError::invalid(
                "a viewer cannot change the size; leave out cols and rows",
            ));
        }
        size.check()?;
        Ok(Some(PtySize {
            cols: size.cols,
            rows: size.rows,
        }))
    }
}

enum Step {
    Send(Message),
    End(&'static str),
}

type Steps = mpsc::Sender<Step>;
type Typed = (Option<PtySize>, Vec<u8>);

pub async fn open(
    State(app): State<AppState>,
    Extension(origin): Extension<Origin>,
    Path((sandbox, job)): Path<(String, String)>,
    query: Result<Query<AttachQuery>, QueryRejection>,
    ws: WebSocketUpgrade,
) -> Result<Response, ApiError> {
    let Query(query) = query.map_err(|e| ApiError::invalid(e.body_text()))?;
    let size = query.size()?;
    let attachment = app.sandboxes.attach_job(&sandbox, &job, &origin).await?;
    let written = attachment.status.stdout_bytes;
    let offset = query
        .offset
        .unwrap_or_else(|| written.saturating_sub(REPLAY));
    if offset > written {
        return Err(ApiError::invalid(format!(
            "offset {offset} is past the {written} bytes that the job wrote"
        )));
    }
    if size.is_some() && attachment.status.running {
        let _ = attachment.input(size, Vec::new()).await;
    }
    let sandboxes = app.sandboxes.clone();
    let view = query.view;
    let ws = ws.max_message_size(MAX_MESSAGE);
    Ok(ws.on_upgrade(move |socket| async move {
        let _running = (!view).then(|| sandboxes.hub.begin(&sandbox, &origin));
        let started = Instant::now();
        let tenant = attachment.tenant.clone();
        let attrs = json!({ "job": job, "view": view });
        sandboxes.event("job.attached", &origin, &tenant, &sandbox, attrs);
        let reason = serve(socket, attachment, offset, view).await;
        let attrs = json!({
            "job": job,
            "view": view,
            "reason": reason,
            "duration_ms": u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX),
        });
        sandboxes.event("job.detached", &origin, &tenant, &sandbox, attrs);
    }))
}

async fn serve(
    mut socket: WebSocket,
    attachment: Attachment,
    offset: u64,
    view: bool,
) -> &'static str {
    let attachment = Arc::new(attachment);
    let (steps, mut next) = mpsc::channel(1);
    let (typed, typing) = mpsc::channel(TYPED_AHEAD);
    let mut tasks = JoinSet::new();
    tasks.spawn(show(Arc::clone(&attachment), offset, steps.clone()));
    tasks.spawn(type_in(attachment, typing, steps));
    let mut ping = tokio::time::interval(PING_EVERY);
    let mut heard = Instant::now();
    loop {
        let message = tokio::select! {
            step = next.recv() => match step {
                Some(Step::Send(message)) => message,
                Some(Step::End(reason)) => {
                    let _ = send(&mut socket, Message::Close(None)).await;
                    return reason;
                }
                None => return "guest connection closed",
            },
            (room, received) = async { (typed.reserve().await, socket.recv().await) } => {
                heard = Instant::now();
                let (Ok(room), Some(Ok(message))) = (room, received) else {
                    return "client left";
                };
                match read(message) {
                    Received::Nothing => continue,
                    Received::Left => return "client left",
                    Received::Bad(error) => error_frame(&error),
                    Received::Typed(_) if view => {
                        error_frame("this connection can only view the job")
                    }
                    Received::Typed(typed) => {
                        room.send(typed);
                        continue;
                    }
                }
            },
            _ = ping.tick() => {
                if heard.elapsed() > SILENCE {
                    return "client is gone";
                }
                Message::Ping(Vec::new().into())
            }
        };
        if !send(&mut socket, message).await {
            return "client left";
        }
    }
}

enum Received {
    Typed(Typed),
    Bad(String),
    Nothing,
    Left,
}

fn read(message: Message) -> Received {
    match message {
        Message::Binary(data) => Received::Typed((None, data.to_vec())),
        Message::Text(text) => match serde_json::from_str(text.as_str()) {
            Ok(ClientMessage::Resize { cols, rows }) => match (TtySize { cols, rows }).check() {
                Ok(()) => Received::Typed((Some(PtySize { cols, rows }), Vec::new())),
                Err(error) => Received::Bad(error.message),
            },
            Ok(ClientMessage::Input { data }) => Received::Typed((None, data.into_bytes())),
            Err(error) => Received::Bad(format!("bad message: {error}")),
        },
        Message::Ping(_) | Message::Pong(_) => Received::Nothing,
        Message::Close(_) => Received::Left,
    }
}

async fn send(socket: &mut WebSocket, message: Message) -> bool {
    let sent = tokio::time::timeout(SEND_TIMEOUT, socket.send(message)).await;
    matches!(sent, Ok(Ok(())))
}

async fn show(attachment: Arc<Attachment>, from: u64, steps: Steps) {
    if let Some((last, reason)) = follow(&attachment, from, &steps).await {
        let _ = steps.send(Step::Send(last)).await;
        let _ = steps.send(Step::End(reason)).await;
    }
}

async fn follow(
    attachment: &Attachment,
    from: u64,
    steps: &Steps,
) -> Option<(Message, &'static str)> {
    let mut offset = from;
    let mut size: Option<PtySize> = None;
    let mut wait_ms = 0;
    loop {
        let output = match attachment.output(offset, wait_ms).await {
            Ok(Some(output)) => output,
            Ok(None) => {
                return Some((
                    error_frame("the sandbox stopped or paused; attach again to go on"),
                    "sandbox stopped or paused",
                ));
            }
            Err(error) => return Some((error_frame(&error.message), "reading the output failed")),
        };
        let now = output.tty.unwrap_or_default();
        let mut notes = Vec::new();
        if size.is_none() {
            notes.push(json!({
                "type": "attached",
                "offset": output.offset,
                "cols": now.cols,
                "rows": now.rows,
            }));
        } else {
            if output.offset > offset {
                notes.push(json!({ "type": "skipped", "offset": output.offset }));
            }
            if size != Some(now) {
                notes.push(json!({ "type": "resize", "cols": now.cols, "rows": now.rows }));
            }
        }
        for note in notes {
            steps.send(Step::Send(frame(&note))).await.ok()?;
        }
        size = Some(now);
        offset = output.offset + output.data.len() as u64;
        if !output.data.is_empty() {
            let data = Message::Binary(output.data.into());
            steps.send(Step::Send(data)).await.ok()?;
        }
        if output.end {
            let last = match attachment.now().await {
                Ok(job) => frame(&exit(&job)),
                Err(error) => error_frame(&error.message),
            };
            return Some((last, "job finished"));
        }
        wait_ms = WAIT_MS;
    }
}

fn exit(job: &JobStatus) -> Value {
    json!({
        "type": "exit",
        "exit_code": job.exit_code,
        "signal": job.signal,
        "timed_out": job.timed_out,
        "cancelled": job.cancelled,
        "duration_ms": job.duration_ms,
    })
}

async fn type_in(attachment: Arc<Attachment>, mut typing: mpsc::Receiver<Typed>, steps: Steps) {
    while let Some((size, data)) = typing.recv().await {
        let Err(status) = attachment.input(size, data).await else {
            continue;
        };
        match status.code() {
            tonic::Code::FailedPrecondition => continue,
            tonic::Code::DeadlineExceeded => while typing.try_recv().is_ok() {},
            _ => {}
        }
        let message = error_frame(&format!("input was dropped: {}", status.message()));
        if steps.send(Step::Send(message)).await.is_err() {
            return;
        }
    }
}
