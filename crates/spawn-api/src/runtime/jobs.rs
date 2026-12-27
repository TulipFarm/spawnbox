use std::collections::HashSet;
use std::time::Duration;

use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use spawn_proto::guest::v1::jobs_client::JobsClient;
use spawn_proto::guest::v1::{
    JobInputRequest, JobOutputRequest, JobOutputResponse, JobRequest, JobStartRequest, JobStatus,
    JobsListRequest, JobsListResponse, PtySize,
};
use tokio::sync::{mpsc, watch};
use tonic::transport::Channel;
use tonic::{Code as GrpcCode, Status};

use super::{Busy, Opened, Sandboxes, VmState};
use crate::events::Origin;
use crate::model::{ApiError, Code, StartJob, rfc3339_ms};

const WATCH_WAIT: Duration = Duration::from_secs(30);

const WATCH_TIMEOUT: Duration = Duration::from_secs(45);

const RETRY: Duration = Duration::from_secs(1);

const GONE_WAIT: Duration = Duration::from_secs(5);

pub(super) struct Started {
    before: u64,
    seq: u64,
    _busy: Busy,
}

pub(super) struct Watcher {
    generation: i64,
    started: mpsc::UnboundedSender<Started>,
}

fn time(ms: i64) -> Option<String> {
    (ms != 0).then(|| rfc3339_ms(ms))
}

pub fn status_json(job: &JobStatus) -> Value {
    json!({
        "id": job.id,
        "state": if job.running { "running" } else { "finished" },
        "exit_code": job.exit_code,
        "signal": job.signal,
        "timed_out": job.timed_out,
        "cancelled": job.cancelled,
        "started_at": time(job.started_at_ms),
        "finished_at": time(job.finished_at_ms),
        "duration_ms": (!job.running).then_some(job.duration_ms),
        "stdout_bytes": job.stdout_bytes,
        "stderr_bytes": job.stderr_bytes,
        "stdout_truncated": job.stdout_truncated,
        "stderr_truncated": job.stderr_truncated,
        "output_removed": job.output_removed,
        "tty": job.tty.map(|tty| json!({ "cols": tty.cols, "rows": tty.rows })),
    })
}

fn digest(job: &StartJob, timeout_s: u32) -> Vec<u8> {
    let fields = json!([
        job.cmd,
        job.cwd,
        job.env,
        job.user,
        timeout_s,
        job.no_new_privs,
        job.tty
    ]);
    Sha256::digest(fields.to_string()).to_vec()
}

fn refused(status: &Status) -> ApiError {
    match status.code() {
        GrpcCode::Unimplemented => ApiError::new(
            Code::Conflict,
            "this sandbox's guest does not support jobs; build the template again and use a new sandbox",
        ),
        _ => ApiError::from_guest(status),
    }
}

fn broken(status: &Status) -> bool {
    matches!(
        status.code(),
        GrpcCode::Unavailable | GrpcCode::Unknown | GrpcCode::Internal | GrpcCode::Cancelled
    )
}

pub struct Attachment {
    pub tenant: String,
    pub status: JobStatus,
    owner: String,
    channel: Channel,
    gone: watch::Receiver<()>,
    _busy: Busy,
}

impl Attachment {
    pub async fn output(
        &self,
        offset: u64,
        wait_ms: u32,
    ) -> Result<Option<JobOutputResponse>, ApiError> {
        let request = JobOutputRequest {
            owner: self.owner.clone(),
            id: self.status.id.clone(),
            stderr: false,
            offset,
            wait_ms,
        };
        read_output(self.channel.clone(), self.gone.clone(), request).await
    }

    pub async fn input(&self, resize: Option<PtySize>, data: Vec<u8>) -> Result<(), Status> {
        let request = JobInputRequest {
            owner: self.owner.clone(),
            id: self.status.id.clone(),
            resize,
            data,
        };
        JobsClient::new(self.channel.clone()).input(request).await?;
        Ok(())
    }

    pub async fn now(&self) -> Result<JobStatus, ApiError> {
        find_job(self.channel.clone(), &self.owner, &self.status.id).await
    }
}

async fn find_job(channel: Channel, owner: &str, id: &str) -> Result<JobStatus, ApiError> {
    let request = JobsListRequest {
        owner: owner.to_owned(),
        id: id.to_owned(),
        ..JobsListRequest::default()
    };
    let listed = JobsClient::new(channel).list(request).await;
    listed
        .map_err(|status| refused(&status))?
        .into_inner()
        .jobs
        .pop()
        .ok_or_else(|| ApiError::internal("the guest returned no job"))
}

async fn read_output(
    channel: Channel,
    mut gone: watch::Receiver<()>,
    request: JobOutputRequest,
) -> Result<Option<JobOutputResponse>, ApiError> {
    let mut client = JobsClient::new(channel);
    let status = tokio::select! {
        read = client.output(request) => match read {
            Ok(output) => return Ok(Some(output.into_inner())),
            Err(status) => status,
        },
        _ = gone.changed() => return Ok(None),
    };
    if broken(&status)
        && tokio::time::timeout(GONE_WAIT, gone.changed())
            .await
            .is_ok()
    {
        return Ok(None);
    }
    Err(refused(&status))
}

type Connection = (Channel, watch::Receiver<()>, String);

impl Sandboxes {
    pub async fn start_job(
        &self,
        sandbox: &str,
        id: String,
        job: StartJob,
        generation: Option<i64>,
        origin: &Origin,
    ) -> Result<(JobStatus, bool), ApiError> {
        let timeout_s = job.check()?;
        let Opened {
            tenant,
            channel,
            mut env,
            busy,
            ..
        } = self.open(sandbox, origin).await?;
        if generation.is_some_and(|wanted| wanted != busy.generation()) {
            return Err(ApiError::new(
                Code::Cold,
                "the sandbox started again while this job was on its way",
            ));
        }
        let digest = digest(&job, timeout_s);
        let attrs = json!({
            "job": id,
            "cmd": job.cmd,
            "cwd": job.cwd,
            "user": job.user,
            "timeout_s": timeout_s,
            "tty": job.tty.is_some(),
        });
        env.extend(job.env);
        let request = JobStartRequest {
            owner: sandbox.to_owned(),
            id,
            digest,
            cmd: job.cmd,
            cwd: job.cwd.unwrap_or_default(),
            env: env.into_iter().collect(),
            user: job.user.unwrap_or_default(),
            timeout_ms: timeout_s * 1000,
            no_new_privs: job.no_new_privs,
            tty: job.tty.map(|tty| PtySize {
                cols: tty.cols,
                rows: tty.rows,
            }),
        };
        let reply = JobsClient::new(channel)
            .start(request)
            .await
            .map_err(|status| match status.code() {
                GrpcCode::FailedPrecondition => ApiError::invalid(status.message()),
                GrpcCode::ResourceExhausted => ApiError::new(Code::QuotaExceeded, status.message()),
                _ => refused(&status),
            })?
            .into_inner();
        let status = reply
            .job
            .ok_or_else(|| ApiError::internal("the guest returned no job"))?;
        if reply.created {
            self.event("job.started", origin, &tenant, sandbox, attrs);
        }
        if status.running {
            let started = Started {
                before: reply.seq,
                seq: status.seq,
                _busy: busy,
            };
            self.watch_jobs(sandbox, Some(started));
        }
        Ok((status, reply.created))
    }

    async fn list_jobs(
        channel: Channel,
        request: JobsListRequest,
    ) -> Result<JobsListResponse, Status> {
        Ok(JobsClient::new(channel).list(request).await?.into_inner())
    }

    pub async fn jobs(&self, sandbox: &str, origin: &Origin) -> Result<Vec<JobStatus>, ApiError> {
        let opened = self.open(sandbox, origin).await?;
        let request = JobsListRequest {
            owner: sandbox.to_owned(),
            ..JobsListRequest::default()
        };
        let listed = Self::list_jobs(opened.channel, request).await;
        Ok(listed.map_err(|status| refused(&status))?.jobs)
    }

    pub async fn job(
        &self,
        sandbox: &str,
        id: &str,
        origin: &Origin,
    ) -> Result<JobStatus, ApiError> {
        let opened = self.open(sandbox, origin).await?;
        find_job(opened.channel, sandbox, id).await
    }

    pub async fn attach_job(
        &self,
        sandbox: &str,
        id: &str,
        origin: &Origin,
    ) -> Result<Attachment, ApiError> {
        let opened = self.open(sandbox, origin).await?;
        let status = find_job(opened.channel.clone(), sandbox, id).await?;
        let refuse = |why| ApiError::new(Code::Conflict, format!("job {id:?} {why}"));
        if status.tty.is_none() {
            return Err(refuse("has no terminal; start it with tty"));
        }
        if status.output_removed {
            return Err(refuse(
                "has no output any more, to make room for newer jobs",
            ));
        }
        Ok(Attachment {
            tenant: opened.tenant,
            status,
            owner: sandbox.to_owned(),
            channel: opened.channel,
            gone: opened.gone,
            _busy: opened.busy,
        })
    }

    pub async fn cancel_job(
        &self,
        sandbox: &str,
        id: &str,
        origin: &Origin,
    ) -> Result<JobStatus, ApiError> {
        let opened = self.open(sandbox, origin).await?;
        let request = JobRequest {
            owner: sandbox.to_owned(),
            id: id.to_owned(),
        };
        JobsClient::new(opened.channel)
            .cancel(request)
            .await
            .map(tonic::Response::into_inner)
            .map_err(|status| refused(&status))
    }

    pub async fn job_output(
        &self,
        request: JobOutputRequest,
        origin: &Origin,
    ) -> Result<JobOutputResponse, ApiError> {
        let Opened {
            channel,
            gone,
            busy: _busy,
            ..
        } = self.open(&request.owner, origin).await?;
        let read = read_output(channel, gone, request).await?;
        Ok(read.unwrap_or_default())
    }

    pub(super) fn watch_jobs(&self, id: &str, started: Option<Started>) {
        let mut inner = self.inner();
        let Some(generation) = inner.records.get(id).map(|record| record.generation) else {
            drop(inner);
            return;
        };
        let started = match (inner.job_watchers.get(id), started) {
            (Some(watcher), started) if watcher.generation == generation => {
                let unsent = started.and_then(|started| watcher.started.send(started).err());
                drop(inner);
                drop(unsent);
                return;
            }
            (_, started) => started,
        };
        let (tx, rx) = mpsc::unbounded_channel();
        let watcher = Watcher {
            generation,
            started: tx,
        };
        let replaced = inner.job_watchers.insert(id.to_owned(), watcher);
        drop(inner);
        drop(replaced);
        let (this, id) = (self.clone(), id.to_owned());
        tokio::spawn(async move { this.follow_jobs(&id, generation, rx, started).await });
    }

    fn unwatch_jobs(
        &self,
        id: &str,
        generation: i64,
        started: Option<&mpsc::UnboundedReceiver<Started>>,
    ) -> bool {
        let mut inner = self.inner();
        if started.is_some_and(|started| !started.is_empty()) {
            return false;
        }
        if inner
            .job_watchers
            .get(id)
            .is_some_and(|watcher| watcher.generation == generation)
        {
            inner.job_watchers.remove(id);
        }
        true
    }

    async fn follow_jobs(
        &self,
        id: &str,
        generation: i64,
        mut starts: mpsc::UnboundedReceiver<Started>,
        first: Option<Started>,
    ) {
        let mut after = first.as_ref().map(|started| started.before);
        let mut held: Vec<Started> = first.into_iter().collect();
        let mut running: HashSet<String> = HashSet::new();
        let mut busy: Option<Busy> = None;
        loop {
            while let Ok(started) = starts.try_recv() {
                held.push(started);
            }
            let found: Option<Option<Connection>> = {
                let inner = self.inner();
                let record = inner
                    .records
                    .get(id)
                    .filter(|record| record.generation == generation);
                record.map(|record| match &record.vm {
                    VmState::Running(live) => Some((
                        live.channel.clone(),
                        live.alive.subscribe(),
                        record.tenant.clone(),
                    )),
                    _ => None,
                })
            };
            let Some(found) = found else {
                self.unwatch_jobs(id, generation, None);
                return;
            };
            let Some((channel, mut gone, tenant)) = found else {
                tokio::time::sleep(RETRY).await;
                continue;
            };
            let request = JobsListRequest {
                owner: id.to_owned(),
                after: after.unwrap_or(0),
                wait_ms: after.map_or(0, |_| WATCH_WAIT.as_millis() as u32),
                id: String::new(),
            };
            let list = tokio::time::timeout(WATCH_TIMEOUT, Self::list_jobs(channel, request));
            let listed = tokio::select! {
                listed = list => listed,
                _ = gone.changed() => continue,
            };
            let listed = match listed {
                Ok(Ok(listed)) => listed,
                Ok(Err(status)) if status.code() == GrpcCode::Unimplemented => {
                    self.unwatch_jobs(id, generation, None);
                    return;
                }
                _ => {
                    tokio::time::sleep(RETRY).await;
                    continue;
                }
            };
            for job in listed.jobs {
                if job.running {
                    running.insert(job.id);
                    continue;
                }
                running.remove(&job.id);
                if after.is_some() {
                    let attrs = json!({
                        "job": job.id,
                        "exit_code": job.exit_code,
                        "signal": job.signal,
                        "timed_out": job.timed_out,
                        "cancelled": job.cancelled,
                        "duration_ms": job.duration_ms,
                    });
                    self.event("job.finished", &Origin::system(), &tenant, id, attrs);
                }
            }
            after = Some(listed.seq);
            if running.is_empty() {
                busy = None;
            } else if busy.is_none() {
                busy = self.hold(id, generation);
            }
            held.retain(|started| started.seq > listed.seq);
            if running.is_empty()
                && held.is_empty()
                && self.unwatch_jobs(id, generation, Some(&starts))
            {
                return;
            }
        }
    }

    fn hold(&self, id: &str, generation: i64) -> Option<Busy> {
        let mut inner = self.inner();
        let record = inner
            .records
            .get_mut(id)
            .filter(|record| record.generation == generation)?;
        record.busy += 1;
        Some(Busy {
            inner: std::sync::Arc::clone(&self.inner),
            id: id.to_owned(),
            generation,
        })
    }
}
