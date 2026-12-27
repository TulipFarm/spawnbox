use std::collections::BTreeMap;
use std::fs::{File, OpenOptions};
use std::io::{ErrorKind, Read, Seek, SeekFrom, Write};
use std::os::fd::OwnedFd;
use std::os::unix::fs::{FileExt, OpenOptionsExt};
use std::os::unix::process::{CommandExt, ExitStatusExt};
use std::path::PathBuf;
use std::process::{Command, ExitStatus, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use nix::fcntl::OFlag;
use nix::sys::signal::Signal;
use spawn_proto::guest::v1::{
    JobInputRequest, JobInputResponse, JobOutputRequest, JobOutputResponse, JobRequest,
    JobStartRequest, JobStartResponse, JobStatus, JobsListRequest, JobsListResponse, PtySize,
    jobs_server,
};
use tokio::io::AsyncReadExt;
use tokio::io::unix::AsyncFd;
use tokio::net::unix::pipe::Receiver;
use tokio::sync::{Notify, oneshot, watch};
use tonic::{Request, Response, Status};

use crate::pty::{self, Terminal};
use crate::reaper::Reaper;
use crate::supervisor::{KILLED, lock, now_ms, signal_group};

const MAX_CHUNK: u64 = 1 << 20;
const MAX_WAIT: Duration = Duration::from_secs(60);

#[derive(Clone)]
pub struct Config {
    pub dir: PathBuf,
    pub stream_max: u64,
    pub output_max: u64,
    pub running_max: usize,
    pub kept_max: usize,
    pub stop_grace: Duration,
    pub drain_grace: Duration,
    pub input_grace: Duration,
    pub as_user: bool,
}

impl Config {
    pub fn vm() -> Self {
        Self {
            dir: "/var/log/spawnbox/jobs".into(),
            stream_max: 8 << 20,
            output_max: 256 << 20,
            running_max: 32,
            kept_max: 1000,
            stop_grace: Duration::from_secs(5),
            drain_grace: Duration::from_millis(500),
            input_grace: Duration::from_secs(5),
            as_user: true,
        }
    }
}

type Key = (String, String);

#[derive(Clone)]
pub struct Jobs(Arc<Shared>);

struct Shared {
    config: Config,
    reaper: Arc<Reaper>,
    state: Mutex<State>,
    seq: watch::Sender<u64>,
}

#[derive(Default)]
struct State {
    started: u64,
    jobs: BTreeMap<Key, Job>,
}

struct Job {
    number: u64,
    digest: Vec<u8>,
    status: JobStatus,
    stop: Arc<Notify>,
    out: Arc<Capture>,
    err: Arc<Capture>,
    tty: Option<Arc<Terminal>>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Keep {
    First,
    Last,
}

#[derive(Clone, Copy, Default)]
struct Progress {
    bytes: u64,
    truncated: bool,
    closed: bool,
    ended: bool,
}

struct Capture {
    path: PathBuf,
    max: u64,
    keep: Keep,
    progress: watch::Sender<Progress>,
}

impl Capture {
    fn new(path: PathBuf, max: u64, keep: Keep) -> Arc<Self> {
        Arc::new(Self {
            path,
            max,
            keep,
            progress: watch::Sender::default(),
        })
    }

    fn create(&self) -> std::io::Result<File> {
        OpenOptions::new()
            .create(true)
            .truncate(true)
            .write(true)
            .mode(0o600)
            .open(&self.path)
    }

    fn progress(&self) -> Progress {
        *self.progress.borrow()
    }

    fn first(&self, progress: Progress) -> u64 {
        match self.keep {
            Keep::First => 0,
            Keep::Last => progress.bytes.saturating_sub(self.max),
        }
    }

    fn stored(&self) -> u64 {
        let progress = self.progress();
        progress.bytes - self.first(progress)
    }

    fn keep(&self, file: &mut File, data: &[u8]) {
        match self.keep {
            Keep::First => self.keep_first(file, data),
            Keep::Last => self.keep_last(file, data),
        }
    }

    fn keep_last(&self, file: &File, data: &[u8]) {
        self.progress.send_if_modified(|p| {
            if p.closed {
                return false;
            }
            let mut at = p.bytes;
            for part in data.chunks(usize::try_from(self.max).unwrap_or(usize::MAX)) {
                let place = at % self.max;
                let room = usize::try_from(self.max - place).unwrap_or(usize::MAX);
                let (head, tail) = part.split_at(part.len().min(room));
                let written = file
                    .write_all_at(head, place)
                    .and_then(|()| file.write_all_at(tail, 0));
                if written.is_err() {
                    p.truncated = true;
                    return true;
                }
                at += part.len() as u64;
                p.bytes = at;
            }
            p.truncated |= p.bytes > self.max;
            true
        });
    }

    fn keep_first(&self, file: &mut File, mut data: &[u8]) {
        self.progress.send_if_modified(|p| {
            if p.closed || p.truncated {
                return false;
            }
            let room = usize::try_from(self.max - p.bytes).unwrap_or(usize::MAX);
            if data.len() > room {
                data = &data[..room];
                p.truncated = true;
            }
            while !data.is_empty() {
                match file.write(data) {
                    Ok(n) if n > 0 => {
                        p.bytes += n as u64;
                        data = &data[n..];
                    }
                    Err(e) if e.kind() == ErrorKind::Interrupted => {}
                    _ => {
                        p.truncated = true;
                        break;
                    }
                }
            }
            true
        });
    }

    async fn pump(self: Arc<Self>, mut pipe: Receiver, mut file: File) {
        let mut buf = vec![0; 64 * 1024];
        loop {
            match pipe.read(&mut buf).await {
                Ok(0) | Err(_) => break,
                Ok(n) => self.keep(&mut file, &buf[..n]),
            }
        }
        self.end();
    }

    async fn pump_terminal(self: Arc<Self>, master: Arc<AsyncFd<OwnedFd>>, mut file: File) {
        let mut buf = vec![0; 64 * 1024];
        let mut progress = self.progress.subscribe();
        loop {
            tokio::select! {
                read = pty::read(&master, &mut buf) => match read {
                    Ok(n) if n > 0 => self.keep(&mut file, &buf[..n]),
                    _ => break,
                },
                _ = progress.wait_for(|p| p.closed) => break,
            }
        }
        self.end();
    }

    fn end(&self) {
        self.progress.send_modify(|p| p.ended = true);
    }

    async fn drained(&self) {
        let _ = self.progress.subscribe().wait_for(|p| p.ended).await;
    }

    fn close(&self) {
        self.progress.send_modify(|p| p.closed = true);
    }

    fn read(&self, offset: u64) -> std::io::Result<(u64, Vec<u8>, Progress)> {
        let progress = self.progress.borrow();
        let offset = offset.max(self.first(*progress));
        let mut left = progress.bytes.saturating_sub(offset).min(MAX_CHUNK);
        let mut data = Vec::new();
        if left > 0 {
            let mut file = File::open(&self.path)?;
            let mut place = match self.keep {
                Keep::First => offset,
                Keep::Last => offset % self.max,
            };
            while left > 0 {
                let len = match self.keep {
                    Keep::First => left,
                    Keep::Last => left.min(self.max - place),
                };
                file.seek(SeekFrom::Start(place))?;
                if Read::by_ref(&mut file).take(len).read_to_end(&mut data)? as u64 != len {
                    return Err(ErrorKind::UnexpectedEof.into());
                }
                left -= len;
                place = 0;
            }
        }
        Ok((offset, data, *progress))
    }

    fn remove(&self) {
        let _ = std::fs::remove_file(&self.path);
    }
}

impl Job {
    fn view(&self) -> JobStatus {
        let (out, err) = (self.out.progress(), self.err.progress());
        JobStatus {
            stdout_bytes: out.bytes,
            stderr_bytes: err.bytes,
            stdout_truncated: out.truncated,
            stderr_truncated: err.truncated,
            tty: self.tty.as_ref().map(|tty| tty.size()),
            ..self.status.clone()
        }
    }

    fn stored(&self) -> u64 {
        if self.status.output_removed {
            0
        } else {
            self.out.stored() + self.err.stored()
        }
    }

    fn remove_output(&mut self) {
        self.out.remove();
        self.err.remove();
        self.status.output_removed = true;
    }
}

struct Started {
    pid: u32,
    tty: Option<Arc<Terminal>>,
    exit: oneshot::Receiver<ExitStatus>,
}

fn wait(ms: u32) -> Duration {
    Duration::from_millis(ms.into()).min(MAX_WAIT)
}

fn unknown(id: &str) -> Status {
    Status::not_found(format!("job {id:?} not found"))
}

impl Jobs {
    pub fn new(config: Config, reaper: Arc<Reaper>) -> Self {
        let _ = std::fs::remove_dir_all(&config.dir);
        Self(Arc::new(Shared {
            config,
            reaper,
            state: Mutex::default(),
            seq: watch::Sender::default(),
        }))
    }

    pub fn start(&self, req: JobStartRequest) -> Result<JobStartResponse, Status> {
        if req.id.is_empty() || req.owner.is_empty() || req.cmd.is_empty() {
            return Err(Status::invalid_argument("a job needs owner, id and cmd"));
        }
        let shared = &self.0;
        let key = (req.owner.clone(), req.id.clone());
        let mut state = lock(&shared.state);
        let seq = *shared.seq.borrow();
        if let Some(job) = state.jobs.get(&key) {
            if job.digest != req.digest {
                return Err(Status::already_exists(format!(
                    "job {:?} was started with other fields",
                    req.id
                )));
            }
            return Ok(JobStartResponse {
                job: Some(job.view()),
                created: false,
                seq,
            });
        }
        let running = state
            .jobs
            .iter()
            .filter(|((owner, _), job)| *owner == req.owner && job.status.running)
            .count();
        if running >= shared.config.running_max {
            return Err(Status::resource_exhausted(format!(
                "{running} jobs are running, which is the limit"
            )));
        }
        state.started += 1;
        let number = state.started;
        let capture = |stream: &str| {
            let path = shared.config.dir.join(format!("{number}.{stream}"));
            let keep = if req.tty.is_some() {
                Keep::Last
            } else {
                Keep::First
            };
            Capture::new(path, shared.config.stream_max, keep)
        };
        let (out, err) = (capture("stdout"), capture("stderr"));
        let started = shared.spawn(&req, &out, &err).inspect_err(|_| {
            out.remove();
            err.remove();
        })?;
        let status = JobStatus {
            id: req.id,
            running: true,
            started_at_ms: now_ms(),
            ..JobStatus::default()
        };
        let stop = Arc::new(Notify::new());
        let job = Job {
            number,
            digest: req.digest,
            status,
            stop: Arc::clone(&stop),
            out: Arc::clone(&out),
            err: Arc::clone(&err),
            tty: started.tty.clone(),
        };
        state.jobs.insert(key.clone(), job);
        shared.trim(&mut state, &key.0);
        let job = shared.change(&mut state, &key, |_| {});
        tokio::spawn(Arc::clone(shared).follow(key, started, stop, out, err, req.timeout_ms));
        Ok(JobStartResponse {
            job,
            created: true,
            seq,
        })
    }

    pub async fn list(&self, req: &JobsListRequest) -> Result<JobsListResponse, Status> {
        let shared = &self.0;
        if !req.id.is_empty() {
            let state = lock(&shared.state);
            let job = state
                .jobs
                .get(&(req.owner.clone(), req.id.clone()))
                .ok_or_else(|| unknown(&req.id))?;
            return Ok(JobsListResponse {
                seq: *shared.seq.borrow(),
                jobs: vec![job.view()],
            });
        }
        let mut changes = shared.seq.subscribe();
        let _ = tokio::time::timeout(wait(req.wait_ms), changes.wait_for(|s| *s > req.after)).await;
        let state = lock(&shared.state);
        let mut jobs: Vec<&Job> = state
            .jobs
            .iter()
            .filter(|((owner, _), job)| *owner == req.owner && job.status.seq > req.after)
            .map(|(_, job)| job)
            .collect();
        jobs.sort_by_key(|job| job.number);
        Ok(JobsListResponse {
            seq: *shared.seq.borrow(),
            jobs: jobs.into_iter().map(Job::view).collect(),
        })
    }

    pub fn cancel(&self, req: JobRequest) -> Result<JobStatus, Status> {
        let shared = &self.0;
        let key = (req.owner, req.id);
        let mut state = lock(&shared.state);
        let job = state.jobs.get(&key).ok_or_else(|| unknown(&key.1))?;
        if !job.status.running || job.status.cancelled {
            return Ok(job.view());
        }
        job.stop.notify_one();
        shared
            .change(&mut state, &key, |status| status.cancelled = true)
            .ok_or_else(|| unknown(&key.1))
    }

    pub async fn output(&self, req: JobOutputRequest) -> Result<JobOutputResponse, Status> {
        let key = (req.owner, req.id);
        let (capture, tty) = {
            let state = lock(&self.0.state);
            let job = state.jobs.get(&key).ok_or_else(|| unknown(&key.1))?;
            if job.status.output_removed {
                return Err(Status::failed_precondition(format!(
                    "the output of job {:?} was removed to make room for newer jobs",
                    key.1
                )));
            }
            let capture = if req.stderr { &job.err } else { &job.out };
            (Arc::clone(capture), job.tty.clone())
        };
        if req.offset > capture.progress().bytes {
            return Err(Status::invalid_argument(format!(
                "offset {} is past the {} bytes that the job wrote",
                req.offset,
                capture.progress().bytes
            )));
        }
        let mut changes = capture.progress.subscribe();
        let more = changes.wait_for(|p| p.bytes > req.offset || p.closed);
        let _ = tokio::time::timeout(wait(req.wait_ms), more).await;
        let (offset, data, progress) = capture
            .read(req.offset)
            .map_err(|e| Status::internal(format!("read the output of job {:?}: {e}", key.1)))?;
        Ok(JobOutputResponse {
            end: progress.closed && offset + data.len() as u64 == progress.bytes,
            truncated: progress.truncated,
            data,
            offset,
            tty: tty.map(|tty| tty.size()),
        })
    }

    pub async fn input(&self, req: JobInputRequest) -> Result<JobInputResponse, Status> {
        let key = (req.owner, req.id);
        let terminal = {
            let state = lock(&self.0.state);
            let job = state.jobs.get(&key).ok_or_else(|| unknown(&key.1))?;
            let refuse = |why| Status::failed_precondition(format!("job {:?} {why}", key.1));
            let tty = job.tty.as_ref().ok_or_else(|| refuse("has no terminal"))?;
            if !job.status.running {
                return Err(refuse("has finished"));
            }
            Arc::clone(tty)
        };
        let failed = |e: std::io::Error| {
            Status::failed_precondition(format!("write to job {:?}: {e}", key.1))
        };
        if let Some(size) = req.resize {
            terminal.resize(size).map_err(failed)?;
        }
        if !req.data.is_empty() {
            tokio::time::timeout(self.0.config.input_grace, terminal.write(&req.data))
                .await
                .map_err(|_| {
                    Status::deadline_exceeded(format!("job {:?} does not read its input", key.1))
                })?
                .map_err(failed)?;
        }
        Ok(JobInputResponse {})
    }
}

impl Shared {
    fn change(
        &self,
        state: &mut State,
        key: &Key,
        edit: impl FnOnce(&mut JobStatus),
    ) -> Option<JobStatus> {
        let job = state.jobs.get_mut(key)?;
        edit(&mut job.status);
        self.seq.send_modify(|seq| {
            *seq += 1;
            job.status.seq = *seq;
        });
        Some(job.view())
    }

    fn trim(&self, state: &mut State, owner: &str) {
        let mut finished: Vec<(u64, Key)> = state
            .jobs
            .iter()
            .filter(|(_, job)| !job.status.running)
            .map(|(key, job)| (job.status.seq, key.clone()))
            .collect();
        finished.sort();
        let mut stored: u64 = state.jobs.values().map(Job::stored).sum();
        let mut kept = state.jobs.keys().filter(|key| key.0 == owner).count();
        for (_, key) in finished {
            if stored > self.config.output_max
                && let Some(job) = state.jobs.get_mut(&key)
            {
                stored -= job.stored();
                job.remove_output();
            }
            if kept > self.config.kept_max
                && key.0 == owner
                && let Some(mut job) = state.jobs.remove(&key)
            {
                stored -= job.stored();
                job.remove_output();
                kept -= 1;
            }
        }
    }

    fn spawn(
        &self,
        req: &JobStartRequest,
        out: &Arc<Capture>,
        err: &Arc<Capture>,
    ) -> Result<Started, Status> {
        let failed = |e: std::io::Error| Status::failed_precondition(format!("cannot start: {e}"));
        std::fs::create_dir_all(&self.config.dir).map_err(failed)?;
        let mut cmd = Command::new(crate::exec::shell());
        cmd.arg("-lc")
            .arg(&req.cmd)
            .env_clear()
            .env("PATH", crate::init::PATH)
            .env("LANG", "C.UTF-8");
        if self.config.as_user {
            let user = crate::exec::user(&req.user)?;
            cmd.uid(user.uid.as_raw())
                .gid(user.gid.as_raw())
                .env("HOME", &user.dir)
                .env("USER", &user.name)
                .env("LOGNAME", &user.name);
        }
        cmd.current_dir(crate::exec::cwd(&req.cwd));
        if let Some(size) = req.tty {
            return self.spawn_on_terminal(cmd, size, req, out, err);
        }
        let files = (out.create().map_err(failed)?, err.create().map_err(failed)?);
        let pipe = || nix::unistd::pipe2(OFlag::O_CLOEXEC).map_err(|e| failed(e.into()));
        let ((out_read, out_write), (err_read, err_write)) = (pipe()?, pipe()?);
        cmd.envs(&req.env)
            .stdin(Stdio::null())
            .stdout(Stdio::from(out_write))
            .stderr(Stdio::from(err_write))
            .process_group(0);
        if req.no_new_privs {
            crate::exec::no_new_privs(&mut cmd);
        }
        let out_read = Receiver::from_owned_fd(out_read).map_err(failed)?;
        let err_read = Receiver::from_owned_fd(err_read).map_err(failed)?;
        let (pid, exit) = self.launch(cmd)?;
        tokio::spawn(Arc::clone(out).pump(out_read, files.0));
        tokio::spawn(Arc::clone(err).pump(err_read, files.1));
        Ok(Started {
            pid,
            tty: None,
            exit,
        })
    }

    fn spawn_on_terminal(
        &self,
        mut cmd: Command,
        size: PtySize,
        req: &JobStartRequest,
        out: &Arc<Capture>,
        err: &Arc<Capture>,
    ) -> Result<Started, Status> {
        let file = out
            .create()
            .map_err(|e| Status::failed_precondition(format!("cannot start: {e}")))?;
        cmd.env("TERM", pty::TERM).envs(&req.env);
        let (terminal, master) = Terminal::open(&mut cmd, size, req.no_new_privs)?;
        let (pid, exit) = self.launch(cmd)?;
        tokio::spawn(Arc::clone(out).pump_terminal(master, file));
        err.end();
        Ok(Started {
            pid,
            tty: Some(Arc::new(terminal)),
            exit,
        })
    }

    fn launch(&self, cmd: Command) -> Result<(u32, oneshot::Receiver<ExitStatus>), Status> {
        let (tx, exit) = oneshot::channel();
        let pid = self
            .reaper
            .spawn(cmd, move |status| {
                let _ = tx.send(status);
            })
            .map_err(|e| Status::failed_precondition(format!("cannot start: {e}")))?;
        Ok((pid, exit))
    }

    async fn follow(
        self: Arc<Self>,
        key: Key,
        started: Started,
        stop: Arc<Notify>,
        out: Arc<Capture>,
        err: Arc<Capture>,
        timeout_ms: u32,
    ) {
        let began = Instant::now();
        let Started { pid, tty, mut exit } = started;
        let deadline = async {
            match timeout_ms {
                0 => std::future::pending().await,
                ms => tokio::time::sleep(Duration::from_millis(ms.into())).await,
            }
        };
        let mut timed_out = false;
        let ended = tokio::select! {
            status = &mut exit => Some(status),
            () = deadline => {
                timed_out = true;
                None
            }
            () = stop.notified() => None,
        };
        let ended = match ended {
            Some(status) => status,
            None => {
                signal_group(pid, Signal::SIGTERM);
                let ended = tokio::time::timeout(self.config.stop_grace, &mut exit).await;
                signal_group(pid, Signal::SIGKILL);
                match ended {
                    Ok(status) => status,
                    Err(_) => exit.await,
                }
            }
        };
        let status = ended.unwrap_or_else(|_| ExitStatus::from_raw(KILLED));
        let duration = began.elapsed();
        let drained = async { tokio::join!(out.drained(), err.drained()) };
        let _ = tokio::time::timeout(self.config.drain_grace, drained).await;
        let mut state = lock(&self.state);
        self.change(&mut state, &key, |job| {
            job.running = false;
            job.exit_code = status.code();
            job.signal = status.signal();
            job.timed_out = timed_out;
            job.finished_at_ms = now_ms();
            job.duration_ms = u64::try_from(duration.as_millis()).unwrap_or(u64::MAX);
        });
        if let Some(tty) = tty {
            tty.close();
        }
        out.close();
        err.close();
        self.trim(&mut state, &key.0);
    }
}

#[tonic::async_trait]
impl jobs_server::Jobs for Jobs {
    async fn start(
        &self,
        req: Request<JobStartRequest>,
    ) -> Result<Response<JobStartResponse>, Status> {
        Self::start(self, req.into_inner()).map(Response::new)
    }

    async fn list(
        &self,
        req: Request<JobsListRequest>,
    ) -> Result<Response<JobsListResponse>, Status> {
        Self::list(self, &req.into_inner()).await.map(Response::new)
    }

    async fn cancel(&self, req: Request<JobRequest>) -> Result<Response<JobStatus>, Status> {
        Self::cancel(self, req.into_inner()).map(Response::new)
    }

    async fn output(
        &self,
        req: Request<JobOutputRequest>,
    ) -> Result<Response<JobOutputResponse>, Status> {
        Self::output(self, req.into_inner())
            .await
            .map(Response::new)
    }

    async fn input(
        &self,
        req: Request<JobInputRequest>,
    ) -> Result<Response<JobInputResponse>, Status> {
        Self::input(self, req.into_inner()).await.map(Response::new)
    }
}
