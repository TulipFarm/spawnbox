use std::collections::HashMap;
use std::io::{self, Read, Write};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::{Context, Result, bail};
use axum::body::{Body, Bytes};
use futures_util::stream::BoxStream;
use futures_util::{Stream, StreamExt};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use tokio::sync::{OwnedSemaphorePermit, RwLockWriteGuard, Semaphore, mpsc};
use tokio::task::JoinHandle;

use super::migrate::{
    ChannelReader, ChannelWriter, MAX_HEADER, ZSTD_LEVEL, json_body, ok_or_error,
};
use super::primary::primary;
use super::volumes::{FILE, export, import, targets};
use crate::db::{self, NodeRow, VolumeBackup, backup_state, node_state};
use crate::events::Origin;
use crate::ids;
use crate::model::{ApiError, Code, CreateVolume};
use crate::runtime::now_ms;
use crate::secretbox::SecretBox;
use crate::server::{App, AppState};
use crate::store::{BuildStore, Hashed, MAGIC as BLOB_MAGIC};
use crate::tenancy::Tenant;

const MAGIC: &[u8; 8] = b"SBXVOLB1";
const CHUNK: usize = 1024 * 1024;
const SEAL_BYTES: usize = 28;
const MAX_KEY: usize = 256;
const AT_ONCE: usize = 4;
const WATCH_EVERY: Duration = Duration::from_secs(5);
const RECORD_TRIES: u32 = 30;

pub struct Backups {
    store: Option<Arc<BuildStore>>,
    slots: Arc<Semaphore>,
    gate: tokio::sync::Mutex<()>,
    stops: Mutex<HashMap<String, Arc<AtomicBool>>>,
}

impl Backups {
    pub fn new(store: Option<Arc<BuildStore>>) -> Self {
        Self {
            store,
            slots: Arc::new(Semaphore::new(AT_ONCE)),
            gate: tokio::sync::Mutex::default(),
            stops: Mutex::default(),
        }
    }

    fn store(&self) -> Result<Arc<BuildStore>, ApiError> {
        self.store.clone().ok_or_else(|| {
            ApiError::new(
                Code::Conflict,
                "volume backups need an object store; start the server with --build-store",
            )
        })
    }

    fn slot(&self) -> Result<OwnedSemaphorePermit, ApiError> {
        Arc::clone(&self.slots).try_acquire_owned().map_err(|_| {
            ApiError::new(
                Code::TooManyRequests,
                format!("{AT_ONCE} volume backups and restores are already running; try again when one finishes"),
            )
        })
    }

    fn stops(&self) -> std::sync::MutexGuard<'_, HashMap<String, Arc<AtomicBool>>> {
        self.stops.lock().unwrap_or_else(|e| e.into_inner())
    }
}

struct Fault {
    why: &'static str,
    detail: String,
}

fn fault(why: &'static str) -> impl Fn(anyhow::Error) -> Fault {
    move |error| Fault {
        why,
        detail: format!("{error:#}"),
    }
}

fn api_fault(why: &'static str) -> impl Fn(ApiError) -> Fault {
    move |error| Fault {
        why,
        detail: error.message,
    }
}

const NO_STORE: &str = "the object store did not accept the backup";
const NO_SOURCE: &str = "the volume could not be read from its host";
const BAD_COPY: &str = "the copy did not match the volume";
const BAD_BACKUP: &str =
    "the backup is missing or damaged, or was made with another secrets key; the volume was not changed";
const NO_PLACE: &str = "the restored volume could not be written to its host";
const HOST_LEFT: &str = "the host left the fleet during the restore";
const BROKE: &str = "the server failed; see its log";

async fn volume_lock(app: &App) -> Option<RwLockWriteGuard<'_, ()>> {
    match primary(app) {
        Ok(p) => Some(p.volume_lock.write().await),
        Err(_) => None,
    }
}

fn ready_node(app: &App, id: &str) -> Result<Option<NodeRow>, ApiError> {
    Ok(app
        .db
        .get_node(id)?
        .filter(|n| n.state == node_state::READY))
}

async fn while_ready<T>(app: &App, node: Option<&NodeRow>, work: impl Future<Output = T>) -> Result<T> {
    let Some(node) = node else {
        return Ok(work.await);
    };
    let gone = async {
        loop {
            tokio::time::sleep(WATCH_EVERY).await;
            if matches!(ready_node(app, &node.id), Ok(None)) {
                return;
            }
        }
    };
    tokio::select! {
        done = work => Ok(done),
        () = gone => bail!("node {} cannot be reached", node.id),
    }
}

async fn record<T>(what: &str, id: &str, write: impl Fn() -> db::Result<T>) -> Option<T> {
    for _ in 0..RECORD_TRIES {
        match write() {
            Ok(done) => return Some(done),
            Err(error) => eprintln!("record {what} {id}: {error}"),
        }
        tokio::time::sleep(Duration::from_secs(2)).await;
    }
    None
}

pub async fn create(
    app: &AppState,
    origin: &Origin,
    tenant: &str,
    name: &str,
) -> Result<VolumeBackup, ApiError> {
    let volume = app.volumes.get(tenant, name)?;
    let store = app.backups.store()?;
    let permit = app.backups.slot()?;
    let lock = volume_lock(app).await;
    let volume = app.volumes.get(tenant, &volume.name)?;
    if volume.state != db::VolumeState::Ready {
        let why = match volume.state {
            db::VolumeState::Restoring => db::Busy::Restoring,
            _ => db::Busy::NotRestored,
        };
        return Err(crate::volumes::busy(name, why));
    }
    let Some(backend) = volume.backend.clone() else {
        return Err(ApiError::new(
            Code::Conflict,
            format!("volume {name:?} was never mounted, so it has nothing to back up"),
        ));
    };
    let from = match &volume.node {
        None => None,
        Some(node) => Some(
            ready_node(app, node)?.ok_or_else(|| crate::volumes::volume_unavailable(name))?,
        ),
    };
    let backup = VolumeBackup {
        id: ids::new_id("vbk").map_err(ApiError::internal)?,
        tenant: volume.tenant.clone(),
        volume: volume.id.clone(),
        name: volume.name.clone(),
        size_gib: volume.size_gib,
        backend,
        state: backup_state::CREATING.to_owned(),
        stored_bytes: 0,
        error: None,
        created_at: now_ms(),
        finished_at: None,
    };
    app.db
        .begin_volume_backup(&backup)?
        .map_err(|why| crate::volumes::blocked(name, why, "pause does not help; delete or stop the sandbox that writes to it"))?;
    drop(lock);
    let stop = Arc::new(AtomicBool::new(false));
    app.backups
        .stops()
        .insert(backup.id.clone(), Arc::clone(&stop));
    let (app, origin, row) = (Arc::clone(app), origin.clone(), backup.clone());
    tokio::spawn(async move {
        let _permit = permit;
        let copied = {
            let (app, row, store) = (Arc::clone(&app), row.clone(), Arc::clone(&store));
            tokio::spawn(async move { copy_out(&app, &store, &row, from.as_ref(), &stop).await })
                .await
                .unwrap_or_else(|e| Err(fault(BROKE)(e.into())))
        };
        finish_backup(&app, &origin, &store, &row, copied).await;
    });
    Ok(backup)
}

async fn finish_backup(
    app: &App,
    origin: &Origin,
    store: &BuildStore,
    backup: &VolumeBackup,
    copied: Result<u64, Fault>,
) {
    if let Err(fault) = &copied {
        eprintln!("back up {}: {}: {}", backup.id, fault.why, fault.detail);
    }
    let stored = copied.as_ref().map(|n| *n).map_err(|f| f.why);
    let recorded = record("backup", &backup.id, || {
        app.db.finish_volume_backup(&backup.id, stored, now_ms())
    })
    .await;
    app.backups.stops().remove(&backup.id);
    match (recorded, stored) {
        (Some(true), Ok(bytes)) => {
            crate::metrics::inc("spawnbox_volume_backups_total", result_label("ok"));
            let mut attrs = attrs(backup);
            attrs["stored_bytes"] = json!(bytes);
            app.sandboxes.hub.record(
                "volume.backed_up",
                origin,
                Some(&backup.tenant),
                None,
                attrs,
            );
        }
        (Some(true), Err(why)) => {
            crate::metrics::inc("spawnbox_volume_backups_total", result_label("failed"));
            let mut attrs = attrs(backup);
            attrs["error"] = json!(why);
            app.sandboxes.hub.record(
                "volume.backup_failed",
                origin,
                Some(&backup.tenant),
                None,
                attrs,
            );
        }
        (Some(false), _) => {
            if let Err(error) = store.delete_backup(&backup.id).await {
                eprintln!("delete the object of backup {}: {error:#}", backup.id);
            }
        }
        (None, _) => {}
    }
}

fn result_label(result: &str) -> crate::metrics::Labels {
    vec![("result", result.to_owned())]
}

pub fn attrs(backup: &VolumeBackup) -> Value {
    json!({
        "name": backup.name,
        "id": backup.volume,
        "backup": backup.id,
        "size_gib": backup.size_gib,
    })
}

async fn copy_out(
    app: &App,
    store: &BuildStore,
    backup: &VolumeBackup,
    from: Option<&NodeRow>,
    stop: &AtomicBool,
) -> Result<u64, Fault> {
    let bytes = u64::from(backup.size_gib) << 30;
    let body = match from {
        None => export(app, &backup.volume).map_err(api_fault(NO_SOURCE))?,
        Some(node) => {
            let p = primary(app).map_err(api_fault(NO_SOURCE))?;
            let asked = json_body(&json!({ "id": backup.volume }));
            let sent = async {
                let resp = p.send(node, "/fleet/v1/volumes/export", asked).await?;
                ok_or_error(node, resp).await
            };
            while_ready(app, from, sent)
                .await
                .map_err(fault(NO_SOURCE))?
                .map_err(api_fault(NO_SOURCE))?
                .into_body()
        }
    };
    let mut input = body.into_data_stream();
    let next = async || {
        if stop.load(Ordering::SeqCst) {
            bail!("the backup was deleted");
        }
        match while_ready(app, from, input.next()).await? {
            Some(chunk) => Ok(Some(chunk?)),
            None => Ok(None),
        }
    };
    let mut out = store
        .write_backup(&backup.id, bytes)
        .await
        .map_err(fault(NO_STORE))?;
    match seal_all(app.secrets.sbox(), backup, next, &mut out).await {
        Ok(()) => out
            .finish()
            .await
            .map_err(fault(NO_STORE)),
        Err(error) => {
            out.abort().await;
            Err(error)
        }
    }
}

trait Sink {
    async fn put(&mut self, bytes: &[u8]) -> Result<()>;
}

impl Sink for crate::store::BackupWriter {
    async fn put(&mut self, bytes: &[u8]) -> Result<()> {
        self.write(bytes).await
    }
}

async fn seal_all(
    main: &SecretBox,
    backup: &VolumeBackup,
    mut next: impl AsyncFnMut() -> Result<Option<Bytes>>,
    out: &mut impl Sink,
) -> Result<(), Fault> {
    let (mut sealer, head) =
        Sealer::start(main, &backup.tenant, &backup.id).map_err(|e| fault(BROKE)(e.into()))?;
    out.put(&head).await.map_err(fault(NO_STORE))?;
    let (tx, rx) = mpsc::channel(8);
    let (id, bytes) = (backup.volume.clone(), u64::from(backup.size_gib) << 30);
    let check = tokio::task::spawn_blocking(move || {
        relay(ChannelReader::new(rx), &mut io::sink(), bytes, |volume| {
            if volume.id != id {
                bail!("the host sent another volume");
            }
            Ok(volume)
        })
    });
    let mut buf = Vec::with_capacity(2 * CHUNK);
    loop {
        let Some(chunk) = next().await.map_err(fault(NO_SOURCE))? else {
            break;
        };
        buf.extend_from_slice(&chunk);
        if tx.send(Ok(chunk)).await.is_err() {
            break;
        }
        let mut done = 0;
        while buf.len() - done > CHUNK {
            let frame = sealer
                .frame(&buf[done..done + CHUNK], false)
                .map_err(|e| fault(BROKE)(e.into()))?;
            out.put(&frame).await.map_err(fault(NO_STORE))?;
            done += CHUNK;
        }
        buf.drain(..done);
    }
    drop(tx);
    check
        .await
        .map_err(|e| fault(BROKE)(e.into()))?
        .map_err(fault(BAD_COPY))?;
    let frame = sealer
        .frame(&buf, true)
        .map_err(|e| fault(BROKE)(e.into()))?;
    out.put(&frame).await.map_err(fault(NO_STORE))
}

fn key_label(tenant: &str, id: &str) -> String {
    format!("volume-backup-key:v1:{tenant}:{id}")
}

fn frame_label(id: &str, index: u64, last: bool) -> String {
    let end = if last { "last" } else { "more" };
    format!("volume-backup:v1:{id}:{index}:{end}")
}

struct Sealer {
    key: SecretBox,
    id: String,
    index: u64,
}

impl Sealer {
    fn start(main: &SecretBox, tenant: &str, id: &str) -> Result<(Self, Vec<u8>)> {
        let key = ids::random::<32>()?;
        let sealed = main.seal(&key_label(tenant, id), &key)?;
        let mut head = MAGIC.to_vec();
        head.extend_from_slice(&u16::try_from(sealed.len())?.to_le_bytes());
        head.extend_from_slice(&sealed);
        let sealer = Self {
            key: SecretBox::new(&key)?,
            id: id.to_owned(),
            index: 0,
        };
        Ok((sealer, head))
    }

    fn frame(&mut self, chunk: &[u8], last: bool) -> Result<Vec<u8>> {
        let sealed = self
            .key
            .seal(&frame_label(&self.id, self.index, last), chunk)?;
        self.index += 1;
        let mut frame = u32::try_from(sealed.len())?.to_le_bytes().to_vec();
        frame.extend_from_slice(&sealed);
        Ok(frame)
    }
}

struct Sealed<S> {
    input: S,
    buf: Vec<u8>,
    at: usize,
}

impl<S: Stream<Item = Result<Bytes>> + Unpin> Sealed<S> {
    async fn has(&mut self, n: usize) -> Result<bool> {
        while self.buf.len() - self.at < n {
            self.buf.drain(..self.at);
            self.at = 0;
            match self.input.next().await {
                Some(chunk) => self.buf.extend_from_slice(&chunk?),
                None => return Ok(false),
            }
        }
        Ok(true)
    }

    async fn take(&mut self, n: usize) -> Result<&[u8]> {
        if !self.has(n).await? {
            bail!("the backup is cut short");
        }
        let start = self.at;
        self.at += n;
        Ok(&self.buf[start..start + n])
    }
}

async fn open_all(
    main: &SecretBox,
    tenant: &str,
    id: &str,
    input: impl Stream<Item = Result<Bytes>> + Unpin,
    tx: &mpsc::Sender<io::Result<Bytes>>,
) -> Result<()> {
    let mut input = Sealed {
        input,
        buf: Vec::new(),
        at: 0,
    };
    if input.take(MAGIC.len()).await? != MAGIC {
        bail!("this is not a volume backup");
    }
    let len = usize::from(u16::from_le_bytes(input.take(2).await?.try_into()?));
    if len > MAX_KEY {
        bail!("the backup key is too long");
    }
    let key = main
        .open(&key_label(tenant, id), input.take(len).await?)
        .context("the backup was made with another secrets key, or for another tenant")?;
    let key = SecretBox::new(&key)?;
    for index in 0.. {
        let len = usize::try_from(u32::from_le_bytes(input.take(4).await?.try_into()?))?;
        if len > CHUNK + SEAL_BYTES {
            bail!("the backup has a chunk that is too long");
        }
        let sealed = input.take(len).await?.to_vec();
        let last = !input.has(1).await?;
        let chunk = key
            .open(&frame_label(id, index, last), &sealed)
            .with_context(|| format!("chunk {index} of the backup is damaged or out of place"))?;
        if tx.send(Ok(Bytes::from(chunk))).await.is_err() || last {
            break;
        }
    }
    Ok(())
}

fn relay(
    input: impl Read,
    out: &mut impl Write,
    bytes: u64,
    header: impl FnOnce(db::Volume) -> Result<db::Volume>,
) -> Result<()> {
    let mut input = Hashed {
        inner: zstd::Decoder::new(input)?,
        hasher: Sha256::new(),
    };
    let mut out = Hashed {
        inner: out,
        hasher: Sha256::new(),
    };
    let len = u32::from_le_bytes(take(&mut input)?);
    if len > MAX_HEADER {
        bail!("package header is too large");
    }
    let mut json = vec![0; usize::try_from(len)?];
    input.read_exact(&mut json)?;
    let volume = header(serde_json::from_slice(&json).context("package header")?)?;
    let json = serde_json::to_vec(&volume)?;
    out.write_all(&u32::try_from(json.len())?.to_le_bytes())?;
    out.write_all(&json)?;
    let mut seen = false;
    loop {
        let len = u16::from_le_bytes(take(&mut input)?);
        if len == 0 {
            break;
        }
        let mut name = vec![0; usize::from(len)];
        input.read_exact(&mut name)?;
        if seen || name != FILE.as_bytes() {
            bail!("package has an unknown file");
        }
        seen = true;
        out.write_all(&len.to_le_bytes())?;
        out.write_all(&name)?;
        relay_disk(&mut input, &mut out, bytes).context("read the volume")?;
    }
    if !seen {
        bail!("package has no volume");
    }
    let Hashed { mut inner, hasher } = input;
    let sum: [u8; 32] = take(&mut inner)?;
    if sum[..] != hasher.finalize()[..] {
        bail!("package does not match its SHA-256");
    }
    if inner.read(&mut [0; 1])? != 0 {
        bail!("package has data after its end");
    }
    out.write_all(&0u16.to_le_bytes())?;
    let Hashed { inner, hasher } = out;
    inner.write_all(&hasher.finalize())?;
    Ok(())
}

fn take<const N: usize>(input: &mut impl Read) -> io::Result<[u8; N]> {
    let mut bytes = [0; N];
    input.read_exact(&mut bytes)?;
    Ok(bytes)
}

fn relay_disk(input: &mut impl Read, out: &mut impl Write, bytes: u64) -> Result<()> {
    let magic: [u8; 8] = take(input)?;
    if &magic != BLOB_MAGIC {
        bail!("malformed blob");
    }
    out.write_all(&magic)?;
    let mut buf = vec![0; CHUNK];
    let mut last_end = 0;
    loop {
        let offset = u64::from_le_bytes(take(input)?);
        let len = u64::from_le_bytes(take(input)?);
        out.write_all(&offset.to_le_bytes())?;
        out.write_all(&len.to_le_bytes())?;
        if len == 0 {
            if offset != bytes {
                bail!("the volume has {offset} bytes, not {bytes}");
            }
            return Ok(());
        }
        let end = offset.checked_add(len).context("malformed blob")?;
        if offset < last_end || end > bytes {
            bail!("malformed blob");
        }
        let mut left = len;
        while left > 0 {
            let n = usize::try_from(left).unwrap_or(usize::MAX).min(buf.len());
            input.read_exact(&mut buf[..n])?;
            out.write_all(&buf[..n])?;
            left -= n as u64;
        }
        last_end = end;
    }
}

fn rewrite(
    input: impl Read,
    out: impl Write,
    bytes: u64,
    header: impl FnOnce(db::Volume) -> Result<db::Volume>,
) -> Result<()> {
    let mut encoder = zstd::Encoder::new(out, ZSTD_LEVEL)?;
    encoder.include_checksum(true)?;
    relay(input, &mut encoder, bytes, header)?;
    encoder.finish()?.flush()?;
    Ok(())
}

fn open_package(
    app: &AppState,
    backup: &VolumeBackup,
    into: db::Volume,
    input: BoxStream<'static, Result<Bytes>>,
) -> (Body, JoinHandle<Result<()>>) {
    let (tx, rx) = mpsc::channel(8);
    let (opener, row) = (Arc::clone(app), backup.clone());
    tokio::spawn(async move {
        let main = opener.secrets.sbox();
        if let Err(error) = open_all(main, &row.tenant, &row.id, input, &tx).await {
            let _ = tx
                .send(Err(io::Error::other(format!("{error:#}"))))
                .await;
        }
    });
    let (out_tx, out_rx) = mpsc::channel(8);
    let (source, bytes) = (backup.volume.clone(), u64::from(backup.size_gib) << 30);
    let relayed = tokio::task::spawn_blocking(move || {
        let done = rewrite(
            ChannelReader::new(rx),
            ChannelWriter::new(out_tx.clone()),
            bytes,
            |volume| {
                if volume.id != source {
                    bail!("the backup holds another volume");
                }
                Ok(into)
            },
        );
        if let Err(error) = &done {
            let _ = out_tx.blocking_send(Err(io::Error::other(format!("{error:#}"))));
        }
        done
    });
    let body = Body::from_stream(tokio_stream::wrappers::ReceiverStream::new(out_rx));
    (body, relayed)
}

fn reader_left(error: &anyhow::Error) -> bool {
    error
        .chain()
        .filter_map(|e| e.downcast_ref::<io::Error>())
        .any(|e| e.kind() == io::ErrorKind::BrokenPipe)
}

fn usable(app: &App, tenant: &str, id: &str) -> Result<VolumeBackup, ApiError> {
    let backup = get(app, tenant, id)?;
    match backup.state.as_str() {
        backup_state::READY => Ok(backup),
        backup_state::CREATING => Err(ApiError::new(
            Code::Conflict,
            format!("backup {id} is not finished; try again when its state is ready"),
        )),
        _ => Err(ApiError::new(
            Code::Conflict,
            format!("backup {id} failed and cannot be restored"),
        )),
    }
}

pub fn get(app: &App, tenant: &str, id: &str) -> Result<VolumeBackup, ApiError> {
    let missing = || ApiError::new(Code::NotFound, format!("backup {id:?} not found"));
    if !ids::is_valid_id("vbk", id) {
        return Err(missing());
    }
    app.db.volume_backup(tenant, id)?.ok_or_else(missing)
}

fn target(
    app: &App,
    backend: &str,
    home: Option<&db::Volume>,
) -> Result<Option<NodeRow>, ApiError> {
    if let Some(volume) = home.filter(|v| v.backend.as_deref() == Some(backend))
        && let Some(node) = &volume.node
        && let Some(row) = ready_node(app, node)?
        && !row.draining
    {
        return Ok(Some(row));
    }
    if app.volumes.backend().name() == backend {
        return Ok(None);
    }
    let Ok(p) = primary(app) else {
        return Err(ApiError::new(
            Code::Conflict,
            format!(
                "the backup is of a {backend} volume, and this host runs {}",
                app.volumes.backend().name()
            ),
        ));
    };
    targets(app, p, "")
        .into_iter()
        .find_map(|(node, capacity)| node.filter(|_| capacity.backend == backend))
        .map(Some)
        .ok_or_else(|| {
            ApiError::new(
                Code::NoCapacity,
                format!("no ready host has the {backend} backend of this backup"),
            )
        })
}

pub async fn create_volume(
    app: &AppState,
    origin: &Origin,
    tenant: &Tenant,
    req: &CreateVolume,
    from: &str,
) -> Result<db::Volume, ApiError> {
    req.check()?;
    let store = app.backups.store()?;
    let _gate = app.backups.gate.lock().await;
    let backup = usable(app, &tenant.id, from)?;
    if let Some(size) = req.size_gib
        && size != backup.size_gib
    {
        return Err(ApiError::invalid(format!(
            "size_gib must be {}, the size of the backup, or left out",
            backup.size_gib
        )));
    }
    let to = target(app, &backup.backend, None)?;
    let permit = app.backups.slot()?;
    let volume = app.volumes.create(tenant, req, Some(&backup))?;
    start_restore(app, origin, store, backup, volume.clone(), to, permit);
    Ok(volume)
}

pub async fn restore(
    app: &AppState,
    origin: &Origin,
    tenant: &str,
    name: &str,
    from: &str,
) -> Result<db::Volume, ApiError> {
    app.volumes.get(tenant, name)?;
    let store = app.backups.store()?;
    let _gate = app.backups.gate.lock().await;
    let backup = usable(app, tenant, from)?;
    let lock = volume_lock(app).await;
    let volume = app.volumes.get(tenant, name)?;
    if volume.size_gib != backup.size_gib {
        return Err(ApiError::invalid(format!(
            "volume {name:?} has {} GiB and the backup has {}; they must be the same size",
            volume.size_gib, backup.size_gib
        )));
    }
    let to = target(app, &backup.backend, Some(&volume))?;
    let permit = app.backups.slot()?;
    app.db
        .begin_volume_restore(&volume.id, &backup.id)?
        .map_err(|why| crate::volumes::blocked(name, why, "delete or stop those sandboxes first"))?;
    drop(lock);
    let shown = app.volumes.get(tenant, name)?;
    start_restore(app, origin, store, backup, volume, to, permit);
    Ok(shown)
}

fn start_restore(
    app: &AppState,
    origin: &Origin,
    store: Arc<BuildStore>,
    backup: VolumeBackup,
    volume: db::Volume,
    to: Option<NodeRow>,
    permit: OwnedSemaphorePermit,
) {
    let (app, origin) = (Arc::clone(app), origin.clone());
    tokio::spawn(async move {
        let _permit = permit;
        let restored = {
            let (app, backup, volume) = (Arc::clone(&app), backup.clone(), volume.clone());
            tokio::spawn(
                async move { copy_in(&app, &store, &backup, &volume, to.as_ref()).await },
            )
            .await
            .unwrap_or_else(|e| Err(fault(BROKE)(e.into())))
        };
        let mut attrs = json!({
            "name": volume.name,
            "id": volume.id,
            "backup": backup.id,
            "size_gib": volume.size_gib,
        });
        let (event, result) = match restored {
            Ok(()) => ("volume.restored", "ok"),
            Err(fault) => {
                eprintln!("restore {}: {}: {}", volume.id, fault.why, fault.detail);
                record("restore", &volume.id, || {
                    app.db.fail_volume_restore(&volume.id, fault.why)
                })
                .await;
                attrs["error"] = json!(fault.why);
                ("volume.restore_failed", "failed")
            }
        };
        crate::metrics::inc("spawnbox_volume_restores_total", result_label(result));
        app.sandboxes
            .hub
            .record(event, &origin, Some(&volume.tenant), None, attrs);
    });
}

async fn copy_in(
    app: &AppState,
    store: &BuildStore,
    backup: &VolumeBackup,
    volume: &db::Volume,
    to: Option<&NodeRow>,
) -> Result<(), Fault> {
    let input = store
        .read_backup(&backup.id)
        .await
        .map_err(fault(BAD_BACKUP))?;
    let into = db::Volume {
        node: None,
        backend: Some(backup.backend.clone()),
        ..volume.clone()
    };
    let (body, relayed) = open_package(app, backup, into, input);
    let placed = match to {
        None => import(app, body).await.map(|_| ()).map_err(api_fault(NO_PLACE)),
        Some(node) => {
            let p = primary(app).map_err(api_fault(NO_PLACE))?;
            let sent = async {
                let resp = p.send(node, "/fleet/v1/volumes/import", body).await?;
                ok_or_error(node, resp).await.map(|_| ())
            };
            match while_ready(app, to, sent).await {
                Ok(sent) => sent.map_err(api_fault(NO_PLACE)),
                Err(error) => Err(fault(HOST_LEFT)(error)),
            }
        }
    };
    match relayed.await {
        Err(error) => return Err(fault(BROKE)(error.into())),
        Ok(Err(error)) if !reader_left(&error) => return Err(fault(BAD_BACKUP)(error)),
        Ok(_) => {}
    }
    placed?;
    let was_home = volume.backend.is_some() && volume.node.as_ref() == to.map(|n| &n.id);
    let lock = volume_lock(app).await;
    if let Some(node) = to {
        let row = ready_node(app, &node.id).map_err(api_fault(BROKE))?;
        if row.is_none_or(|row| row.draining && !was_home) {
            drop(lock);
            drop_copy(app, to, &volume.id).await;
            return Err(fault(HOST_LEFT)(anyhow::anyhow!(
                "node {} is not ready",
                node.id
            )));
        }
    }
    let home = to.map(|n| n.id.as_str());
    let finished = record("restore", &volume.id, || {
        app.db
            .finish_volume_restore(&volume.id, home, &backup.backend)
    })
    .await;
    if finished != Some(true) {
        return Err(fault(BROKE)(anyhow::anyhow!(
            "the restore could not be recorded"
        )));
    }
    drop(lock);
    if volume.backend.is_some() && !was_home {
        let old = match &volume.node {
            None => None,
            Some(node) => match ready_node(app, node) {
                Ok(Some(row)) => Some(row),
                _ => return Ok(()),
            },
        };
        drop_copy(app, old.as_ref(), &volume.id).await;
    }
    Ok(())
}

async fn drop_copy(app: &App, at: Option<&NodeRow>, id: &str) {
    let Some(node) = at else {
        app.volumes.remove_file(id);
        return;
    };
    let Ok(p) = primary(app) else { return };
    let dropped: Result<Value, _> = p
        .call(node, "/fleet/v1/volumes/drop", &json!({ "id": id }))
        .await;
    if let Err(error) = dropped {
        eprintln!("remove volume {id} on {}: {}", node.id, error.message);
    }
}

pub async fn delete(app: &App, tenant: &str, id: &str) -> Result<VolumeBackup, ApiError> {
    let _gate = app.backups.gate.lock().await;
    let backup = get(app, tenant, id)?;
    let store = app.backups.store()?;
    let restoring = app.db.restores_from(id)?;
    if !restoring.is_empty() {
        return Err(ApiError::new(
            Code::Conflict,
            format!(
                "backup {id} is being restored to {}; try again when that finishes",
                restoring.join(", ")
            ),
        ));
    }
    if let Some(stop) = app.backups.stops().get(id) {
        stop.store(true, Ordering::SeqCst);
    }
    store.delete_backup(id).await.map_err(|error| {
        eprintln!("delete the object of backup {id}: {error:#}");
        ApiError::internal("the object store did not delete the backup; try again")
    })?;
    app.db.delete_volume_backup(id)?;
    Ok(backup)
}
