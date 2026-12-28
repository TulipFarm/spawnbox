use std::collections::{HashMap, HashSet, VecDeque};
use std::fs::File;
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, AtomicI64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::task::{self, Poll, Waker};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use sha2::{Digest, Sha256};
use spawn_egress::Attached;
use spawn_node::firecracker::{IoEngine, Limits};
use spawn_node::{Backend, Build, HOT_FILE, KERNEL, Log, Node, Recipe, Slot};
use tokio::sync::{AcquireError, Notify, OwnedSemaphorePermit, Semaphore};

use crate::db::{self, Db, build_state};
use crate::egress::Network;
use crate::ids;
use crate::model::{
    ApiError, BASE_TEMPLATE, BuildView, Code, Resources, TemplateSpec, TemplateView,
    is_template_name, rfc3339_ms,
};
use crate::pages::LazyMem;
use crate::runtime::now_ms;
use crate::secrets::Secrets;
use crate::store::{self, BuildStore, PagesIn};
use crate::tenancy::{scoped, split};

const LOG_FILE: &str = "build.log";
const MEMORY: &str = "vm.mem";
const COMPAT_FILE: &str = "inputs.sha256";
const GUEST_FILE: &str = "guest.version";
const MAX_SNAPSHOT_CHAIN: usize = 64;
const MAX_LOG_BYTES: u64 = 16 * 1024 * 1024;
const LOG_TAIL_BYTES: u64 = 64 * 1024;
const STORE_MAX_AGE: Duration = Duration::from_secs(7 * 24 * 3600);
const MAINTAIN_EVERY: Duration = Duration::from_secs(60);
const COLLECT_EVERY: u64 = 24 * 60;
const CACHE_GRACE_MS: i64 = 10 * 60 * 1000;
const FRESH_SNAPSHOT: Duration = Duration::from_secs(60);
const CLAIM_STALE: Duration = Duration::from_secs(180);
const CLAIM_REFRESH: Duration = Duration::from_secs(30);
const CLAIM_POLL: Duration = Duration::from_millis(if cfg!(test) { 20 } else { 5_000 });
static CLAIMS_UNSUPPORTED: AtomicBool = AtomicBool::new(false);
pub const REBUILD_WAIT: Duration = Duration::from_secs(60);
pub const REBUILD_RETRY: Duration = Duration::from_secs(5 * 60);
const ROOT_GRACE_MS: i64 = 10 * 60 * 1000;

pub fn without_expiry(spec: &str) -> String {
    serde_json::from_str::<TemplateSpec>(spec)
        .ok()
        .filter(|s| s.expire_unused_s != 0)
        .and_then(|s| serde_json::to_string(&s.without_expiry()).ok())
        .unwrap_or_else(|| spec.to_owned())
}

type Place = Pin<Box<dyn Future<Output = Result<OwnedSemaphorePermit, AcquireError>> + Send>>;

enum Turn {
    Go(Option<ClaimGuard>),
    Held { template: String, key: String },
}

struct ClaimGuard {
    store: Arc<BuildStore>,
    key: String,
    refresh: tokio::task::AbortHandle,
}

impl ClaimGuard {
    fn new(store: Arc<BuildStore>, key: String) -> Self {
        let (s, k) = (Arc::clone(&store), key.clone());
        let refresh = tokio::spawn(async move {
            loop {
                tokio::time::sleep(CLAIM_REFRESH).await;
                if let Err(error) = s.refresh_claim(&k).await {
                    eprintln!("warning: refresh build claim {k}: {error:#}");
                }
            }
        })
        .abort_handle();
        Self {
            store,
            key,
            refresh,
        }
    }
}

impl Drop for ClaimGuard {
    fn drop(&mut self) {
        self.refresh.abort();
        let (store, key) = (Arc::clone(&self.store), std::mem::take(&mut self.key));
        if let Ok(runtime) = tokio::runtime::Handle::try_current() {
            runtime.spawn(async move {
                if let Err(error) = store.release_claim(&key).await {
                    eprintln!("warning: release build claim {key}: {error:#}");
                }
            });
        }
    }
}

pub struct Slots {
    total: u32,
    free: Mutex<VecDeque<u32>>,
    released: Notify,
}

impl Slots {
    pub fn new(count: u32) -> Self {
        Self {
            total: count,
            free: Mutex::new((1..=count).collect()),
            released: Notify::new(),
        }
    }

    fn free(&self) -> MutexGuard<'_, VecDeque<u32>> {
        self.free.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub fn total(&self) -> u32 {
        self.total
    }

    pub fn free_count(&self) -> usize {
        self.free().len()
    }

    pub fn try_take(&self) -> Option<u32> {
        self.free().pop_front()
    }

    pub async fn take(&self) -> u32 {
        loop {
            if let Some(index) = self.try_take() {
                return index;
            }
            self.released.notified().await;
        }
    }

    pub fn release(&self, index: u32) {
        self.free().push_back(index);
        self.released.notify_one();
    }
}

pub struct ReadyBuild {
    pub id: String,
    seq: i64,
    root: bool,
    carried: bool,
    pub build: Build,
    pub spec: TemplateSpec,
    dir: PathBuf,
    retired: AtomicBool,
    db: Db,
    store_key: Option<String>,
    local: tokio::sync::Mutex<bool>,
    uploaded: AtomicBool,
    uploading: AtomicBool,
    last_used: AtomicI64,
    lazy: Mutex<Option<Arc<LazyMem>>>,
}

pub enum Startable {
    Local { fetched: bool },
    Lazy(Arc<LazyMem>),
}

impl ReadyBuild {
    fn new(
        db: &Db,
        build: &db::Build,
        files: Build,
        spec: TemplateSpec,
        dir: PathBuf,
        local: bool,
    ) -> Self {
        Self {
            id: build.id.clone(),
            seq: build.seq,
            root: build.root,
            carried: false,
            build: files,
            spec,
            dir,
            retired: AtomicBool::new(false),
            db: db.clone(),
            store_key: build.store_key.clone(),
            local: tokio::sync::Mutex::new(local),
            uploaded: AtomicBool::new(build.uploaded_at.is_some()),
            uploading: AtomicBool::new(false),
            last_used: AtomicI64::new(now_ms()),
            lazy: Mutex::new(None),
        }
    }

    fn lazy(&self) -> Option<Arc<LazyMem>> {
        self.lazy.lock().unwrap_or_else(|e| e.into_inner()).clone()
    }

    fn set_lazy(&self, lazy: Option<Arc<LazyMem>>) {
        *self.lazy.lock().unwrap_or_else(|e| e.into_inner()) = lazy;
    }
}

impl crate::warm::Source for ReadyBuild {
    fn is_retired(&self) -> bool {
        self.retired.load(Ordering::SeqCst)
    }
}

impl Drop for ReadyBuild {
    fn drop(&mut self) {
        if !self.retired.load(Ordering::SeqCst) {
            return;
        }
        match self.db.is_build_root(&self.id) {
            Ok(false) => remove_dir(&self.dir),
            Ok(true) => {}
            Err(error) => eprintln!("build {}: keeping its files: {error}", self.id),
        }
    }
}

pub struct Inputs {
    pub kernel: PathBuf,
    pub rootfs: PathBuf,
    pub runtime: PathBuf,
}

pub struct Templates {
    db: Db,
    node: Arc<Node>,
    slots: Arc<Slots>,
    network: Arc<Network>,
    secrets: Arc<Secrets>,
    inputs: Inputs,
    dir: PathBuf,
    fingerprint: String,
    compat: String,
    extra: Vec<u8>,
    defaults: Resources,
    builds: Arc<Semaphore>,
    current: Mutex<HashMap<String, Arc<ReadyBuild>>>,
    kept: Mutex<HashMap<String, Arc<ReadyBuild>>>,
    closing: AtomicBool,
    store: Option<Arc<BuildStore>>,
    cache_bytes: u64,
    cpu: String,
    fresh: Mutex<HashMap<String, Instant>>,
    rebuilds: Mutex<HashMap<String, RebuildGate>>,
    collects: bool,
}

type RebuildGate = Arc<tokio::sync::Mutex<Option<(Instant, String)>>>;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RebuildReason {
    Missing,
    Outdated,
    GuestTooOld,
}

impl RebuildReason {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Missing => "missing",
            Self::Outdated => "outdated",
            Self::GuestTooOld => "guest_too_old",
        }
    }

    fn of(build: Option<&db::Build>, fingerprint: &str) -> Self {
        match build {
            Some(b) if guest_too_old(b) => Self::GuestTooOld,
            Some(b) if b.fingerprint != fingerprint => Self::Outdated,
            _ => Self::Missing,
        }
    }
}

pub struct Root {
    pub ready: Arc<ReadyBuild>,
    pub rebuilt: Option<RebuildReason>,
}

pub fn guest_too_old(build: &db::Build) -> bool {
    build
        .guest
        .as_deref()
        .and_then(spawn_proto::parse_version)
        .is_some_and(|guest| !spawn_proto::is_compatible(&spawn_proto::PROTOCOL_VERSION, &guest))
}

fn rebuild_key(template: &str, spec: &TemplateSpec, fingerprint: &str) -> String {
    let spec = serde_json::to_string(&spec.for_build()).unwrap_or_default();
    let mut hash = Sha256::new();
    for part in [template, &spec, fingerprint] {
        hash.update(part.len().to_le_bytes());
        hash.update(part.as_bytes());
    }
    crate::fleet::hex(&hash.finalize())
}

fn build_failed(why: &str) -> ApiError {
    ApiError::new(
        Code::BuildFailed,
        format!("the sandbox's build could not be made again for this host: {why}"),
    )
}

impl Templates {
    #[expect(clippy::too_many_arguments, reason = "called once, at startup")]
    pub async fn start(
        db: Db,
        node: Arc<Node>,
        slots: Arc<Slots>,
        network: Arc<Network>,
        secrets: Arc<Secrets>,
        inputs: Inputs,
        dir: PathBuf,
        defaults: Resources,
        max_builds: usize,
        store: Option<Arc<BuildStore>>,
        cache_bytes: u64,
        wait_for_base: bool,
        collects: bool,
    ) -> Result<Arc<Self>> {
        std::fs::create_dir_all(&dir)?;
        let (fingerprint, compat, extra) = {
            let files: Vec<PathBuf> = match node.backend() {
                Backend::Firecracker => vec![
                    inputs.kernel.clone(),
                    inputs.rootfs.clone(),
                    inputs.runtime.clone(),
                ],
                Backend::Gvisor => vec![inputs.rootfs.clone(), inputs.runtime.clone()],
            };
            let mut extra = BUILD_FORMAT.to_vec();
            extra.extend_from_slice(network.ca_pem.as_bytes());
            if node.backend() == Backend::Firecracker && node.host.io_engine == IoEngine::Async {
                extra.extend_from_slice(b"\0io-engine-async");
            }
            let runtime = [inputs.runtime.clone()];
            tokio::task::spawn_blocking(move || {
                anyhow::Ok((
                    fingerprint(&files, &extra)?,
                    fingerprint(&runtime, &extra)?,
                    extra,
                ))
            })
            .await??
        };
        let this = Arc::new(Self {
            db,
            node,
            slots,
            network,
            secrets,
            inputs,
            dir,
            fingerprint,
            compat,
            extra,
            defaults,
            builds: Arc::new(Semaphore::new(max_builds)),
            current: Mutex::new(HashMap::new()),
            kept: Mutex::new(HashMap::new()),
            closing: AtomicBool::new(false),
            store,
            cache_bytes,
            cpu: store::cpu_model(),
            fresh: Mutex::new(HashMap::new()),
            rebuilds: Mutex::new(HashMap::new()),
            collects,
        });
        this.load()?;
        let base = this.base_build()?.map(|b| b.id);
        if let Some(id) = base.clone() {
            if wait_for_base && !this.serves_base() {
                this.run_base(id).await?;
            } else {
                let this = Arc::clone(&this);
                tokio::spawn(async move {
                    match this.run_base(id).await {
                        Ok(()) => eprintln!("template {BASE_TEMPLATE:?} ready"),
                        Err(error) => eprintln!("{error:#}"),
                    }
                });
            }
        }
        for build in this.db.builds_in(&[build_state::QUEUED])? {
            if base.as_ref() == Some(&build.id) {
                continue;
            }
            if build.root {
                this.db
                    .set_build_state(&build.id, build_state::REMOVED, now_ms(), None)?;
                continue;
            }
            this.queue(build.id);
        }
        if this.store.is_some() {
            let maintain = Arc::clone(&this);
            tokio::spawn(async move { maintain.maintain().await });
        }
        Ok(this)
    }

    async fn maintain(self: Arc<Self>) {
        let mut ticks = 0u64;
        while !self.closing.load(Ordering::SeqCst) {
            self.check_uploaded().await;
            self.upload_pending().await;
            let this = Arc::clone(&self);
            if let Err(error) = tokio::task::spawn_blocking(move || this.trim()).await {
                eprintln!("warning: trim build cache: {error}");
            }
            if ticks % COLLECT_EVERY == 10 {
                self.collect().await;
            }
            ticks += 1;
            tokio::time::sleep(MAINTAIN_EVERY).await;
        }
    }

    async fn check_uploaded(&self) {
        let Some(store) = &self.store else { return };
        if self.cache_bytes == 0 {
            return;
        }
        let dir = self.dir.clone();
        let used = tokio::task::spawn_blocking(move || disk_usage(&dir))
            .await
            .unwrap_or(0);
        if used <= self.cache_bytes {
            return;
        }
        let uploaded: Vec<_> = self
            .current()
            .values()
            .filter(|b| b.uploaded.load(Ordering::SeqCst))
            .cloned()
            .collect();
        for ready in uploaded {
            let Some(key) = &ready.store_key else {
                continue;
            };
            match store.has(key).await {
                Ok(true) => {}
                Ok(false) => {
                    eprintln!("build {} is missing from the build store", ready.id);
                    ready.uploaded.store(false, Ordering::SeqCst);
                }
                Err(error) => {
                    eprintln!("build {}: check the build store: {error:#}", ready.id);
                    ready.uploaded.store(false, Ordering::SeqCst);
                }
            }
        }
    }

    async fn upload_pending(&self) {
        let Some(store) = &self.store else { return };
        let pending: Vec<_> = self
            .current()
            .values()
            .filter(|b| b.store_key.is_some() && !b.uploaded.load(Ordering::SeqCst))
            .cloned()
            .collect();
        for ready in pending {
            let Some(key) = &ready.store_key else {
                continue;
            };
            if self.closing.load(Ordering::SeqCst) || ready.uploading.swap(true, Ordering::SeqCst) {
                continue;
            }
            let local = *ready.local.lock().await;
            if local {
                self.upload(store, key, &ready).await;
            }
            ready.uploading.store(false, Ordering::SeqCst);
        }
    }

    async fn upload(&self, store: &BuildStore, key: &str, ready: &ReadyBuild) {
        let mut names: Vec<String> = ready
            .build
            .own_files()
            .iter()
            .filter_map(|p| p.file_name())
            .map(|n| n.to_string_lossy().into_owned())
            .collect();
        if ready.dir.join(GUEST_FILE).is_file() {
            names.push(GUEST_FILE.to_owned());
        }
        let pages = names.iter().position(|n| n == MEMORY).map(|at| {
            let hot = std::fs::read(ready.dir.join(HOT_FILE))
                .ok()
                .and_then(|json| serde_json::from_slice(&json).ok())
                .unwrap_or_default();
            PagesIn {
                name: names.remove(at),
                hot,
            }
        });
        let started = Instant::now();
        match store.upload(key, &ready.dir, &names, pages).await {
            Ok(()) => {
                ready.uploaded.store(true, Ordering::SeqCst);
                if let Err(error) = self.db.set_build_uploaded(&ready.id, now_ms()) {
                    eprintln!("build {}: {error}", ready.id);
                }
                eprintln!(
                    "build {} saved to the build store in {:.1} s",
                    ready.id,
                    started.elapsed().as_secs_f64()
                );
            }
            Err(error) => eprintln!("build {}: save to the build store: {error:#}", ready.id),
        }
    }

    fn trim(&self) {
        if self.cache_bytes == 0 {
            return;
        }
        let mut used = disk_usage(&self.dir);
        if used <= self.cache_bytes {
            return;
        }
        let mut idle: Vec<_> = self
            .current()
            .values()
            .filter(|b| b.uploaded.load(Ordering::SeqCst))
            .cloned()
            .collect();
        idle.sort_by_key(|b| b.last_used.load(Ordering::SeqCst));
        let recent = now_ms() - CACHE_GRACE_MS;
        for ready in idle {
            if used <= self.cache_bytes || ready.last_used.load(Ordering::SeqCst) > recent {
                break;
            }
            let Ok(mut local) = ready.local.try_lock() else {
                continue;
            };
            if !*local
                || Arc::strong_count(&ready) > 2
                || ready.last_used.load(Ordering::SeqCst) > recent
            {
                continue;
            }
            *local = false;
            let mut freed = 0;
            for path in ready.build.own_files() {
                freed += std::fs::metadata(&path).map_or(0, |m| m.blocks() * 512);
                if let Err(error) = std::fs::remove_file(&path) {
                    eprintln!("warning: remove {}: {error}", path.display());
                }
            }
            used = used.saturating_sub(freed);
            eprintln!(
                "build {} removed from the local cache; it is in the build store",
                ready.id
            );
        }
    }

    async fn collect(&self) {
        let Some(store) = &self.store else { return };
        let mut keep: HashSet<String> = self
            .current()
            .values()
            .filter_map(|b| b.store_key.clone())
            .collect();
        keep.extend(self.kept().values().filter_map(|b| b.store_key.clone()));
        if !self.collects {
            if let Err(error) = store.refresh(&keep).await {
                eprintln!("build store: clean up: {error:#}");
            }
            return;
        }
        let roots = self.db.build_roots().and_then(|roots| {
            roots
                .iter()
                .map(|id| self.db.get_build(id))
                .collect::<Result<Vec<_>, _>>()
        });
        match roots {
            Ok(builds) => keep.extend(builds.into_iter().flatten().filter_map(|b| b.store_key)),
            Err(error) => {
                eprintln!("build store: clean up: build roots: {error}");
                return;
            }
        }
        match store.collect(&keep, STORE_MAX_AGE).await {
            Ok((0, 0)) => {}
            Ok((builds, blobs)) => {
                eprintln!("build store: deleted {builds} old builds and {blobs} blobs");
            }
            Err(error) => eprintln!("build store: clean up: {error:#}"),
        }
    }

    pub async fn ensure_local(self: &Arc<Self>, ready: &Arc<ReadyBuild>) -> Result<bool, ApiError> {
        ready.last_used.store(now_ms(), Ordering::SeqCst);
        let mut local = loop {
            let local = ready.local.lock().await;
            match ready.lazy() {
                Some(lazy) => {
                    drop(local);
                    lazy.wait_done().await;
                }
                None => break local,
            }
        };
        if *local {
            return Ok(false);
        }
        eprintln!("fetching build {} from the build store", ready.id);
        let started = Instant::now();
        let fetched = match (&self.store, &ready.store_key) {
            (Some(store), Some(key)) => self.fetch(store, key, &ready.dir, &ready.spec).await,
            _ => Err(anyhow::anyhow!("no build store is set")),
        };
        match fetched {
            Ok(Some(_)) => {
                *local = true;
                eprintln!(
                    "fetched build {} in {:.1} s",
                    ready.id,
                    started.elapsed().as_secs_f64()
                );
                Ok(true)
            }
            result => {
                drop(local);
                Err(self.fetch_failed(ready, result.err()))
            }
        }
    }

    fn fetch_failed(
        self: &Arc<Self>,
        ready: &ReadyBuild,
        error: Option<anyhow::Error>,
    ) -> ApiError {
        let why = match error {
            Some(error) => format!("{error:#}"),
            None => "the build store does not have it".into(),
        };
        eprintln!("build {}: fetch: {why}", ready.id);
        self.rebuild(ready);
        let message = if ready.spec.snapshot.is_some() {
            "the snapshot's files could not be fetched; save it again"
        } else {
            "the template's build could not be fetched; it is being built again"
        };
        let code = if ready.spec.snapshot.is_some() {
            Code::Conflict
        } else {
            Code::Rebuilding
        };
        ApiError::new(code, message)
    }

    pub async fn ensure_startable(
        self: &Arc<Self>,
        ready: &Arc<ReadyBuild>,
    ) -> Result<Startable, ApiError> {
        let (Some(store), Some(key)) = (&self.store, &ready.store_key) else {
            let fetched = self.ensure_local(ready).await?;
            return Ok(Startable::Local { fetched });
        };
        if self.node.backend() != Backend::Firecracker {
            let fetched = self.ensure_local(ready).await?;
            return Ok(Startable::Local { fetched });
        }
        ready.last_used.store(now_ms(), Ordering::SeqCst);
        let mut local = ready.local.lock().await;
        if *local {
            return Ok(Startable::Local { fetched: false });
        }
        if let Some(lazy) = ready.lazy() {
            return Ok(Startable::Lazy(lazy));
        }
        eprintln!("fetching build {} from the build store", ready.id);
        let started = Instant::now();
        let fetched = async {
            let Some(paged) = store.download_files(key, &ready.dir).await? else {
                return Ok(None);
            };
            ready
                .build
                .link_inputs(&self.inputs.kernel, &self.inputs.rootfs)?;
            let Some(paged) = paged else {
                ready.build.check_files(&[])?;
                return Ok(Some(None));
            };
            ready.build.check_files(&[MEMORY])?;
            let lazy = LazyMem::new(Arc::clone(store), paged, &ready.dir)?;
            anyhow::Ok(Some(Some(lazy)))
        }
        .await;
        let lazy = match fetched {
            Ok(Some(Some(lazy))) => lazy,
            Ok(Some(None)) => {
                *local = true;
                return Ok(Startable::Local { fetched: true });
            }
            result => {
                drop(local);
                return Err(self.fetch_failed(ready, result.err()));
            }
        };
        eprintln!(
            "build {}: disks fetched in {:.1} s; loading its memory while it runs",
            ready.id,
            started.elapsed().as_secs_f64()
        );
        ready.set_lazy(Some(Arc::clone(&lazy)));
        let (ready2, lazy2) = (Arc::clone(ready), Arc::clone(&lazy));
        tokio::spawn(async move {
            let result = lazy2.run().await;
            let mut local = ready2.local.lock().await;
            match result {
                Ok(()) => {
                    *local = true;
                    eprintln!(
                        "build {}: memory loaded in {:.1} s",
                        ready2.id,
                        started.elapsed().as_secs_f64()
                    );
                }
                Err(error) => eprintln!("build {}: load memory: {error:#}", ready2.id),
            }
            ready2.set_lazy(None);
            drop(local);
            lazy2.mark_done();
        });
        Ok(Startable::Lazy(lazy))
    }

    async fn fetch(
        &self,
        store: &BuildStore,
        key: &str,
        dir: &Path,
        spec: &TemplateSpec,
    ) -> Result<Option<Build>> {
        if !store.download(key, dir).await? {
            return Ok(None);
        }
        let files = Build::adopt(
            dir,
            self.node.backend(),
            &self.inputs.kernel,
            &self.inputs.rootfs,
            limits(&spec.resources),
            spec.has_layer(),
            spec.own_rootfs(),
        )?;
        Ok(Some(files))
    }

    fn rebuild(self: &Arc<Self>, ready: &ReadyBuild) {
        let mut current = self.current();
        let Some(template) = current
            .iter()
            .find(|(_, b)| b.id == ready.id)
            .map(|(t, _)| t.clone())
        else {
            return;
        };
        if let Some(old) = current.remove(&template) {
            old.retired.store(true, Ordering::SeqCst);
        }
        drop(current);
        let queued = (|| {
            self.db
                .set_build_state(&ready.id, build_state::OUTDATED, now_ms(), None)?;
            if ready.spec.snapshot.is_some() {
                return Ok(None);
            }
            let spec = self
                .db
                .get_template(&template)?
                .context("template is gone")?
                .spec;
            anyhow::Ok(Some(
                self.new_build(&template, &spec)
                    .map_err(|e| anyhow::anyhow!("{}", e.message))?,
            ))
        })();
        match queued {
            Ok(Some(build)) => self.queue(build.id),
            Ok(None) => {}
            Err(error) => eprintln!("rebuild template {template:?}: {error:#}"),
        }
    }

    fn current(&self) -> MutexGuard<'_, HashMap<String, Arc<ReadyBuild>>> {
        self.current.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn kept(&self) -> MutexGuard<'_, HashMap<String, Arc<ReadyBuild>>> {
        self.kept.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn retire(&self, old: Arc<ReadyBuild>) {
        old.retired.store(true, Ordering::SeqCst);
        match self.db.build_roots() {
            Ok(roots) if !roots.contains(&old.id) => {}
            _ => {
                self.kept().insert(old.id.clone(), old);
            }
        }
    }

    pub fn hold(&self, ready: &Arc<ReadyBuild>) {
        if ready.retired.load(Ordering::SeqCst) {
            self.kept().insert(ready.id.clone(), Arc::clone(ready));
        }
    }

    pub fn prune_roots(&self) {
        let roots = match self.db.build_roots() {
            Ok(roots) => roots,
            Err(error) => {
                eprintln!("build roots: {error}");
                return;
            }
        };
        let now = now_ms();
        let mut gone = Vec::new();
        self.kept().retain(|id, ready| {
            let keep =
                roots.contains(id) || now - ready.last_used.load(Ordering::SeqCst) < ROOT_GRACE_MS;
            if !keep && ready.root {
                gone.push(id.clone());
            }
            keep
        });
        for id in gone {
            if let Err(error) = self
                .db
                .set_build_state(&id, build_state::REMOVED, now, None)
            {
                eprintln!("build {id}: {error}");
            }
        }
    }

    pub fn root(&self, id: &str) -> Result<Arc<ReadyBuild>, ApiError> {
        if let Some(ready) = self.current().values().find(|b| b.id == id) {
            return Ok(Arc::clone(ready));
        }
        let mut kept = self.kept();
        if let Some(ready) = kept.get(id) {
            return Ok(Arc::clone(ready));
        }
        let gone = || {
            ApiError::new(
                Code::Conflict,
                format!("build {id} that this sandbox starts from is no longer on this host"),
            )
        };
        let build = self.db.get_build(id)?.ok_or_else(gone)?;
        if build.fingerprint != self.fingerprint {
            return Err(gone());
        }
        let spec = serde_json::from_str::<TemplateSpec>(&build.spec).map_err(|_| gone())?;
        let ready = self.open(&build, spec).ok_or_else(gone)?;
        ready.retired.store(true, Ordering::SeqCst);
        kept.insert(id.to_owned(), Arc::clone(&ready));
        Ok(ready)
    }

    pub async fn start_root(
        self: &Arc<Self>,
        start: &db::StartRecord,
        wait: Duration,
    ) -> Result<Root, ApiError> {
        let row = self.db.get_build(&start.build)?;
        if !row.as_ref().is_some_and(guest_too_old)
            && let Some(ready) = self.usable(&start.build).await
        {
            return Ok(Root {
                ready,
                rebuilt: None,
            });
        }
        let reason = RebuildReason::of(row.as_ref(), &self.fingerprint);
        let spec: TemplateSpec = serde_json::from_str(&start.spec).map_err(ApiError::internal)?;
        if spec.snapshot.is_some() {
            return Err(build_failed(
                "it is a snapshot saved on another host or by another version",
            ));
        }
        let template = match &row {
            Some(build) => build.template.clone(),
            None => self
                .key(Some(&start.tenant), &start.template)
                .unwrap_or_else(|_| scoped(Some(&start.tenant), &start.template)),
        };
        if let Some(why) = self.recent_failure(&rebuild_key(&template, &spec, &self.fingerprint)) {
            return Err(build_failed(&why));
        }
        if let Some(ready) = self.same_root(&template, &spec).await? {
            return Ok(Root {
                ready,
                rebuilt: Some(reason),
            });
        }
        let this = Arc::clone(self);
        let json = start.spec.clone();
        let made = tokio::spawn(async move { this.rebuild_root(template, spec, json).await });
        let ready = match tokio::time::timeout(wait, made).await {
            Ok(Ok(result)) => result?,
            Ok(Err(error)) => return Err(ApiError::internal(format!("task failed: {error}"))),
            Err(_) => {
                return Err(ApiError::new(
                    Code::Rebuilding,
                    "the sandbox's build is being made again for this host; try again soon",
                ));
            }
        };
        Ok(Root {
            ready,
            rebuilt: Some(reason),
        })
    }

    fn recent_failure(&self, key: &str) -> Option<String> {
        let gate = self
            .rebuilds
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(key)
            .cloned()?;
        let failed = gate.try_lock().ok()?;
        failed
            .as_ref()
            .filter(|(at, _)| at.elapsed() < REBUILD_RETRY)
            .map(|(_, why)| why.clone())
    }

    async fn usable(&self, id: &str) -> Option<Arc<ReadyBuild>> {
        let ready = self.root(id).ok()?;
        let local = ready.local.try_lock().map_or(true, |local| *local);
        if local {
            return Some(ready);
        }
        let (Some(store), Some(key)) = (&self.store, &ready.store_key) else {
            return None;
        };
        store.has(key).await.unwrap_or(false).then_some(ready)
    }

    async fn same_root(
        &self,
        template: &str,
        spec: &TemplateSpec,
    ) -> Result<Option<Arc<ReadyBuild>>, ApiError> {
        let wanted = spec.for_build();
        let carried = self
            .current()
            .get(template)
            .filter(|b| b.carried && b.spec.for_build() == wanted)
            .cloned();
        if carried.is_some() {
            return Ok(carried);
        }
        let builds = self.db.builds_in(&[build_state::READY])?;
        for build in builds.iter().rev() {
            let same = build.template == template
                && build.fingerprint == self.fingerprint
                && !guest_too_old(build)
                && serde_json::from_str::<TemplateSpec>(&build.spec)
                    .is_ok_and(|built| built.for_build() == wanted);
            if same && let Some(ready) = self.usable(&build.id).await {
                return Ok(Some(ready));
            }
        }
        Ok(None)
    }

    async fn rebuild_root(
        self: Arc<Self>,
        template: String,
        spec: TemplateSpec,
        json: String,
    ) -> Result<Arc<ReadyBuild>, ApiError> {
        let key = rebuild_key(&template, &spec, &self.fingerprint);
        let gate = Arc::clone(
            self.rebuilds
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .entry(key.clone())
                .or_default(),
        );
        let mut failed = gate.lock().await;
        if let Some(ready) = self.same_root(&template, &spec).await? {
            return Ok(ready);
        }
        if let Some((at, why)) = failed.as_ref()
            && at.elapsed() < REBUILD_RETRY
        {
            return Err(build_failed(why));
        }
        if self.closing.load(Ordering::SeqCst) {
            return Err(ApiError::new(
                Code::Rebuilding,
                "the server is shutting down; try again soon",
            ));
        }
        let id = ids::new_id("bld").map_err(ApiError::internal)?;
        self.db
            .insert_build_as(&id, &template, &json, &self.fingerprint, now_ms(), true)?;
        eprintln!("building template {template:?} again for persistent sandboxes ({id})");
        Arc::clone(&self).run(id.clone()).await;
        let build = self.db.get_build(&id)?;
        let ready = match build {
            Some(b) if b.state == build_state::READY => self.root(&id)?,
            Some(b) if b.state == build_state::QUEUED || b.state == build_state::BUILDING => {
                return Err(ApiError::new(
                    Code::Rebuilding,
                    "the server is shutting down; try again soon",
                ));
            }
            other => {
                let why = other
                    .and_then(|b| b.error)
                    .unwrap_or_else(|| "the build did not finish".into());
                *failed = Some((Instant::now(), why.clone()));
                return Err(build_failed(&why));
            }
        };
        *failed = None;
        drop(failed);
        self.rebuilds
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&key);
        if let (Some(store), Some(key)) = (&self.store, &ready.store_key)
            && !ready.uploaded.load(Ordering::SeqCst)
            && !ready.uploading.swap(true, Ordering::SeqCst)
        {
            if *ready.local.lock().await {
                self.upload(store, key, &ready).await;
            }
            ready.uploading.store(false, Ordering::SeqCst);
        }
        Ok(ready)
    }

    fn load(&self) -> Result<()> {
        let requeued = self.db.requeue_unfinished_builds()?;
        if requeued > 0 {
            eprintln!("queued {requeued} interrupted builds again");
        }
        let now = now_ms();
        let mut keep = Vec::new();
        let roots = self.db.build_roots()?;
        let builds = self.db.builds_in(&[build_state::READY])?;
        let mut proven = HashMap::new();
        for build in &builds {
            if build.root {
                if !roots.contains(&build.id) {
                    self.db
                        .set_build_state(&build.id, build_state::REMOVED, now, None)?;
                }
                continue;
            }
            let template = self.db.get_template(&build.template)?;
            let spec = serde_json::from_str::<TemplateSpec>(&build.spec);
            let ready = match (&template, spec) {
                (None, _) => Err(build_state::REMOVED),
                (Some(_), Ok(spec)) if build.fingerprint != self.fingerprint => self
                    .carry(build, spec, &builds, &mut proven)
                    .ok_or(build_state::OUTDATED),
                (Some(_), Ok(spec)) => self.open(build, spec).ok_or(build_state::OUTDATED),
                (Some(_), Err(_)) => Err(build_state::OUTDATED),
            };
            match ready {
                Ok(ready) => {
                    if ready.carried
                        && let Some(template) = template
                    {
                        eprintln!(
                            "template {:?} keeps its build {} from the last release",
                            template.name, build.id
                        );
                        keep.push(template);
                    }
                    if let Some(old) = self.current().insert(build.template.clone(), ready) {
                        self.db
                            .set_build_state(&old.id, build_state::REMOVED, now, None)?;
                        self.retire(old);
                    }
                }
                Err(state) => {
                    self.db.set_build_state(&build.id, state, now, None)?;
                    if state == build_state::OUTDATED
                        && let Some(template) = template
                    {
                        keep.push(template);
                    }
                }
            }
        }
        for template in keep {
            let carried = self.current().get(&template.name).map(|b| b.carried);
            if template.name == BASE_TEMPLATE || carried == Some(false) {
                continue;
            }
            let snapshot = serde_json::from_str::<TemplateSpec>(&template.spec)
                .is_ok_and(|spec| spec.snapshot.is_some());
            if snapshot {
                if carried.is_none() {
                    eprintln!(
                        "snapshot template {:?} no longer matches this host's inputs",
                        template.name
                    );
                }
                continue;
            }
            let pending = self
                .db
                .latest_build(&template.name)?
                .is_some_and(|b| b.state == build_state::QUEUED);
            if !pending {
                eprintln!("rebuilding template {:?} for new inputs", template.name);
                self.new_build(&template.name, &template.spec)?;
            }
        }
        for template in self.db.list_templates()? {
            if template.name == BASE_TEMPLATE || self.current().contains_key(&template.name) {
                continue;
            }
            let snapshot = serde_json::from_str::<TemplateSpec>(&template.spec)
                .is_ok_and(|spec| spec.snapshot.is_some());
            let failed = self
                .db
                .latest_build(&template.name)?
                .is_some_and(|b| b.state == build_state::FAILED);
            if failed && !snapshot {
                eprintln!(
                    "building template {:?} again after a failed build",
                    template.name
                );
                self.new_build(&template.name, &template.spec)?;
            }
        }
        self.remove_unused_dirs()
    }

    fn open(&self, build: &db::Build, spec: TemplateSpec) -> Option<Arc<ReadyBuild>> {
        let dir = self.dir.join(&build.id);
        let files = self.files(&dir, &spec);
        let complete = self.complete(&files, &spec);
        let stored =
            self.store.is_some() && build.store_key.is_some() && build.uploaded_at.is_some();
        (complete || stored)
            .then(|| Arc::new(ReadyBuild::new(&self.db, build, files, spec, dir, complete)))
    }

    fn carry(
        &self,
        build: &db::Build,
        spec: TemplateSpec,
        builds: &[db::Build],
        proven: &mut HashMap<String, bool>,
    ) -> Option<Arc<ReadyBuild>> {
        let guest = match self.guest_of(build, &spec) {
            Ok(guest) => guest?,
            Err(error) => {
                eprintln!("build {}: guest version: {error:#}", build.id);
                return None;
            }
        };
        let build = db::Build {
            guest: Some(guest),
            store_key: None,
            uploaded_at: None,
            ..build.clone()
        };
        if guest_too_old(&build) {
            return None;
        }
        let dir = self.dir.join(&build.id);
        let files = self.files(&dir, &spec);
        let optional: &[&str] = if spec.snapshot.is_some() {
            &[KERNEL]
        } else {
            &[]
        };
        files.check_files(optional).ok()?;
        let same = match std::fs::read_to_string(dir.join(COMPAT_FILE)) {
            Ok(saved) => saved == self.compat,
            Err(_) => *proven
                .entry(build.fingerprint.clone())
                .or_insert_with(|| self.only_inputs_changed(&build.fingerprint, builds)),
        };
        if !same || !self.complete(&files, &spec) {
            return None;
        }
        self.save_compat(&dir);
        self.save_guest(&build, &dir);
        let mut ready = ReadyBuild::new(&self.db, &build, files, spec, dir, true);
        ready.carried = true;
        Some(Arc::new(ready))
    }

    fn complete(&self, files: &Build, spec: &TemplateSpec) -> bool {
        if spec.snapshot.is_some()
            && files.check_files(&[KERNEL]).is_ok()
            && let Err(error) = files.add_kernel(&self.inputs.kernel)
        {
            eprintln!("warning: add the kernel to a snapshot template: {error:#}");
        }
        files.check_files(&[]).is_ok()
    }

    fn guest_of(&self, build: &db::Build, spec: &TemplateSpec) -> Result<Option<String>> {
        let known = |guest: &String| spawn_proto::parse_version(guest).is_some();
        let mut build = build.clone();
        let mut snapshot = spec.snapshot.clone();
        for _ in 0..MAX_SNAPSHOT_CHAIN {
            let saved = std::fs::read_to_string(self.dir.join(&build.id).join(GUEST_FILE)).ok();
            if let Some(guest) = build.guest.filter(known).or(saved.filter(known)) {
                return Ok(Some(guest));
            }
            let Some(of) = snapshot else {
                return Ok(self.db.guest_with_inputs(&build.fingerprint)?);
            };
            let Some(id) = of.build else {
                return Ok(None);
            };
            let Some(source) = self.db.get_build(&id)? else {
                return Ok(None);
            };
            snapshot = serde_json::from_str::<TemplateSpec>(&source.spec)?.snapshot;
            build = source;
        }
        Ok(None)
    }

    fn save_guest(&self, build: &db::Build, dir: &Path) {
        let Some(guest) = &build.guest else { return };
        let path = dir.join(GUEST_FILE);
        if let Err(error) = std::fs::write(&path, guest) {
            eprintln!("warning: write {}: {error}", path.display());
        }
        if let Err(error) = self.db.set_build_guest(&build.id, guest) {
            eprintln!("build {}: guest version: {error}", build.id);
        }
    }

    fn only_inputs_changed(&self, old: &str, builds: &[db::Build]) -> bool {
        builds
            .iter()
            .filter(|b| b.fingerprint == old)
            .find_map(|build| {
                let spec: TemplateSpec = serde_json::from_str(&build.spec).ok()?;
                if spec.own_rootfs() {
                    return None;
                }
                let files = self.files(&self.dir.join(&build.id), &spec);
                let inputs = match self.node.backend() {
                    Backend::Firecracker => {
                        vec![files.kernel(), files.rootfs(), self.inputs.runtime.clone()]
                    }
                    Backend::Gvisor => vec![files.rootfs(), self.inputs.runtime.clone()],
                };
                fingerprint(&inputs, &self.extra).ok()
            })
            .is_some_and(|found| found == old)
    }

    fn files(&self, dir: &Path, spec: &TemplateSpec) -> Build {
        Build::at(
            dir,
            self.node.backend(),
            limits(&spec.resources),
            spec.has_layer(),
        )
        .with_own_rootfs(spec.own_rootfs())
    }

    fn save_compat(&self, dir: &Path) {
        let path = dir.join(COMPAT_FILE);
        if let Err(error) = std::fs::write(&path, &self.compat) {
            eprintln!("warning: write {}: {error}", path.display());
        }
    }

    fn remove_unused_dirs(&self) -> Result<()> {
        let roots = self.db.build_roots()?;
        let live = |state: &str| {
            matches!(
                state,
                build_state::QUEUED | build_state::READY | build_state::FAILED
            )
        };
        for entry in std::fs::read_dir(&self.dir)?.flatten() {
            let name = entry.file_name().to_string_lossy().into_owned();
            let used = ids::is_valid_id("bld", &name)
                && (roots.contains(&name)
                    || self.db.get_build(&name)?.is_some_and(|b| live(&b.state)));
            if !used {
                remove_dir(&entry.path());
            }
        }
        Ok(())
    }

    fn serves_base(&self) -> bool {
        self.current()
            .get(BASE_TEMPLATE)
            .is_some_and(|b| b.spec == TemplateSpec::base(self.defaults))
    }

    fn base_build(&self) -> Result<Option<db::Build>> {
        let spec = TemplateSpec::base(self.defaults);
        let ready = self
            .current()
            .get(BASE_TEMPLATE)
            .is_some_and(|b| b.spec == spec && !b.carried);
        if ready {
            return Ok(None);
        }
        let json = serde_json::to_string(&spec)?;
        self.db.put_template(BASE_TEMPLATE, &json, now_ms())?;
        Ok(Some(match self.db.latest_build(BASE_TEMPLATE)? {
            Some(b) if b.state == build_state::QUEUED && self.wanted(&b)? => b,
            _ => self.new_build(BASE_TEMPLATE, &json)?,
        }))
    }

    async fn run_base(self: &Arc<Self>, id: String) -> Result<()> {
        Arc::clone(self).run(id.clone()).await;
        let build = self.db.get_build(&id)?.context("base build vanished")?;
        if build.state != build_state::READY {
            bail!(
                "template {BASE_TEMPLATE:?} failed to build: {}; see {}",
                build.error.unwrap_or_default(),
                self.dir.join(&build.id).join(LOG_FILE).display()
            );
        }
        Ok(())
    }

    fn new_build(&self, template: &str, spec: &str) -> Result<db::Build, ApiError> {
        let id = ids::new_id("bld").map_err(ApiError::internal)?;
        let spec = without_expiry(spec);
        Ok(self
            .db
            .insert_build(&id, template, &spec, &self.fingerprint, now_ms())?)
    }

    fn queue(self: &Arc<Self>, id: String) {
        let place = self.place();
        let this = Arc::clone(self);
        tokio::spawn(async move { this.run_from(id, place).await });
    }

    fn place(&self) -> Place {
        let mut permit = Box::pin(Arc::clone(&self.builds).acquire_owned());
        match permit
            .as_mut()
            .poll(&mut task::Context::from_waker(Waker::noop()))
        {
            Poll::Ready(permit) => Box::pin(std::future::ready(permit)),
            Poll::Pending => permit,
        }
    }

    async fn run(self: Arc<Self>, id: String) {
        let place = self.place();
        self.run_from(id, place).await;
    }

    async fn run_from(self: Arc<Self>, id: String, place: Place) {
        let Ok(permit) = place.await else {
            return;
        };
        let mut permit = Some(permit);
        let mut waited = false;
        let claim = loop {
            let (template, key) = match self.turn(&id).await {
                Turn::Go(claim) => break claim,
                Turn::Held { template, key } => (template, key),
            };
            drop(permit.take());
            if !waited {
                eprintln!("template {template:?} ({id}) is being built on another host; waiting");
                waited = true;
            }
            tokio::time::sleep(CLAIM_POLL).await;
            tokio::select! {
                () = self.stored(&key) => break None,
                next = self.place() => match next {
                    Ok(next) => permit = Some(next),
                    Err(_) => return,
                },
            }
        };
        let result = self.try_run(&id, claim.as_ref(), permit).await;
        drop(claim);
        let Err(error) = result else {
            if self.store.is_some() {
                let this = Arc::clone(&self);
                tokio::spawn(async move { this.upload_pending().await });
            }
            return;
        };
        let message = format!("{error:#}");
        eprintln!("build {id}: {message}");
        if self.closing.load(Ordering::SeqCst) {
            return;
        }
        let published =
            self.current().values().any(|b| b.id == id) || self.kept().contains_key(&id);
        if !published {
            remove_all_but_log(&self.dir.join(&id));
            if let Err(error) = self.db.fail_build(&id, now_ms(), &message) {
                eprintln!("build {id}: mark failed: {error}");
            }
        }
    }

    async fn stored(&self, key: &str) {
        let Some(store) = &self.store else {
            return std::future::pending().await;
        };
        while !store.has(key).await.unwrap_or(false) {
            tokio::time::sleep(CLAIM_POLL).await;
        }
    }

    async fn turn(&self, id: &str) -> Turn {
        let Some(store) = &self.store else {
            return Turn::Go(None);
        };
        let Ok(Some(build)) = self.db.get_build(id) else {
            return Turn::Go(None);
        };
        if build.state != build_state::QUEUED || self.closing.load(Ordering::SeqCst) {
            return Turn::Go(None);
        }
        let Ok((spec, _, key)) = self.inputs_of(&build) else {
            return Turn::Go(None);
        };
        if spec.snapshot.is_some() || store.has(&key).await.unwrap_or(false) {
            return Turn::Go(None);
        }
        match store.claim(&key, CLAIM_STALE).await {
            Ok(store::Claim::Mine) => Turn::Go(Some(ClaimGuard::new(Arc::clone(store), key))),
            Ok(store::Claim::Held) => Turn::Held {
                template: build.template,
                key,
            },
            Ok(store::Claim::Unsupported) => {
                if !CLAIMS_UNSUPPORTED.swap(true, Ordering::SeqCst) {
                    eprintln!(
                        "warning: the build store has no create-only writes; hosts may build the same template at once"
                    );
                }
                Turn::Go(None)
            }
            Err(error) => {
                eprintln!("build {id}: claim in the build store: {error:#}");
                Turn::Go(None)
            }
        }
    }

    fn inputs_of(
        &self,
        build: &db::Build,
    ) -> Result<(TemplateSpec, Vec<spawn_egress::Policy>, String)> {
        let spec: TemplateSpec = serde_json::from_str(&build.spec)?;
        let policies: Vec<_> = match split(&build.template).0 {
            Some(tenant) => self.db.get_tenant(tenant)?.and_then(|t| t.egress),
            None => None,
        }
        .into_iter()
        .collect();
        let key = self.store_key(&spec, &policies)?;
        Ok((spec, policies, key))
    }

    async fn cache_full(&self) -> bool {
        if self.cache_bytes == 0 {
            return false;
        }
        let dir = self.dir.clone();
        tokio::task::spawn_blocking(move || disk_usage(&dir))
            .await
            .is_ok_and(|used| used >= self.cache_bytes)
    }

    async fn try_run(
        &self,
        id: &str,
        claim: Option<&ClaimGuard>,
        permit: Option<OwnedSemaphorePermit>,
    ) -> Result<()> {
        let Some(mut build) = self.db.get_build(id)? else {
            return Ok(());
        };
        if build.state != build_state::QUEUED || self.closing.load(Ordering::SeqCst) {
            return Ok(());
        }
        if !self.wanted(&build)? {
            self.db
                .set_build_state(id, build_state::REMOVED, now_ms(), None)?;
            return Ok(());
        }
        let (spec, policies, key) = self.inputs_of(&build)?;
        let dir = self.dir.join(id);
        remove_dir(&dir);
        std::fs::create_dir_all(&dir)?;
        let mut log = CappedLog::create(&dir.join(LOG_FILE))?;
        if !self.begin(&build, &key)? {
            remove_dir(&dir);
            return Ok(());
        }
        build.store_key = Some(key.clone());
        let started = Instant::now();
        if let Some(store) = &self.store {
            if claim.is_none() && self.cache_full().await && store.has(&key).await.unwrap_or(false)
            {
                let _ = writeln!(log, "== in the build store; fetched when first used");
                eprintln!(
                    "template {:?} ({id}) stays in the build store until used; the cache is full",
                    build.template
                );
                build.uploaded_at = Some(now_ms());
                self.db.set_build_uploaded(id, now_ms())?;
                let files = Build::at(
                    &dir,
                    self.node.backend(),
                    limits(&spec.resources),
                    spec.has_layer(),
                )
                .with_own_rootfs(spec.own_rootfs());
                return self.publish(&build, spec, files, dir, false);
            }
            match self.fetch(store, &key, &dir, &spec).await {
                Ok(Some(files)) => {
                    let seconds = started.elapsed().as_secs_f64();
                    let _ = writeln!(log, "== fetched from the build store in {seconds:.1} s");
                    eprintln!(
                        "template {:?} ({id}) fetched from the build store in {seconds:.1} s",
                        build.template
                    );
                    build.uploaded_at = Some(now_ms());
                    self.db.set_build_uploaded(id, now_ms())?;
                    return self.publish(&build, spec, files, dir, true);
                }
                Ok(None) => {}
                Err(error) => {
                    let _ = writeln!(log, "== could not use the build store: {error:#}");
                    eprintln!("build {id}: build store: {error:#}");
                }
            }
        }
        if spec.snapshot.is_some() {
            remove_all_but_log(&dir);
            bail!("the snapshot was saved on another host and the build store does not have it");
        }
        let _permit = match permit {
            Some(permit) => permit,
            None => self.place().await?,
        };
        let index = self.slots.take().await;
        let wanted = match self.wanted(&build) {
            Ok(wanted) => wanted,
            Err(error) => {
                self.slots.release(index);
                return Err(error);
            }
        };
        if !wanted || self.closing.load(Ordering::SeqCst) {
            self.slots.release(index);
            if !wanted {
                self.db
                    .set_build_state(id, build_state::REMOVED, now_ms(), None)?;
            }
            remove_dir(&dir);
            return Ok(());
        }
        eprintln!("building template {:?} ({id})", build.template);

        let name = ids::host_name(id);
        let slot = Slot { id: &name, index };
        let recipe = Recipe {
            setup: spec.setup.clone(),
            warmup: spec.warmup.clone(),
            env: spec.env.clone(),
            limits: limits(&spec.resources),
            disk_gib: spec.resources.disk_gib.unwrap_or(1),
            net: self.network.mode(&policies),
            ca: Some(self.network.ca_pem.clone()),
            base: spec.base.clone(),
            record_pages: self.store.is_some(),
        };
        let result = async {
            if spec.base.is_some() {
                self.unpack(&build, &spec, &policies, &recipe, &slot, &mut log)
                    .await?;
            }
            self.network
                .register(index, &format!("build {id}"), None, policies, Vec::new());
            self.node
                .build_template(
                    &dir,
                    &self.inputs.kernel,
                    &self.inputs.rootfs,
                    &recipe,
                    &slot,
                    &mut log,
                )
                .await
        }
        .await;
        if result.is_err() {
            self.node.remove_failed(&name, index).await;
        }
        self.network.unregister(index);
        self.slots.release(index);
        if self.closing.load(Ordering::SeqCst) {
            return Ok(());
        }
        let now = now_ms();
        match result {
            Ok((files, info)) => {
                self.db.set_build_guest(id, &info.guest_version)?;
                build.guest = Some(info.guest_version);
                let seconds = started.elapsed().as_secs_f64();
                let _ = writeln!(log, "== ready in {seconds:.1} s");
                eprintln!(
                    "template {:?} ({id}) ready in {seconds:.1} s",
                    build.template
                );
                self.publish(&build, spec, files, dir, true)?;
                if let (Some(store), Some(_)) = (&self.store, claim) {
                    let ready = self.current().values().find(|b| b.id == id).cloned();
                    let ready = ready.or_else(|| self.kept().get(id).cloned());
                    if let Some(ready) = ready
                        && !ready.uploading.swap(true, Ordering::SeqCst)
                    {
                        self.upload(store, &key, &ready).await;
                        ready.uploading.store(false, Ordering::SeqCst);
                    }
                }
            }
            Err(error) => {
                let message = format!("{error:#}");
                let _ = writeln!(log, "== failed: {message}");
                eprintln!("build {id} of {:?} failed: {message}", build.template);
                for path in Build::at(&dir, self.node.backend(), recipe.limits, true).files() {
                    let _ = std::fs::remove_file(path);
                }
                self.db
                    .set_build_state(id, build_state::FAILED, now, Some(&message))?;
            }
        }
        Ok(())
    }

    async fn unpack(
        &self,
        build: &db::Build,
        spec: &TemplateSpec,
        policies: &[spawn_egress::Policy],
        recipe: &Recipe,
        slot: &Slot<'_>,
        log: Log<'_>,
    ) -> Result<()> {
        let tenant = split(&build.template).0;
        let attached = self
            .secrets
            .specs(tenant, &spec.registry_secrets)
            .map_err(|e| anyhow::anyhow!("{}", e.message))?
            .into_iter()
            .map(|(name, _)| {
                Ok(Attached {
                    name,
                    placeholder: ids::placeholder()?,
                })
            })
            .collect::<Result<Vec<_>>>()?;
        self.network.register(
            slot.index,
            &format!("build {} image", build.id),
            tenant,
            policies.to_vec(),
            attached,
        );
        let dir = self.dir.join(&build.id);
        let unpacked = self
            .node
            .unpack_image(
                &dir,
                &self.inputs.kernel,
                &self.inputs.rootfs,
                recipe,
                slot,
                log,
            )
            .await;
        self.network.unregister(slot.index);
        let digest = unpacked?;
        let _ = writeln!(log, "== image {digest}");
        Ok(())
    }

    fn begin(&self, build: &db::Build, store_key: &str) -> Result<bool> {
        if self.closing.load(Ordering::SeqCst) {
            return Ok(false);
        }
        if !self.wanted(build)? {
            self.db
                .set_build_state(&build.id, build_state::REMOVED, now_ms(), None)?;
            return Ok(false);
        }
        Ok(self
            .db
            .start_build(&build.id, &self.fingerprint, store_key, now_ms())?)
    }

    fn wanted(&self, build: &db::Build) -> Result<bool> {
        if build.root {
            return Ok(true);
        }
        let Some(template) = self.db.get_template(&build.template)? else {
            return Ok(false);
        };
        let current: TemplateSpec = serde_json::from_str(&template.spec)?;
        let built: TemplateSpec = serde_json::from_str(&build.spec)?;
        Ok(current.for_build() == built.for_build())
    }

    fn publish(
        &self,
        build: &db::Build,
        spec: TemplateSpec,
        files: Build,
        dir: PathBuf,
        local: bool,
    ) -> Result<()> {
        let now = now_ms();
        let build = &db::Build {
            guest: self.guest_of(build, &spec)?,
            ..build.clone()
        };
        self.save_compat(&dir);
        self.save_guest(build, &dir);
        if build.root {
            self.db
                .set_build_state(&build.id, build_state::READY, now, None)?;
            let ready = Arc::new(ReadyBuild::new(&self.db, build, files, spec, dir, local));
            ready.retired.store(true, Ordering::SeqCst);
            self.kept().insert(build.id.clone(), ready);
            eprintln!(
                "template {:?} was built again for persistent sandboxes ({})",
                build.template, build.id
            );
            return Ok(());
        }
        let mut current = self.current();
        let newer = current
            .get(&build.template)
            .is_some_and(|c| c.seq > build.seq);
        if newer || !self.wanted(build)? {
            drop(current);
            self.db
                .set_build_state(&build.id, build_state::REMOVED, now, None)?;
            remove_dir(&dir);
            return Ok(());
        }
        self.db
            .set_build_state(&build.id, build_state::READY, now, None)?;
        let ready = Arc::new(ReadyBuild::new(&self.db, build, files, spec, dir, local));
        if let Some(old) = current.insert(build.template.clone(), ready) {
            self.db
                .set_build_state(&old.id, build_state::REMOVED, now, None)?;
            self.retire(old);
        }
        eprintln!("template {:?} is ready ({})", build.template, build.id);
        Ok(())
    }

    pub fn key(&self, ns: Option<&str>, template: &str) -> Result<String, ApiError> {
        self.resolve(ns, template)
            .map_err(|error| match error.code {
                Code::NotFound => {
                    ApiError::invalid(format!("template {template:?} does not exist"))
                }
                _ => error,
            })
    }

    pub fn ready(
        &self,
        ns: Option<&str>,
        template: &str,
    ) -> Result<(String, Arc<ReadyBuild>), ApiError> {
        let key = self.key(ns, template)?;
        if let Some(build) = self.current().get(&key) {
            return Ok((key, Arc::clone(build)));
        }
        let pending = self.db.latest_build(&key)?.is_some_and(|b| {
            matches!(
                b.state.as_str(),
                build_state::QUEUED | build_state::BUILDING
            )
        });
        if pending && self.db.had_outdated_build(&key)? {
            return Err(ApiError::new(
                Code::Rebuilding,
                format!("template {template:?} is being built again for this host; try again soon"),
            ));
        }
        Err(ApiError::new(
            Code::Conflict,
            format!("template {template:?} has no ready build yet"),
        ))
    }

    pub fn put(
        self: &Arc<Self>,
        ns: Option<&str>,
        mut spec: TemplateSpec,
    ) -> Result<(TemplateView, BuildView), ApiError> {
        spec.check(self.defaults)?;
        self.secrets.specs(ns, &spec.registry_secrets)?;
        let key = scoped(ns, &spec.name);
        let json = serde_json::to_string(&spec).map_err(ApiError::internal)?;
        let only_settings = self
            .db
            .get_template(&key)?
            .and_then(|t| serde_json::from_str::<TemplateSpec>(&t.spec).ok())
            .is_some_and(|old| {
                old.min_warm != spec.min_warm || old.expire_unused_s != spec.expire_unused_s
            });
        self.db.put_template(&key, &json, now_ms())?;
        let same = if only_settings {
            self.same_build(&key, &spec)?
        } else {
            None
        };
        let build = match same {
            Some(build) => build,
            None => {
                let build = self.new_build(&key, &json)?;
                self.queue(build.id.clone());
                build
            }
        };
        let template = self
            .db
            .get_template(&key)?
            .ok_or_else(|| template_not_found(&spec.name))?;
        Ok((self.view(template)?, build_view(&build, None)))
    }

    pub fn get(&self, ns: Option<&str>, name: &str) -> Result<TemplateView, ApiError> {
        let key = self.resolve(ns, name)?;
        let template = self
            .db
            .get_template(&key)?
            .ok_or_else(|| template_not_found(name))?;
        self.view(template)
    }

    pub fn list(&self, ns: Option<&str>) -> Result<Vec<TemplateView>, ApiError> {
        self.db
            .list_templates()?
            .into_iter()
            .filter(|t| ns.is_none() || split(&t.name).0.is_none_or(|own| Some(own) == ns))
            .map(|t| self.view(t))
            .collect()
    }

    fn resolve(&self, ns: Option<&str>, name: &str) -> Result<String, ApiError> {
        if !is_template_name(name) {
            return Err(template_not_found(name));
        }
        if let Some(tenant) = ns {
            let own = scoped(Some(tenant), name);
            if self.db.get_template(&own)?.is_some() {
                return Ok(own);
            }
        }
        match self.db.get_template(name)? {
            Some(_) => Ok(name.to_owned()),
            None => Err(template_not_found(name)),
        }
    }

    fn view(&self, template: db::Template) -> Result<TemplateView, ApiError> {
        let spec = serde_json::from_str(&template.spec).map_err(ApiError::internal)?;
        let current_build = self.current().get(&template.name).map(|b| b.id.clone());
        let latest_build = self
            .db
            .latest_build(&template.name)?
            .map(|b| build_view(&b, None));
        Ok(TemplateView {
            spec,
            tenant: split(&template.name).0.map(str::to_owned),
            created_at: rfc3339_ms(template.created_at),
            updated_at: rfc3339_ms(template.updated_at),
            current_build,
            latest_build,
        })
    }

    pub fn delete(&self, ns: Option<&str>, name: &str) -> Result<(), ApiError> {
        if name == BASE_TEMPLATE {
            return Err(ApiError::invalid(format!(
                "{BASE_TEMPLATE:?} is built in and cannot be deleted"
            )));
        }
        let key = self.resolve(ns, name)?;
        if split(&key).0 != ns {
            return Err(ApiError::new(
                Code::Forbidden,
                format!("template {name:?} is org-wide; it is read-only to tenants"),
            ));
        }
        let mut current = self.current();
        if !self.db.delete_template(&key, now_ms())? {
            return Err(template_not_found(name));
        }
        if let Some(old) = current.remove(&key) {
            self.retire(old);
        }
        Ok(())
    }

    pub fn expire_unused(&self, now: i64) -> Result<Vec<String>> {
        let due: Vec<(db::Template, i64)> = self
            .db
            .list_templates()?
            .into_iter()
            .filter_map(|t| {
                let spec: TemplateSpec = serde_json::from_str(&t.spec).ok()?;
                let after = i64::from(spec.expire_unused_s) * 1000;
                (after > 0 && now - t.updated_at >= after).then_some((t, after))
            })
            .collect();
        if due.is_empty() {
            return Ok(Vec::new());
        }
        let uses = self.db.template_last_uses()?;
        let mut gone = Vec::new();
        for (template, after) in due {
            let recent = uses.iter().any(|u| {
                (u.template == template.name
                    || scoped(Some(&u.tenant), &u.template) == template.name)
                    && (u.in_use || now - u.last < after)
            });
            if recent {
                continue;
            }
            let mut current = self.current();
            if !self
                .db
                .delete_template_saved(&template.name, Some(template.updated_at), now)?
            {
                continue;
            }
            if let Some(old) = current.remove(&template.name) {
                self.retire(old);
            }
            drop(current);
            eprintln!("template {:?} was not used and is deleted", template.name);
            gone.push(template.name);
        }
        Ok(gone)
    }

    pub fn building(&self) -> Vec<(String, String, Limits)> {
        self.db
            .builds_in(&[build_state::BUILDING])
            .unwrap_or_default()
            .into_iter()
            .filter(|b| !b.root)
            .filter_map(|b| {
                let spec: TemplateSpec = serde_json::from_str(&b.spec).ok()?;
                Some((b.template, b.spec, limits(&spec.resources)))
            })
            .collect()
    }

    pub fn build(&self, ns: Option<&str>, template: &str, id: &str) -> Result<BuildView, ApiError> {
        let key = self.resolve(ns, template)?;
        let build = ids::is_valid_id("bld", id)
            .then(|| self.db.get_build(id))
            .transpose()?
            .flatten()
            .filter(|b| b.template == key)
            .ok_or_else(|| ApiError::new(Code::NotFound, "build not found"))?;
        let log = tail(&self.dir.join(id).join(LOG_FILE)).ok();
        Ok(build_view(&build, Some(log.unwrap_or_default())))
    }

    pub fn fingerprint(&self) -> &str {
        &self.fingerprint
    }

    pub fn cpu(&self) -> &str {
        &self.cpu
    }

    pub fn backend(&self) -> Backend {
        self.node.backend()
    }

    pub fn base_rootfs(&self) -> &std::path::Path {
        &self.inputs.rootfs
    }

    pub fn ready_builds(&self) -> Vec<(String, String, Limits)> {
        self.current()
            .iter()
            .map(|(key, ready)| (key.clone(), ready.id.clone(), ready.build.limits))
            .collect()
    }

    pub fn sync(self: &Arc<Self>, key: &str, spec: &str) -> Result<(), ApiError> {
        if key == BASE_TEMPLATE {
            return Ok(());
        }
        if self.db.get_template(key)?.is_some_and(|t| t.spec == spec) {
            return Ok(());
        }
        let parsed = serde_json::from_str::<TemplateSpec>(spec)
            .map_err(|e| ApiError::invalid(format!("template {key:?}: {e}")))?;
        self.db.put_template(key, spec, now_ms())?;
        if parsed.snapshot.is_some() && self.store.is_none() {
            return Ok(());
        }
        if self.same_build(key, &parsed)?.is_none() {
            let build = self.new_build(key, spec)?;
            self.queue(build.id);
        }
        Ok(())
    }

    fn same_build(&self, key: &str, spec: &TemplateSpec) -> Result<Option<db::Build>, ApiError> {
        let Some(build) = self.db.latest_build(key)? else {
            return Ok(None);
        };
        let live = [
            build_state::QUEUED,
            build_state::BUILDING,
            build_state::READY,
        ];
        let same = live.contains(&build.state.as_str())
            && serde_json::from_str::<TemplateSpec>(&build.spec)
                .is_ok_and(|built| built.for_build() == spec.for_build());
        Ok(same.then_some(build))
    }

    pub fn min_warm(&self) -> Vec<(String, Arc<ReadyBuild>, usize)> {
        let Ok(templates) = self.db.list_templates() else {
            return Vec::new();
        };
        let current = self.current();
        templates
            .into_iter()
            .filter_map(|t| {
                let spec: TemplateSpec = serde_json::from_str(&t.spec).ok()?;
                let min = usize::try_from(spec.min_warm).ok().filter(|m| *m > 0)?;
                let build = Arc::clone(current.get(&t.name)?);
                Some((t.name, build, min))
            })
            .collect()
    }

    pub fn remove_others(&self, keep: &HashSet<String>) -> Result<(), ApiError> {
        let fresh: HashSet<String> = {
            let mut fresh = self.fresh.lock().unwrap_or_else(|e| e.into_inner());
            fresh.retain(|_, saved| saved.elapsed() < FRESH_SNAPSHOT);
            fresh.keys().cloned().collect()
        };
        for template in self.db.list_templates()? {
            let kept = keep.contains(&template.name) || fresh.contains(&template.name);
            if template.name == BASE_TEMPLATE || kept {
                continue;
            }
            let mut current = self.current();
            self.db.delete_template(&template.name, now_ms())?;
            if let Some(old) = current.remove(&template.name) {
                self.retire(old);
            }
        }
        Ok(())
    }

    fn store_key(&self, spec: &TemplateSpec, policies: &[spawn_egress::Policy]) -> Result<String> {
        let policies = if spec.snapshot.is_some() {
            &[]
        } else {
            policies
        };
        Ok(store::key(
            &self.fingerprint,
            &self.cpu,
            &serde_json::to_string(&spec.for_build())?,
            &serde_json::to_string(policies)?,
        ))
    }

    pub fn begin_snapshot(
        &self,
        key: &str,
        spec: &TemplateSpec,
    ) -> Result<(db::Build, PathBuf), ApiError> {
        if self.db.get_template(key)?.is_some() {
            return Err(ApiError::new(
                Code::Conflict,
                format!("template {:?} already exists", spec.name),
            ));
        }
        let json = serde_json::to_string(spec).map_err(ApiError::internal)?;
        self.db.put_template(key, &json, now_ms())?;
        self.fresh
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(key.to_owned(), Instant::now());
        let build = self.new_build(key, &json)?;
        let dir = self.dir.join(&build.id);
        Ok((build, dir))
    }

    pub async fn finish_snapshot(
        &self,
        build: &db::Build,
        spec: &TemplateSpec,
        saved: Result<()>,
    ) -> Result<(), ApiError> {
        let dir = self.dir.join(&build.id);
        let published = async {
            saved?;
            let key = self.store_key(spec, &[])?;
            if !self
                .db
                .start_build(&build.id, &self.fingerprint, &key, now_ms())?
            {
                bail!("the template changed");
            }
            let mut build = build.clone();
            build.store_key = Some(key);
            let limits = limits(&spec.resources);
            let files = Build::at(&dir, self.node.backend(), limits, spec.has_layer())
                .with_own_rootfs(spec.own_rootfs());
            files.add_kernel(&self.inputs.kernel)?;
            self.publish(&build, spec.clone(), files, dir.clone(), true)?;
            self.current()
                .get(&build.template)
                .filter(|ready| ready.id == build.id)
                .cloned()
                .context("the template changed")
        }
        .await;
        let ready = match published {
            Ok(ready) => ready,
            Err(error) => {
                remove_dir(&dir);
                let _ = self
                    .db
                    .fail_build(&build.id, now_ms(), &format!("{error:#}"));
                self.forget(&build.template);
                return Err(ApiError::internal(format!("save the snapshot: {error:#}")));
            }
        };
        if let (Some(store), Some(key)) = (&self.store, ready.store_key.clone())
            && !ready.uploading.swap(true, Ordering::SeqCst)
        {
            self.upload(store, &key, &ready).await;
            ready.uploading.store(false, Ordering::SeqCst);
        }
        Ok(())
    }

    fn forget(&self, key: &str) {
        let mut current = self.current();
        if let Err(error) = self.db.delete_template(key, now_ms()) {
            eprintln!("remove template {key:?}: {error}");
        }
        if let Some(old) = current.remove(key) {
            self.retire(old);
        }
        self.fresh
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(key);
    }

    pub fn close(&self) {
        self.closing.store(true, Ordering::SeqCst);
        self.builds.close();
    }
}

fn template_not_found(name: &str) -> ApiError {
    ApiError::new(Code::NotFound, format!("template {name:?} not found"))
}

fn build_view(build: &db::Build, log: Option<String>) -> BuildView {
    BuildView {
        id: build.id.clone(),
        template: split(&build.template).1.to_owned(),
        state: build.state.clone(),
        created_at: rfc3339_ms(build.created_at),
        started_at: build.started_at.map(rfc3339_ms),
        finished_at: build.finished_at.map(rfc3339_ms),
        error: build.error.clone(),
        log,
    }
}

pub fn limits(resources: &Resources) -> Limits {
    Limits {
        vcpus: resources
            .vcpus
            .and_then(|v| u8::try_from(v).ok())
            .unwrap_or(1),
        memory_mib: resources.memory_mib.unwrap_or(256),
        disk_io: spawn_node::io::DiskIoLimits {
            read_mbps: resources.disk_read_mbps,
            write_mbps: resources.disk_write_mbps,
            read_iops: resources.disk_read_iops,
            write_iops: resources.disk_write_iops,
        },
    }
}

fn remove_all_but_log(dir: &Path) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        if entry.file_name() != LOG_FILE {
            let path = entry.path();
            let removed = if path.is_dir() {
                std::fs::remove_dir_all(&path)
            } else {
                std::fs::remove_file(&path)
            };
            if let Err(error) = removed {
                eprintln!("warning: remove {}: {error}", path.display());
            }
        }
    }
}

fn disk_usage(dir: &Path) -> u64 {
    let Ok(builds) = std::fs::read_dir(dir) else {
        return 0;
    };
    builds
        .flatten()
        .filter_map(|build| std::fs::read_dir(build.path()).ok())
        .flatten()
        .flatten()
        .filter(|f| !matches!(f.file_name().to_str(), Some("rootfs.ext4" | "vmlinux")))
        .filter_map(|f| f.metadata().ok())
        .map(|m| m.blocks() * 512)
        .sum()
}

fn remove_dir(dir: &Path) {
    if let Err(error) = std::fs::remove_dir_all(dir)
        && error.kind() != io::ErrorKind::NotFound
    {
        eprintln!("warning: remove {}: {error}", dir.display());
    }
}

const BUILD_FORMAT: &[u8] = b"build-format-4\0";

fn fingerprint(files: &[PathBuf], extra: &[u8]) -> Result<String> {
    let mut hasher = Sha256::new();
    let mut buf = vec![0; 1024 * 1024];
    for path in files {
        let mut file = File::open(path).with_context(|| format!("open {}", path.display()))?;
        loop {
            let n = file.read(&mut buf)?;
            if n == 0 {
                break;
            }
            hasher.update(&buf[..n]);
        }
        hasher.update([0xff; 8]);
    }
    hasher.update(extra);
    Ok(hasher
        .finalize()
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect())
}

fn tail(path: &Path) -> io::Result<String> {
    let mut file = File::open(path)?;
    let len = file.metadata()?.len();
    file.seek(SeekFrom::Start(len.saturating_sub(LOG_TAIL_BYTES)))?;
    let mut bytes = Vec::new();
    file.read_to_end(&mut bytes)?;
    Ok(String::from_utf8_lossy(&bytes).into_owned())
}

struct CappedLog {
    file: File,
    written: u64,
}

impl CappedLog {
    fn create(path: &Path) -> io::Result<Self> {
        Ok(Self {
            file: File::create(path)?,
            written: 0,
        })
    }
}

impl Write for CappedLog {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        if self.written < MAX_LOG_BYTES {
            let room = usize::try_from(MAX_LOG_BYTES - self.written).unwrap_or(usize::MAX);
            let part = &bytes[..bytes.len().min(room)];
            self.file.write_all(part)?;
            self.written += part.len() as u64;
            if self.written == MAX_LOG_BYTES {
                self.file.write_all(b"\n[log truncated]\n")?;
            }
        }
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        self.file.flush()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::SnapshotOf;

    fn build(fingerprint: &str, guest: Option<&str>) -> db::Build {
        let db = Db::memory().unwrap();
        db.insert_build("b", "py", "{}", fingerprint, 1).unwrap();
        if let Some(guest) = guest {
            db.set_build_guest("b", guest).unwrap();
        }
        db.get_build("b").unwrap().unwrap()
    }

    #[test]
    fn tells_why_a_recorded_build_cannot_be_used() {
        let host = spawn_proto::PROTOCOL_VERSION;
        let old = spawn_proto::version_string(&spawn_proto::guest::v1::ProtocolVersion {
            minor: host.minor.saturating_sub(3),
            ..host
        });
        let close = spawn_proto::version_string(&spawn_proto::guest::v1::ProtocolVersion {
            minor: host.minor.saturating_sub(2),
            ..host
        });
        let next = spawn_proto::version_string(&spawn_proto::guest::v1::ProtocolVersion {
            major: host.major + 1,
            ..host
        });
        assert!(guest_too_old(&build("f", Some(&old))));
        assert!(guest_too_old(&build("f", Some(&next))));
        assert!(!guest_too_old(&build("f", Some(&close))));
        assert!(!guest_too_old(&build("f", None)));
        assert!(!guest_too_old(&build("f", Some("garbled"))));

        let of = |b: Option<&db::Build>| RebuildReason::of(b, "f").as_str();
        assert_eq!(of(None), "missing");
        assert_eq!(of(Some(&build("f", None))), "missing");
        assert_eq!(of(Some(&build("g", None))), "outdated");
        assert_eq!(of(Some(&build("g", Some(&close)))), "outdated");
        assert_eq!(of(Some(&build("g", Some(&next)))), "guest_too_old");
    }

    #[test]
    fn rebuilds_of_the_same_spec_on_one_host_share_a_key() {
        let spec = TemplateSpec::base(Resources::default());
        let key = rebuild_key("py", &spec, "f");
        let warm = TemplateSpec {
            min_warm: 3,
            expire_unused_s: 60,
            ..spec.clone()
        };
        assert_eq!(rebuild_key("py", &warm, "f"), key);
        assert_ne!(rebuild_key("py", &spec, "g"), key);
        assert_ne!(rebuild_key("js", &spec, "f"), key);
        let setup = TemplateSpec {
            setup: vec!["make".into()],
            ..spec
        };
        assert_ne!(rebuild_key("py", &setup, "f"), key);
    }

    async fn templates(db: Db, dir: &Path) -> Arc<Templates> {
        let (cert, key) = spawn_egress::tls::generate_ca().unwrap();
        let ca = Arc::new(spawn_egress::Ca::load(&cert, &key).unwrap());
        let store = spawn_egress::SecretStore::default();
        let sbox = crate::secretbox::SecretBox::new(&[7; 32]).unwrap();
        let secrets = Secrets::load(db.clone(), sbox, store.clone()).unwrap();
        let proxy = spawn_egress::Egress::start(
            0,
            0,
            spawn_egress::Policy::allow_all(),
            Arc::clone(&ca),
            store,
            Arc::new(|_| {}),
        )
        .await
        .unwrap();
        let node = Node {
            host: spawn_node::firecracker::Host {
                jailer: dir.join("jailer"),
                firecracker: dir.join("firecracker"),
                jails: dir.join("jails"),
                logs: dir.join("logs"),
                ksm: false,
                pins: None,
                io_engine: IoEngine::Sync,
                huge_pages: None,
            },
            runsc: None,
            dns: std::net::Ipv4Addr::LOCALHOST,
        };
        Arc::new(Templates {
            db,
            node: Arc::new(node),
            slots: Arc::new(Slots::new(1)),
            network: Arc::new(Network {
                proxy,
                policy: spawn_egress::Policy::allow_all(),
                ca_pem: cert,
            }),
            secrets: Arc::new(secrets),
            inputs: Inputs {
                kernel: dir.join("vmlinux"),
                rootfs: dir.join("rootfs.ext4"),
                runtime: dir.join("firecracker"),
            },
            dir: dir.join("builds"),
            fingerprint: "f".into(),
            compat: "c".into(),
            extra: Vec::new(),
            defaults: Resources::default(),
            builds: Arc::new(Semaphore::new(1)),
            current: Mutex::new(HashMap::new()),
            kept: Mutex::new(HashMap::new()),
            closing: AtomicBool::new(false),
            store: None,
            cache_bytes: 0,
            cpu: String::new(),
            fresh: Mutex::new(HashMap::new()),
            rebuilds: Mutex::new(HashMap::new()),
            collects: true,
        })
    }

    fn publish_build(templates: &Templates, spec: &TemplateSpec) -> String {
        let json = serde_json::to_string(spec).unwrap();
        templates
            .db
            .put_template(&spec.name, &json, now_ms())
            .unwrap();
        let build = templates.new_build(&spec.name, &json).unwrap();
        let dir = templates.dir.join(&build.id);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("vm.mem"), b"memory").unwrap();
        let files = Build::at(&dir, Backend::Firecracker, limits(&spec.resources), false);
        templates
            .publish(&build, spec.clone(), files, dir, true)
            .unwrap();
        build.id
    }

    fn persistent_sandbox(templates: &Templates, id: &str, ready: &ReadyBuild) {
        let sandbox = db::Sandbox {
            id: id.into(),
            tenant: "t1".into(),
            state: db::state::STARTING.into(),
            template: ready.spec.name.clone(),
            build: Some(ready.id.clone()),
            labels: Default::default(),
            secrets: Vec::new(),
            egress: spawn_egress::Policy::allow_all(),
            created_at: now_ms(),
            expires_at: i64::MAX,
            idle_pause_s: 3600,
            paused_at: None,
            node: None,
            vcpus: 1,
            memory_mib: 256,
            volumes: Vec::new(),
            persistent: true,
            generation: 1,
            cold_starts: 0,
            last_cold_start_at: None,
            first_start: false,
        };
        let start = db::StartRecord {
            sandbox: id.into(),
            tenant: "t1".into(),
            template: ready.spec.name.clone(),
            build: ready.id.clone(),
            spec: serde_json::to_string(&ready.spec).unwrap(),
            vcpus: 1,
            memory_mib: 256,
            egress: spawn_egress::Policy::allow_all(),
            secrets: Vec::new(),
            volumes: Vec::new(),
            ports: "{}".into(),
            idle_pause_s: 3600,
            env: vec![1],
            created_at: now_ms(),
            updated_at: now_ms(),
        };
        templates
            .db
            .insert_persistent(&sandbox, &start, None)
            .unwrap()
            .unwrap();
        assert!(templates.db.start_running(id, 1).unwrap());
    }

    async fn with_store(name: &str) -> (Arc<Templates>, Arc<BuildStore>, PathBuf) {
        let dir = std::env::temp_dir().join(format!("spawnbox-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let mut templates = templates(Db::memory().unwrap(), &dir).await;
        std::fs::create_dir_all(&templates.dir).unwrap();
        let url = format!("file://{}", dir.join("store").display());
        let store = Arc::new(BuildStore::open(&url).unwrap());
        Arc::get_mut(&mut templates).unwrap().store = Some(Arc::clone(&store));
        (templates, store, dir)
    }

    fn queued(templates: &Arc<Templates>, name: &str) -> (String, String) {
        let json = format!(r#"{{"name":"{name}"}}"#);
        templates.db.put_template(name, &json, now_ms()).unwrap();
        let build = templates.new_build(name, &json).unwrap();
        let key = templates.inputs_of(&build).unwrap().2;
        templates.queue(build.id.clone());
        (build.id, key)
    }

    fn state_of(templates: &Templates, id: &str) -> String {
        templates.db.get_build(id).unwrap().unwrap().state
    }

    async fn reaches(templates: &Templates, id: &str, state: &str) {
        for _ in 0..500 {
            if state_of(templates, id) == state {
                return;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        panic!("{id} is {}, not {state}", state_of(templates, id));
    }

    #[tokio::test]
    async fn claims_a_build_only_when_it_can_start() {
        let (templates, store, dir) = with_store("claim-late").await;
        let busy = templates.builds.acquire().await.unwrap();
        let (_, key) = queued(&templates, "waiting");
        tokio::time::sleep(Duration::from_millis(200)).await;
        assert_eq!(
            store.claim(&key, CLAIM_STALE).await.unwrap(),
            store::Claim::Mine
        );
        drop(busy);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn a_build_store_keeps_the_order_of_the_queue() {
        let (templates, _, dir) = with_store("queue-order").await;
        let busy = templates.builds.acquire().await.unwrap();
        let mut ids = Vec::new();
        for i in 0..12 {
            ids.push(queued(&templates, &format!("t{i}")).0);
        }
        tokio::time::sleep(Duration::from_millis(200)).await;
        drop(busy);
        for id in &ids {
            reaches(&templates, id, build_state::FAILED).await;
        }
        let ends: Vec<_> = ids
            .iter()
            .map(|id| {
                let build = templates.db.get_build(id).unwrap().unwrap();
                (build.started_at, build.finished_at)
            })
            .collect();
        assert!(ends.is_sorted(), "{ends:?}");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[tokio::test]
    async fn a_build_on_another_host_holds_no_slot_and_skips_the_queue_when_stored() {
        let (templates, store, dir) = with_store("claim-held").await;
        let busy = templates.builds.acquire().await.unwrap();
        let (held, key) = queued(&templates, "held");
        assert_eq!(
            store.claim(&key, CLAIM_STALE).await.unwrap(),
            store::Claim::Mine
        );
        drop(busy);
        let (other, _) = queued(&templates, "other");
        reaches(&templates, &other, build_state::FAILED).await;
        assert_eq!(state_of(&templates, &held), build_state::QUEUED);

        let busy = templates.builds.acquire().await.unwrap();
        let manifests = dir.join("store").join("builds");
        std::fs::create_dir_all(&manifests).unwrap();
        std::fs::write(manifests.join(format!("{key}.json")), b"broken").unwrap();
        reaches(&templates, &held, build_state::BUILDING).await;
        tokio::time::sleep(Duration::from_millis(200)).await;
        assert_eq!(state_of(&templates, &held), build_state::BUILDING);
        drop(busy);
        reaches(&templates, &held, build_state::FAILED).await;
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[tokio::test]
    async fn deletes_only_templates_that_nobody_used_in_time() {
        let dir = std::env::temp_dir().join(format!("spawnbox-expiry-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let templates = templates(Db::memory().unwrap(), &dir).await;
        let hour = 3_600_000;
        let later = now_ms() + 2 * hour;
        let mut builds = HashMap::new();
        for (name, expire_unused_s) in [
            ("forever", 0),
            ("unused", 3600),
            ("used", 3600),
            ("shared", 3600),
            ("ended", 3600),
        ] {
            let spec = TemplateSpec {
                name: name.into(),
                expire_unused_s,
                ..TemplateSpec::base(Resources::default())
            };
            builds.insert(name, publish_build(&templates, &spec));
        }
        for (id, name) in [("sbx_u", "used"), ("sbx_s", "shared"), ("sbx_e", "ended")] {
            let (_, ready) = templates.ready(None, name).unwrap();
            persistent_sandbox(&templates, id, &ready);
        }
        templates
            .db
            .set_state("sbx_e", 1, db::state::DELETED, later - hour / 2)
            .unwrap();

        assert!(templates.expire_unused(now_ms()).unwrap().is_empty());
        assert_eq!(templates.expire_unused(later).unwrap(), ["unused"]);
        assert!(templates.get(None, "unused").is_err());
        assert!(!templates.dir.join(&builds["unused"]).exists());
        assert!(templates.dir.join(&builds["used"]).exists());
        assert_eq!(templates.expire_unused(later + hour).unwrap(), ["ended"]);

        let saved = templates.db.get_template("used").unwrap().unwrap();
        let before = Some(saved.updated_at - 1);
        assert!(
            !templates
                .db
                .delete_template_saved("used", before, later)
                .unwrap()
        );
        assert!(templates.ready(None, "used").is_ok());
        assert_eq!(templates.list(None).unwrap().len(), 3);
        drop(templates);
        let _ = std::fs::remove_dir_all(&dir);
    }

    struct Host {
        dir: PathBuf,
        db: Db,
    }

    impl Host {
        fn new(name: &str) -> Self {
            let dir = std::env::temp_dir().join(format!("spawnbox-{name}-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(dir.join("builds")).unwrap();
            let host = Self {
                dir,
                db: Db::memory().unwrap(),
            };
            host.install("vmlinux", "kernel 1");
            host.install("rootfs.ext4", "disk 1");
            host.install("firecracker", "runtime 1");
            host
        }

        fn install(&self, file: &str, content: &str) {
            let path = self.dir.join(file);
            let _ = std::fs::remove_file(&path);
            std::fs::write(path, content).unwrap();
        }

        async fn start(&self) -> Arc<Templates> {
            let mut templates = templates(self.db.clone(), &self.dir).await;
            let inputs = [
                self.dir.join("vmlinux"),
                self.dir.join("rootfs.ext4"),
                self.dir.join("firecracker"),
            ];
            let this = Arc::get_mut(&mut templates).unwrap();
            this.extra = b"extra".to_vec();
            this.fingerprint = fingerprint(&inputs, &this.extra).unwrap();
            this.compat = fingerprint(&inputs[2..], &this.extra).unwrap();
            templates.load().unwrap();
            templates
        }

        fn publish(&self, templates: &Templates, spec: &TemplateSpec) -> String {
            let json = serde_json::to_string(spec).unwrap();
            self.db.put_template(&spec.name, &json, now_ms()).unwrap();
            let build = templates.new_build(&spec.name, &json).unwrap();
            self.finish(templates, build, spec);
            self.db.latest_build(&spec.name).unwrap().unwrap().id
        }

        fn finish(&self, templates: &Templates, mut build: db::Build, spec: &TemplateSpec) {
            let guest = spawn_proto::version_string(&spawn_proto::PROTOCOL_VERSION);
            self.db.set_build_guest(&build.id, &guest).unwrap();
            build.guest = Some(guest);
            let dir = templates.dir.join(&build.id);
            self.write_files(templates, &dir, spec);
            let files = templates.files(&dir, spec);
            templates
                .publish(&build, spec.clone(), files, dir, true)
                .unwrap();
        }

        fn write_files(&self, templates: &Templates, dir: &Path, spec: &TemplateSpec) {
            std::fs::create_dir_all(dir).unwrap();
            let files = templates.files(dir, spec);
            for path in files.files() {
                std::fs::write(path, "saved").unwrap();
            }
            files
                .link_inputs(&templates.inputs.kernel, &templates.inputs.rootfs)
                .unwrap();
        }

        fn save_snapshot(&self, templates: &Templates, dir: &Path, spec: &TemplateSpec) {
            self.write_files(templates, dir, spec);
            std::fs::remove_file(dir.join(KERNEL)).unwrap();
        }

        fn forget_proofs(&self) {
            for entry in std::fs::read_dir(self.dir.join("builds")).unwrap() {
                let _ = std::fs::remove_file(entry.unwrap().path().join(COMPAT_FILE));
            }
        }

        fn forget_guest(&self, build: &str) {
            self.db.set_build_guest(build, "").unwrap();
            let _ = std::fs::remove_file(self.dir.join("builds").join(build).join(GUEST_FILE));
        }

        fn states(&self, template: &str) -> Vec<String> {
            let mut found = Vec::new();
            for state in ["ready", "outdated", "queued", "removed", "failed"] {
                for build in self.db.builds_in(&[state]).unwrap() {
                    if build.template == template {
                        found.push(state.to_owned());
                    }
                }
            }
            found
        }
    }

    impl Drop for Host {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.dir);
        }
    }

    fn named(name: &str) -> TemplateSpec {
        TemplateSpec {
            name: name.into(),
            setup: vec!["make".into()],
            ..TemplateSpec::base(Resources::default())
        }
    }

    #[tokio::test]
    async fn an_old_build_serves_until_its_replacement_is_ready() {
        for legacy in [false, true] {
            let host = Host::new(&format!("carry-{legacy}"));
            let spec = named("py");
            let image = TemplateSpec {
                base: Some("node:26".into()),
                ..named("image")
            };
            let before = host.start().await;
            let old = host.publish(&before, &spec);
            let old_image = host.publish(&before, &image);
            drop(before);
            if legacy {
                host.forget_proofs();
            }
            host.install("rootfs.ext4", "disk 2");
            host.install("vmlinux", "kernel 2");

            let after = host.start().await;
            let (_, ready) = after.ready(None, "py").unwrap();
            assert_eq!(ready.id, old, "legacy: {legacy}");
            assert!(!after.ensure_local(&ready).await.unwrap());
            assert_eq!(after.ready(None, "image").unwrap().1.id, old_image);
            assert_eq!(host.states("py"), ["ready", "queued"]);
            drop((ready, after));

            let again = host.start().await;
            assert_eq!(again.ready(None, "py").unwrap().1.id, old);
            assert_eq!(host.states("py"), ["ready", "queued"], "queued once");
            assert_eq!(
                std::fs::read(again.dir.join(&old).join("rootfs.ext4")).unwrap(),
                b"disk 1"
            );

            let next = host.db.latest_build("py").unwrap().unwrap();
            let new = next.id.clone();
            host.finish(&again, next, &spec);
            assert_eq!(again.ready(None, "py").unwrap().1.id, new);
            assert_eq!(host.states("py"), ["ready", "removed"]);
            assert!(!again.dir.join(&old).exists());
        }
    }

    #[tokio::test]
    async fn an_old_build_that_may_not_run_here_is_not_carried() {
        type Change = fn(&Host, &str);
        let changes: [(&str, Change); 5] = [
            ("runtime", |host, _| {
                host.install("firecracker", "runtime 2")
            }),
            ("legacy runtime", |host, _| {
                host.forget_proofs();
                host.install("firecracker", "runtime 2");
            }),
            ("old guest", |host, build| {
                host.db.set_build_guest(build, "0.1").unwrap();
            }),
            ("missing file", |host, build| {
                std::fs::remove_file(host.dir.join("builds").join(build).join("vm.mem")).unwrap();
            }),
            ("changed disk", |host, build| {
                host.forget_proofs();
                let disk = host.dir.join("builds").join(build).join("rootfs.ext4");
                std::fs::remove_file(&disk).unwrap();
                std::fs::write(disk, "other").unwrap();
            }),
        ];
        for (name, change) in changes {
            let host = Host::new("no-carry");
            let before = host.start().await;
            let old = host.publish(&before, &named("py"));
            drop(before);
            host.install("rootfs.ext4", "disk 2");
            change(&host, &old);
            let after = host.start().await;
            let error = after.ready(None, "py").err().unwrap();
            assert_eq!(error.code, Code::Rebuilding, "{name}");
            assert_eq!(host.states("py"), ["outdated", "queued"], "{name}");
            assert!(!after.dir.join(&old).exists(), "{name}");
        }
    }

    #[tokio::test]
    async fn a_template_that_never_had_a_build_is_not_rebuilding() {
        let host = Host::new("first-build");
        let templates = host.start().await;
        let json = serde_json::to_string(&named("py")).unwrap();
        host.db.put_template("py", &json, now_ms()).unwrap();
        templates.new_build("py", &json).unwrap();
        let error = templates.ready(None, "py").err().unwrap();
        assert_eq!(error.code, Code::Conflict);
    }

    #[tokio::test]
    async fn a_failed_replacement_leaves_the_old_build_and_is_tried_again() {
        let host = Host::new("carry-failed");
        let before = host.start().await;
        let old = host.publish(&before, &named("py"));
        drop(before);
        host.install("rootfs.ext4", "disk 2");
        let after = host.start().await;
        let next = host.db.latest_build("py").unwrap().unwrap();
        host.db
            .fail_build(&next.id, now_ms(), "no network")
            .unwrap();
        assert_eq!(after.ready(None, "py").unwrap().1.id, old);
        drop(after);

        let again = host.start().await;
        assert_eq!(again.ready(None, "py").unwrap().1.id, old);
        assert_eq!(host.states("py"), ["ready", "queued", "failed"]);
    }

    fn snapshot_of(build: Option<String>) -> TemplateSpec {
        TemplateSpec {
            snapshot: Some(SnapshotOf {
                id: "snp_a".into(),
                sandbox: "sbx_a".into(),
                build,
                layer: false,
                rootfs: false,
            }),
            ..named("saved")
        }
    }

    #[tokio::test]
    async fn a_carried_snapshot_template_stays_and_is_never_built_again() {
        for legacy in [false, true] {
            let host = Host::new("carry-snapshot");
            let before = host.start().await;
            let source = host.publish(&before, &named("py"));
            let spec = snapshot_of(Some(source));
            let (build, dir) = before.begin_snapshot("saved", &spec).unwrap();
            host.save_snapshot(&before, &dir, &spec);
            if legacy {
                let files = before.files(&dir, &spec);
                before
                    .publish(&build, spec.clone(), files, dir, true)
                    .unwrap();
                host.forget_proofs();
                host.forget_guest(&build.id);
            } else {
                before.finish_snapshot(&build, &spec, Ok(())).await.unwrap();
            }
            drop(before);
            for disk in ["disk 2", "disk 3"] {
                host.install("rootfs.ext4", disk);
                let after = host.start().await;
                let (_, ready) = after.ready(None, "saved").unwrap();
                assert_eq!(ready.id, build.id, "{disk}, legacy {legacy}");
                assert_eq!(host.states("saved"), ["ready"], "{disk}, legacy {legacy}");
            }
        }
    }

    #[tokio::test]
    async fn a_snapshot_template_survives_a_plain_restart() {
        for legacy in [false, true] {
            let host = Host::new("restart-snapshot");
            let before = host.start().await;
            let source = host.publish(&before, &named("py"));
            let spec = snapshot_of(Some(source));
            let (build, dir) = before.begin_snapshot("saved", &spec).unwrap();
            host.save_snapshot(&before, &dir, &spec);
            if legacy {
                let files = before.files(&dir, &spec);
                before
                    .publish(&build, spec.clone(), files, dir.clone(), true)
                    .unwrap();
            } else {
                before.finish_snapshot(&build, &spec, Ok(())).await.unwrap();
            }
            drop(before);
            let after = host.start().await;
            let (_, ready) = after.ready(None, "saved").unwrap();
            assert_eq!(ready.id, build.id, "legacy {legacy}");
            assert!(!ready.carried);
            assert_eq!(
                std::fs::read_to_string(dir.join(KERNEL)).unwrap(),
                "kernel 1"
            );
        }
    }

    #[tokio::test]
    async fn a_snapshot_template_without_its_memory_or_disk_is_dropped() {
        for (missing, upgrade) in [
            ("vm.mem", false),
            ("vm.mem", true),
            ("rootfs.ext4", false),
            ("rootfs.ext4", true),
        ] {
            let host = Host::new("broken-snapshot");
            let before = host.start().await;
            let source = host.publish(&before, &named("py"));
            let spec = snapshot_of(Some(source));
            let (build, dir) = before.begin_snapshot("saved", &spec).unwrap();
            host.save_snapshot(&before, &dir, &spec);
            before.finish_snapshot(&build, &spec, Ok(())).await.unwrap();
            drop(before);
            std::fs::remove_file(dir.join(missing)).unwrap();
            if upgrade {
                host.install("rootfs.ext4", "disk 2");
            }
            let after = host.start().await;
            assert!(after.ready(None, "saved").is_err(), "{missing} {upgrade}");
            assert_eq!(host.states("saved"), ["outdated"], "{missing} {upgrade}");
        }
    }

    #[tokio::test]
    async fn a_snapshot_template_with_an_unknown_guest_is_not_carried() {
        for source in [None, Some("bld_gone".to_owned())] {
            let host = Host::new("carry-snapshot-unknown");
            let before = host.start().await;
            host.publish(&before, &named("py"));
            let spec = snapshot_of(source.clone());
            let (build, dir) = before.begin_snapshot("saved", &spec).unwrap();
            host.write_files(&before, &dir, &spec);
            before.finish_snapshot(&build, &spec, Ok(())).await.unwrap();
            drop(before);
            host.install("rootfs.ext4", "disk 2");
            let after = host.start().await;
            assert!(after.ready(None, "saved").is_err(), "{source:?}");
            assert!(after.ready(None, "py").is_ok(), "{source:?}");
        }
    }

    #[tokio::test]
    async fn a_build_without_a_recorded_guest_is_carried_only_when_another_proves_it() {
        for proof in [true, false] {
            let host = Host::new("carry-fetched");
            let before = host.start().await;
            let old = host.publish(&before, &named("py"));
            let other = host.publish(&before, &named("js"));
            drop(before);
            host.forget_guest(&old);
            if !proof {
                host.forget_guest(&other);
            }
            host.install("rootfs.ext4", "disk 2");
            let after = host.start().await;
            assert_eq!(after.ready(None, "py").is_ok(), proof);
        }
    }

    #[tokio::test]
    async fn a_snapshot_never_proves_the_guest_of_other_builds() {
        let host = Host::new("carry-snapshot-guest");
        let before = host.start().await;
        let source = host.publish(&before, &named("js"));
        let fetched = host.publish(&before, &named("py"));
        let saved = host.publish(&before, &snapshot_of(Some(source.clone())));
        drop(before);
        for build in [&source, &fetched] {
            host.forget_guest(build);
        }
        assert!(host.db.get_build(&saved).unwrap().unwrap().guest.is_some());
        host.install("rootfs.ext4", "disk 2");
        let after = host.start().await;
        assert!(after.ready(None, "py").is_err());
        assert!(after.ready(None, "saved").is_ok());
    }

    #[tokio::test]
    async fn a_snapshot_of_a_guest_that_is_too_old_is_not_carried() {
        let host = Host::new("carry-snapshot-old-guest");
        let before = host.start().await;
        let source = host.publish(&before, &named("py"));
        host.db.set_build_guest(&source, "0.1").unwrap();
        let spec = snapshot_of(Some(source));
        let (build, dir) = before.begin_snapshot("saved", &spec).unwrap();
        host.write_files(&before, &dir, &spec);
        before.finish_snapshot(&build, &spec, Ok(())).await.unwrap();
        drop(before);
        host.install("rootfs.ext4", "disk 2");
        assert!(host.start().await.ready(None, "saved").is_err());
    }

    #[tokio::test]
    async fn a_carried_build_is_not_sent_to_the_build_store_or_trimmed() {
        let host = Host::new("carry-store");
        let before = host.start().await;
        let old = host.publish(&before, &named("py"));
        drop(before);
        host.db.set_build_uploaded(&old, now_ms()).unwrap();
        host.install("rootfs.ext4", "disk 2");
        let after = host.start().await;
        let (_, ready) = after.ready(None, "py").unwrap();
        assert!(ready.store_key.is_none());
        assert!(!ready.uploaded.load(Ordering::SeqCst));
    }

    #[tokio::test]
    async fn a_carried_base_does_not_hold_up_the_start() {
        let host = Host::new("carry-base");
        let base = TemplateSpec::base(Resources::default());
        let before = host.start().await;
        let old = host.publish(&before, &base);
        assert!(before.base_build().unwrap().is_none());
        drop(before);
        host.install("rootfs.ext4", "disk 2");
        let after = host.start().await;
        assert_eq!(after.ready(None, BASE_TEMPLATE).unwrap().1.id, old);
        assert!(after.serves_base());
        let first = after.base_build().unwrap().unwrap();
        assert_ne!(first.id, old);
        assert_eq!(after.base_build().unwrap().unwrap().id, first.id);
    }

    #[tokio::test]
    async fn a_persistent_sandbox_can_start_from_a_carried_build() {
        let host = Host::new("carry-persistent");
        let spec = named("py");
        let before = host.start().await;
        let old = host.publish(&before, &spec);
        drop(before);
        host.install("rootfs.ext4", "disk 2");
        let after = host.start().await;
        assert_eq!(after.root(&old).unwrap().id, old);
        let found = after.same_root("py", &spec).await.unwrap();
        assert_eq!(found.unwrap().id, old);
    }

    #[tokio::test]
    async fn keeps_the_build_a_start_record_names_when_its_template_changes() {
        let dir = std::env::temp_dir().join(format!("spawnbox-roots-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let templates = templates(Db::memory().unwrap(), &dir).await;
        let v1 = TemplateSpec {
            name: "rb".into(),
            setup: vec!["echo v1 > /etc/tver".into()],
            ..TemplateSpec::base(Resources::default())
        };
        let first = publish_build(&templates, &v1);
        let (_, ready) = templates.ready(None, "rb").unwrap();
        persistent_sandbox(&templates, "sbx_a", &ready);
        templates.hold(&ready);
        drop(ready);

        let v2 = TemplateSpec {
            setup: vec!["echo v2 > /etc/tver".into()],
            ..v1
        };
        let second = publish_build(&templates, &v2);
        assert_eq!(templates.ready(None, "rb").unwrap().1.id, second);
        assert!(templates.dir.join(&first).join("vm.mem").exists());
        templates.prune_roots();
        assert!(templates.dir.join(&first).join("vm.mem").exists());
        assert_eq!(templates.root(&first).unwrap().id, first);
        let builds = templates.dir.clone();
        drop(templates);
        assert!(builds.join(&first).join("vm.mem").exists());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
