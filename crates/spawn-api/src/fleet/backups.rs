use std::collections::HashMap;
use std::io::{self, Read, Write};
use std::pin::pin;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::{Context, Result, bail};
use axum::body::{Body, Bytes};
use futures_util::stream::BoxStream;
use futures_util::{Stream, StreamExt, stream};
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
use crate::secrets::Secrets;
use crate::server::{App, AppState};
use crate::store::{BackupWriter, BuildStore, Hashed, MAGIC as BLOB_MAGIC};
use crate::tenancy::Tenant;

const MAGIC: &[u8; 8] = b"SBXVOLB1";
const CHUNK: usize = 1024 * 1024;
const SEAL_BYTES: usize = 28;
const MAX_KEY: usize = 256;
const AT_ONCE: usize = 4;
const WATCH_EVERY: Duration = Duration::from_secs(5);
const RELAY_ENDS: Duration = Duration::from_secs(30);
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

const ADVICE: &str = "delete those sandboxes first";
const NO_STORE: &str = "the object store did not accept the backup";
const NO_SOURCE: &str = "the volume could not be read from its host";
const BAD_COPY: &str = "the copy did not match the volume";
const BAD_BACKUP: &str = "the backup is missing or damaged, or was made with another secrets key; the volume was not changed";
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

async fn while_ready<T>(
    app: &App,
    node: Option<&NodeRow>,
    work: impl Future<Output = T>,
) -> Result<T> {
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
    app.volumes.get(tenant, name)?;
    let store = app.backups.store()?;
    let permit = app.backups.slot()?;
    let lock = volume_lock(app).await;
    let volume = app.volumes.get(tenant, name)?;
    if let Some(why) = app.db.volume_work(&volume.id)? {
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
        Some(node) => {
            Some(ready_node(app, node)?.ok_or_else(|| crate::volumes::volume_unavailable(name))?)
        }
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
        .map_err(|why| crate::volumes::blocked(name, why, ADVICE))?;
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

fn attrs(backup: &VolumeBackup) -> Value {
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
    let input = stream::try_unfold(body.into_data_stream(), |mut input| async move {
        if stop.load(Ordering::SeqCst) {
            bail!("the backup was deleted");
        }
        let chunk = while_ready(app, from, input.next()).await?.transpose()?;
        Ok(chunk.map(|chunk| (chunk, input)))
    });
    let mut out = store
        .write_backup(&backup.id, bytes)
        .await
        .map_err(fault(NO_STORE))?;
    match seal_all(app.secrets.sbox(), backup, pin!(input), &mut out).await {
        Ok(()) => out.finish().await.map_err(fault(NO_STORE)),
        Err(error) => {
            out.abort().await;
            Err(error)
        }
    }
}

async fn seal_all(
    main: &SecretBox,
    backup: &VolumeBackup,
    mut input: impl Stream<Item = Result<Bytes>> + Unpin,
    out: &mut BackupWriter,
) -> Result<(), Fault> {
    let (mut sealer, head) =
        Sealer::start(main, &backup.tenant, &backup.id).map_err(fault(BROKE))?;
    out.write(&head).await.map_err(fault(NO_STORE))?;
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
    while let Some(chunk) = input.next().await {
        let chunk = chunk.map_err(fault(NO_SOURCE))?;
        buf.extend_from_slice(&chunk);
        if tx.send(Ok(chunk)).await.is_err() {
            break;
        }
        let mut done = 0;
        while buf.len() - done > CHUNK {
            let frame = sealer
                .frame(&buf[done..done + CHUNK], false)
                .map_err(fault(BROKE))?;
            out.write(&frame).await.map_err(fault(NO_STORE))?;
            done += CHUNK;
        }
        buf.drain(..done);
    }
    drop(tx);
    check
        .await
        .map_err(|e| fault(BROKE)(e.into()))?
        .map_err(fault(BAD_COPY))?;
    let frame = sealer.frame(&buf, true).map_err(fault(BROKE))?;
    out.write(&frame).await.map_err(fault(NO_STORE))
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
    secrets: &Arc<Secrets>,
    backup: &VolumeBackup,
    into: db::Volume,
    input: BoxStream<'static, Result<Bytes>>,
) -> (Body, JoinHandle<Result<()>>) {
    let (tx, rx) = mpsc::channel(8);
    let (secrets, row) = (Arc::clone(secrets), backup.clone());
    tokio::spawn(async move {
        if let Err(error) = open_all(secrets.sbox(), &row.tenant, &row.id, input, &tx).await {
            let _ = tx.send(Err(io::Error::other(format!("{error:#}")))).await;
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

pub fn of_volume(app: &App, tenant: &str, name: &str, id: &str) -> Result<VolumeBackup, ApiError> {
    get(app, tenant, id).and_then(|backup| {
        if backup.name == name {
            return Ok(backup);
        }
        Err(not_found(id))
    })
}

fn not_found(id: &str) -> ApiError {
    ApiError::new(Code::NotFound, format!("backup {id:?} not found"))
}

fn get(app: &App, tenant: &str, id: &str) -> Result<VolumeBackup, ApiError> {
    app.db
        .volume_backup(tenant, id)?
        .ok_or_else(|| not_found(id))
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
        .map_err(|why| crate::volumes::blocked(name, why, ADVICE))?;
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
            tokio::spawn(async move { copy_in(&app, &store, &backup, &volume, to.as_ref()).await })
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
    let (body, relayed) = open_package(&app.secrets, backup, into, input);
    let placed = match to {
        None => import(app, body)
            .await
            .map(|_| ())
            .map_err(api_fault(NO_PLACE)),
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
    match tokio::time::timeout(RELAY_ENDS, relayed).await {
        Ok(Err(error)) => return Err(fault(BROKE)(error.into())),
        Ok(Ok(Err(error))) if !reader_left(&error) => return Err(fault(BAD_BACKUP)(error)),
        Ok(Ok(_)) | Err(_) => {}
    }
    placed?;
    let was_home = volume.backend.is_some() && volume.node.as_ref() == to.map(|n| &n.id);
    let lock = volume_lock(app).await;
    if let Some(node) = to {
        let row = ready_node(app, &node.id).map_err(api_fault(BROKE))?;
        if row.is_none_or(|row| row.draining && !was_home) {
            drop(lock);
            if !was_home {
                drop_copy(app, to, &volume.id).await;
            }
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

pub async fn delete(
    app: &App,
    origin: &Origin,
    tenant: &str,
    name: &str,
    id: &str,
) -> Result<(), ApiError> {
    let _gate = app.backups.gate.lock().await;
    let backup = of_volume(app, tenant, name, id)?;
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
    app.sandboxes.hub.record(
        "volume.backup_deleted",
        origin,
        Some(tenant),
        None,
        attrs(&backup),
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::fs::File;
    use std::os::unix::fs::FileExt;
    use std::path::{Path, PathBuf};

    use spawn_egress::SecretStore;

    use super::super::migrate::{read_package, reader, write_package};
    use super::*;
    use crate::db::{Db, VolumeState};

    const DISK: u64 = 1 << 30;

    struct Bench {
        dir: PathBuf,
        store: BuildStore,
        secrets: Arc<Secrets>,
        disk: Vec<(u64, Vec<u8>)>,
    }

    impl Drop for Bench {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.dir);
        }
    }

    fn secrets(key: u8) -> Arc<Secrets> {
        let sbox = SecretBox::new(&[key; 32]).unwrap();
        Arc::new(Secrets::load(Db::memory().unwrap(), sbox, SecretStore::default()).unwrap())
    }

    fn volume(id: &str) -> db::Volume {
        db::Volume {
            id: id.into(),
            tenant: "acme".into(),
            name: "data".into(),
            size_gib: 1,
            node: None,
            backend: Some("gvisor".into()),
            created_at: 1,
            state: VolumeState::Ready,
            backup: None,
            error: None,
        }
    }

    fn backup() -> VolumeBackup {
        VolumeBackup {
            id: "vbk_1".into(),
            tenant: "acme".into(),
            volume: "vol_1".into(),
            name: "data".into(),
            size_gib: 1,
            backend: "gvisor".into(),
            state: backup_state::READY.into(),
            stored_bytes: 0,
            error: None,
            created_at: 1,
            finished_at: Some(2),
        }
    }

    impl Bench {
        fn new(name: &str) -> Self {
            let dir =
                std::env::temp_dir().join(format!("spawnbox-backup-{name}-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(dir.join("store")).unwrap();
            let noise = |blocks: usize| -> Vec<u8> {
                (0..blocks * 4)
                    .flat_map(|_| ids::random::<1024>().unwrap())
                    .collect()
            };
            Self {
                store: BuildStore::open(&format!("file://{}", dir.join("store").display()))
                    .unwrap(),
                dir,
                secrets: secrets(7),
                disk: vec![
                    (0, noise(700)),
                    (512 << 20, noise(300)),
                    (DISK - 4096, noise(1)),
                ],
            }
        }

        fn package(&self, volume: &db::Volume, size: u64) -> Vec<u8> {
            let file = self.dir.join("source.ext4");
            let disk = File::create(&file).unwrap();
            disk.set_len(size).unwrap();
            for (at, bytes) in self.disk.iter().filter(|(at, _)| *at < size) {
                disk.write_all_at(bytes, *at).unwrap();
            }
            let mut out = Vec::new();
            write_package(&mut out, volume, &[(FILE, file)]).unwrap();
            out
        }

        async fn seal(&self, chunks: Vec<Result<Bytes>>) -> Result<(), Fault> {
            let mut out = self.store.write_backup("vbk_1", DISK).await.unwrap();
            let sealed = seal_all(
                self.secrets.sbox(),
                &backup(),
                stream::iter(chunks),
                &mut out,
            )
            .await;
            match &sealed {
                Ok(()) => drop(out.finish().await.unwrap()),
                Err(_) => out.abort().await,
            }
            sealed
        }

        fn object(&self) -> PathBuf {
            self.dir.join("store/backups/vbk_1")
        }

        async fn open(&self, secrets: &Arc<Secrets>, backup: &VolumeBackup) -> Result<db::Volume> {
            let input = self.store.read_backup("vbk_1").await?;
            let (body, relayed) = open_package(secrets, backup, volume("vol_new"), input);
            let into = self.dir.join("restored");
            let _ = std::fs::remove_dir_all(&into);
            std::fs::create_dir_all(&into).unwrap();
            let input = reader(body);
            let read = tokio::task::spawn_blocking(move || {
                read_package::<db::Volume>(input, &into, &[FILE], &[FILE], |_| Ok(()))
            })
            .await
            .unwrap();
            let relayed = relayed.await.unwrap();
            assert_eq!(read.is_ok(), relayed.is_ok(), "{read:?} {relayed:?}");
            if let Err(error) = relayed {
                assert!(!reader_left(&error), "{error:#}");
                return Err(error);
            }
            read
        }
    }

    fn in_chunks(package: &[u8]) -> Vec<Result<Bytes>> {
        package
            .chunks(70_001)
            .map(|c| Ok(Bytes::copy_from_slice(c)))
            .collect()
    }

    fn frames(object: &[u8]) -> (Vec<u8>, Vec<Vec<u8>>) {
        let key = usize::from(u16::from_le_bytes(object[8..10].try_into().unwrap()));
        let (head, mut rest) = object.split_at(10 + key);
        let mut frames = Vec::new();
        while !rest.is_empty() {
            let len = u32::from_le_bytes(rest[..4].try_into().unwrap()) as usize;
            let (frame, after) = rest.split_at(4 + len);
            frames.push(frame.to_vec());
            rest = after;
        }
        (head.to_vec(), frames)
    }

    fn check_disk(file: &Path, want: &[(u64, Vec<u8>)]) {
        let disk = File::open(file).unwrap();
        assert_eq!(disk.metadata().unwrap().len(), DISK);
        for (at, bytes) in want {
            let mut got = vec![0; bytes.len()];
            disk.read_exact_at(&mut got, *at).unwrap();
            assert!(got == *bytes, "bytes at {at} differ");
        }
        let mut hole = vec![1; 4096];
        disk.read_exact_at(&mut hole, 256 << 20).unwrap();
        assert!(hole.iter().all(|b| *b == 0));
    }

    #[tokio::test]
    async fn a_backup_comes_back_as_the_same_disk_under_the_new_volume() {
        let bench = Bench::new("same");
        let package = bench.package(&volume("vol_1"), DISK);
        assert!(bench.seal(in_chunks(&package)).await.is_ok());
        let object = std::fs::read(bench.object()).unwrap();
        assert!(!object.windows(6).any(|w| w == b"vol_1\""));
        assert!(frames(&object).1.len() > 3);
        let restored = bench.open(&bench.secrets, &backup()).await.unwrap();
        assert_eq!(restored.id, "vol_new");
        check_disk(&bench.dir.join("restored").join(FILE), &bench.disk);
    }

    #[tokio::test]
    async fn a_changed_backup_is_refused() {
        let bench = Bench::new("changed");
        let package = bench.package(&volume("vol_1"), DISK);
        assert!(bench.seal(in_chunks(&package)).await.is_ok());
        let object = std::fs::read(bench.object()).unwrap();
        let (head, all) = frames(&object);
        let join = |frames: &[Vec<u8>]| [head.clone(), frames.concat()].concat();
        let mut swapped = all.clone();
        swapped.swap(1, 2);
        let mut twice = all.clone();
        twice.insert(1, all[1].clone());
        let mut missing = all.clone();
        missing.remove(1);
        let mut longer = all.clone();
        longer.push(all[all.len() - 1].clone());
        let mut flipped = object.clone();
        flipped[object.len() / 2] ^= 1;
        let mut huge = object.clone();
        huge[head.len()..head.len() + 4].copy_from_slice(&u32::MAX.to_le_bytes());
        for (what, changed) in [
            ("empty", Vec::new()),
            ("only a head", head.clone()),
            ("cut at a frame", join(&all[..all.len() - 1])),
            ("cut in a frame", object[..object.len() - 5].to_vec()),
            ("swapped", join(&swapped)),
            ("twice", join(&twice)),
            ("missing", join(&missing)),
            ("longer", join(&longer)),
            ("flipped", flipped),
            ("huge", huge),
        ] {
            std::fs::write(bench.object(), changed).unwrap();
            assert!(
                bench.open(&bench.secrets, &backup()).await.is_err(),
                "{what}"
            );
        }

        std::fs::write(bench.object(), &object).unwrap();
        let other = |change: fn(&mut VolumeBackup)| {
            let mut row = backup();
            change(&mut row);
            row
        };
        for (what, row) in [
            ("another tenant", other(|b| b.tenant = "evil".into())),
            ("another backup", other(|b| b.id = "vbk_2".into())),
            ("another volume", other(|b| b.volume = "vol_2".into())),
            ("another size", other(|b| b.size_gib = 2)),
        ] {
            assert!(bench.open(&bench.secrets, &row).await.is_err(), "{what}");
        }
        assert!(bench.open(&secrets(8), &backup()).await.is_err());
        assert!(bench.open(&bench.secrets, &backup()).await.is_ok());
    }

    #[tokio::test]
    async fn a_bad_copy_never_becomes_a_backup() {
        let bench = Bench::new("bad");
        let package = bench.package(&volume("vol_1"), DISK);
        let mut flipped = package.clone();
        flipped[package.len() / 2] ^= 1;
        let mut broken = in_chunks(&package);
        broken.truncate(5);
        broken.push(Err(anyhow::anyhow!("the connection was reset")));
        for (what, chunks, why) in [
            ("nothing", Vec::new(), BAD_COPY),
            (
                "cut short",
                in_chunks(&package[..package.len() - 9]),
                BAD_COPY,
            ),
            ("flipped", in_chunks(&flipped), BAD_COPY),
            (
                "another volume",
                in_chunks(&bench.package(&volume("vol_2"), DISK)),
                BAD_COPY,
            ),
            (
                "a smaller disk",
                in_chunks(&bench.package(&volume("vol_1"), DISK / 2)),
                BAD_COPY,
            ),
            ("a lost host", broken, NO_SOURCE),
        ] {
            let sealed = bench.seal(chunks).await;
            assert_eq!(sealed.err().map(|f| f.why), Some(why), "{what}");
            assert!(!bench.object().exists(), "{what}");
        }
    }
}
