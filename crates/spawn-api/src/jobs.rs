use axum::Json;
use axum::body::{Body, Bytes};
use axum::extract::rejection::QueryRejection;
use axum::extract::{Extension, Path, Query, Request, State};
use axum::http::{HeaderMap, HeaderName, HeaderValue, Method, StatusCode, header};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use serde::Deserialize;
use serde_json::{Value, json};
use spawn_proto::guest::v1::JobOutputRequest;

use crate::db::{self, JobRow, state};
use crate::events::Origin;
use crate::fleet::{Role, primary};
use crate::ids;
use crate::model::{ApiError, Code, StartJob, rfc3339_ms};
use crate::runtime::jobs::status_json;
use crate::runtime::now_ms;
use crate::server::{AppState, finish, parse};
use crate::tenancy::{self, Caller};

pub const MAX_BODY: usize = 1 << 20;
pub const KEEP: i64 = 1000;
const MAX_WAIT_S: u32 = 60;
const MAX_LIST: usize = 4 << 20;
const TRIES: usize = 3;

const GENERATION: HeaderName = HeaderName::from_static("x-spawnbox-generation");
const NEXT_OFFSET: HeaderName = HeaderName::from_static("x-spawnbox-next-offset");
const OUTPUT_END: HeaderName = HeaderName::from_static("x-spawnbox-output-end");
const OUTPUT_TRUNCATED: HeaderName = HeaderName::from_static("x-spawnbox-output-truncated");

pub async fn start(
    State(app): State<AppState>,
    Extension(origin): Extension<Origin>,
    Path(sandbox): Path<String>,
    headers: HeaderMap,
    body: Bytes,
) -> Result<Response, ApiError> {
    let mut job: StartJob = parse(&body)?;
    let id = match job.id.take() {
        Some(id) => id,
        None => ids::new_id("job").map_err(ApiError::internal)?,
    };
    job.id = Some(id.clone());
    let generation = headers
        .get(GENERATION)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.parse().ok());
    let (job, created) = finish(async move {
        app.sandboxes
            .start_job(&sandbox, id, job, generation, &origin)
            .await
    })
    .await?;
    let status = if created {
        StatusCode::CREATED
    } else {
        StatusCode::OK
    };
    Ok((status, Json(status_json(&job))).into_response())
}

pub async fn list(
    State(app): State<AppState>,
    Extension(origin): Extension<Origin>,
    Path(sandbox): Path<String>,
) -> Result<Json<Value>, ApiError> {
    let jobs = app.sandboxes.jobs(&sandbox, &origin).await?;
    let jobs: Vec<Value> = jobs.iter().map(status_json).collect();
    Ok(Json(json!({ "jobs": jobs })))
}

pub async fn get_one(
    State(app): State<AppState>,
    Extension(origin): Extension<Origin>,
    Path((sandbox, id)): Path<(String, String)>,
) -> Result<Json<Value>, ApiError> {
    let job = app.sandboxes.job(&sandbox, &id, &origin).await?;
    Ok(Json(status_json(&job)))
}

pub async fn action(
    State(app): State<AppState>,
    Extension(origin): Extension<Origin>,
    Path((sandbox, id_action)): Path<(String, String)>,
) -> Result<Json<Value>, ApiError> {
    let Some((id, "cancel")) = id_action.split_once(':') else {
        return Err(ApiError::new(Code::NotFound, "no such endpoint"));
    };
    let job = app.sandboxes.cancel_job(&sandbox, id, &origin).await?;
    Ok(Json(status_json(&job)))
}

#[derive(Clone, Copy, Default, Deserialize)]
#[serde(rename_all = "lowercase")]
enum Stream {
    #[default]
    Stdout,
    Stderr,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct OutputQuery {
    #[serde(default)]
    stream: Stream,
    #[serde(default)]
    offset: u64,
    #[serde(default)]
    wait_s: u32,
}

pub async fn output(
    State(app): State<AppState>,
    Extension(origin): Extension<Origin>,
    Path((sandbox, id)): Path<(String, String)>,
    query: Result<Query<OutputQuery>, QueryRejection>,
) -> Result<Response, ApiError> {
    let Query(query) = query.map_err(|e| ApiError::invalid(e.body_text()))?;
    if query.wait_s > MAX_WAIT_S {
        return Err(ApiError::invalid(format!(
            "wait_s must be at most {MAX_WAIT_S}"
        )));
    }
    let request = JobOutputRequest {
        owner: sandbox,
        id,
        stderr: matches!(query.stream, Stream::Stderr),
        offset: query.offset,
        wait_ms: query.wait_s * 1000,
    };
    let output = app.sandboxes.job_output(request, &origin).await?;
    let next = query.offset.max(output.offset) + output.data.len() as u64;
    let flag = |on: bool| HeaderValue::from_static(if on { "true" } else { "false" });
    let headers = [
        (
            header::CONTENT_TYPE,
            HeaderValue::from_static("application/octet-stream"),
        ),
        (NEXT_OFFSET, HeaderValue::from(next)),
        (OUTPUT_END, flag(output.end)),
        (OUTPUT_TRUNCATED, flag(output.truncated)),
    ];
    Ok((headers, output.data).into_response())
}

pub enum Call {
    Start,
    List,
    Get(String),
    Cancel(String),
    Output(String),
    Attach(String),
}

impl Call {
    pub fn of(req: &Request) -> Option<Self> {
        let path = req.uri().path();
        let id = tenancy::sandbox_in_path(path)?;
        let rest = path
            .strip_prefix("/v1/sandboxes/")?
            .strip_prefix(id)?
            .strip_prefix("/jobs")?;
        let post = match *req.method() {
            Method::POST => true,
            Method::GET => false,
            _ => return None,
        };
        if rest.is_empty() {
            return Some(if post { Self::Start } else { Self::List });
        }
        let rest = rest.strip_prefix('/')?;
        if post {
            let id = rest.strip_suffix(":cancel")?;
            return (!id.contains('/')).then(|| Self::Cancel(id.to_owned()));
        }
        match rest.split_once('/') {
            None => Some(Self::Get(rest.to_owned())),
            Some((id, "output")) => Some(Self::Output(id.to_owned())),
            Some((id, "attach")) => Some(Self::Attach(id.to_owned())),
            Some(_) => None,
        }
    }
}

pub async fn front(
    app: AppState,
    call: Call,
    req: Request,
    caller: Caller,
    origin: Origin,
    next: Next,
) -> Response {
    let id = tenancy::sandbox_in_path(req.uri().path())
        .unwrap_or_default()
        .to_owned();
    let front = Front {
        app,
        id,
        caller,
        origin,
        next,
    };
    match call {
        Call::Start => finish(async move { front.start(req).await }).await,
        Call::List => front.list(req).await,
        Call::Get(job) | Call::Cancel(job) => front.one(&job, false, req).await,
        Call::Output(job) | Call::Attach(job) => front.one(&job, true, req).await,
    }
    .unwrap_or_else(IntoResponse::into_response)
}

struct Front {
    app: AppState,
    id: String,
    caller: Caller,
    origin: Origin,
    next: Next,
}

fn asleep(sandbox: &db::Sandbox) -> bool {
    matches!(sandbox.state.as_str(), state::COLD | state::STARTING)
}

fn lost(row: &JobRow, sandbox: &db::Sandbox) -> bool {
    asleep(sandbox) || row.generation < sandbox.generation
}

fn lost_json(row: &JobRow) -> Value {
    json!({
        "id": row.id,
        "state": "lost",
        "exit_code": null,
        "signal": null,
        "timed_out": false,
        "cancelled": false,
        "started_at": rfc3339_ms(row.created_at),
        "finished_at": null,
        "duration_ms": null,
        "stdout_bytes": 0,
        "stderr_bytes": 0,
        "stdout_truncated": false,
        "stderr_truncated": false,
        "output_removed": true,
        "tty": null,
    })
}

fn cold() -> ApiError {
    ApiError::new(Code::Cold, "the sandbox is starting again; try again")
}

async fn refusal(reply: Response) -> Result<(Response, Option<Code>), ApiError> {
    if reply.status().is_success() || reply.status() == StatusCode::SWITCHING_PROTOCOLS {
        return Ok((reply, None));
    }
    let (parts, body) = reply.into_parts();
    let bytes = axum::body::to_bytes(body, 64 << 10)
        .await
        .map_err(|_| ApiError::new(Code::NodeUnreachable, "read the worker's reply"))?;
    let code = crate::fleet::forward::refusal(&bytes).map(|error| error.code);
    Ok((Response::from_parts(parts, Body::from(bytes)), code))
}

impl Front {
    fn sandbox(&self) -> Result<db::Sandbox, ApiError> {
        self.app
            .db
            .get_sandbox(&self.id)?
            .ok_or_else(ApiError::not_found)
    }

    async fn send(&self, mut req: Request) -> Response {
        if let Some(node) = primary::node_of(&self.app, &self.id) {
            return primary::forward_api(&self.app, &node, &self.id, req).await;
        }
        req.extensions_mut().insert(self.caller.clone());
        req.extensions_mut().insert(self.origin.clone());
        self.next.clone().run(req).await
    }

    async fn wake(&self) -> Result<(), ApiError> {
        if matches!(self.app.role, Role::Primary(_)) {
            return primary::wake_cold(&self.app, &self.id, false).await;
        }
        self.app
            .sandboxes
            .start_cold_gated(&self.id, &self.origin, None)
            .await
    }

    async fn start(&self, req: Request) -> Result<Response, ApiError> {
        let (mut parts, body) = req.into_parts();
        let body = axum::body::to_bytes(body, MAX_BODY)
            .await
            .map_err(|e| ApiError::invalid(format!("read request body: {e}")))?;
        let mut job: StartJob = parse(&body)?;
        job.check()?;
        let id = match job.id.take() {
            Some(id) => id,
            None => ids::new_id("job").map_err(ApiError::internal)?,
        };
        job.id = Some(id.clone());
        let body = Bytes::from(serde_json::to_vec(&job).map_err(ApiError::internal)?);
        parts.headers.remove(header::TRANSFER_ENCODING);
        parts.headers.remove(GENERATION);
        parts
            .headers
            .insert(header::CONTENT_LENGTH, HeaderValue::from(body.len()));
        let gate = self.app.job_starts.gate(&self.id, &id);
        let _turn = gate.lock().await;
        for _ in 0..TRIES {
            let mut sandbox = self.sandbox()?;
            if !sandbox.persistent {
                let req = Request::from_parts(parts, Body::from(body));
                return Ok(self.send(req).await);
            }
            if let Some(row) = self.app.db.job(&self.id, &id)?
                && lost(&row, &sandbox)
            {
                return Ok(Json(lost_json(&row)).into_response());
            }
            if asleep(&sandbox) {
                self.wake().await?;
                sandbox = self.sandbox()?;
                if asleep(&sandbox) {
                    return Err(cold());
                }
            }
            let row = JobRow {
                id: id.clone(),
                generation: sandbox.generation,
                created_at: now_ms(),
            };
            let fresh = self.app.db.add_job(&row, &self.id)?;
            parts
                .headers
                .insert(GENERATION, HeaderValue::from(sandbox.generation));
            let req = Request::from_parts(parts.clone(), Body::from(body.clone()));
            let (reply, code) = refusal(self.send(req).await).await?;
            let never_ran = code == Some(Code::Cold) || reply.status().is_client_error();
            if fresh && never_ran {
                self.app.db.remove_job(&self.id, &id)?;
            }
            if code != Some(Code::Cold) {
                return Ok(reply);
            }
            let now = self.sandbox()?;
            let moved_on = asleep(&now) || now.generation != sandbox.generation;
            if !moved_on && !primary::reported_cold(&self.app, &self.id).await {
                return Ok(reply);
            }
        }
        Err(cold())
    }

    async fn list(&self, req: Request) -> Result<Response, ApiError> {
        let sandbox = self.sandbox()?;
        if !sandbox.persistent {
            return Ok(self.send(req).await);
        }
        let rows = self.app.db.jobs(&self.id)?;
        let mut live = Vec::new();
        if !asleep(&sandbox) {
            let (reply, code) = refusal(self.send(req).await).await?;
            if reply.status().is_success() {
                let bytes = axum::body::to_bytes(reply.into_body(), MAX_LIST)
                    .await
                    .map_err(|_| ApiError::new(Code::NodeUnreachable, "read the worker's reply"))?;
                let mut listed: Value =
                    serde_json::from_slice(&bytes).map_err(ApiError::internal)?;
                if let Some(jobs) = listed["jobs"].as_array_mut() {
                    live = std::mem::take(jobs);
                }
            } else if code != Some(Code::Cold) {
                return Ok(reply);
            }
        }
        let sandbox = self.sandbox()?;
        let known = |id: &str| live.iter().any(|job| job["id"] == id);
        let mut jobs: Vec<Value> = rows
            .iter()
            .filter(|row| lost(row, &sandbox) && !known(&row.id))
            .map(lost_json)
            .collect();
        jobs.append(&mut live);
        Ok(Json(json!({ "jobs": jobs })).into_response())
    }

    async fn one(&self, job: &str, output: bool, req: Request) -> Result<Response, ApiError> {
        let sandbox = self.sandbox()?;
        if !sandbox.persistent {
            return Ok(self.send(req).await);
        }
        let row = self.app.db.job(&self.id, job)?;
        let refused = if asleep(&sandbox) {
            let unknown = format!("job {job:?} not found");
            ApiError::new(Code::NotFound, unknown).into_response()
        } else {
            let (reply, code) = refusal(self.send(req).await).await?;
            if !matches!(code, Some(Code::NotFound | Code::Cold)) {
                return Ok(reply);
            }
            reply
        };
        let sandbox = self.sandbox()?;
        match row.filter(|row| lost(row, &sandbox)) {
            Some(_) if output => Err(ApiError::new(
                Code::Conflict,
                format!("job {job:?} was lost when the sandbox started again, with its output"),
            )),
            Some(row) => Ok(Json(lost_json(&row)).into_response()),
            None => Ok(refused),
        }
    }
}
