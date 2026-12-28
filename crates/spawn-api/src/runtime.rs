use std::collections::{BTreeMap, HashMap, HashSet};
use std::ops::Deref;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use base64::Engine;
use base64::engine::general_purpose::STANDARD as B64;
use opentelemetry::KeyValue;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use spawn_egress::{Attached, Policy};
use spawn_node::firecracker::Limits;
use spawn_node::net::NetMode;
use spawn_node::uffd::PageSource;
use spawn_node::{Backend, Vm};
use spawn_node::{Node, RestoreSteps, Restored, ResumeError, guest, new_identity};
use spawn_proto::guest::v1::{ExecEvent, ExecRequest};
use tokio::sync::watch;
use tonic::transport::Channel;
use tonic::{Code as GrpcCode, Streaming};

use crate::db::{self, Db, state};
use crate::egress::{CA_ENV, Network};
use crate::events::Origin;
use crate::fleet::TenantBytes;
use crate::hub::{ExecLog, Hub};
use crate::ids;
use crate::metering::{Meter, Rate};
use crate::metrics;
use crate::model::{ApiError, BASE_TEMPLATE, Code, CreateSandbox, Exec, Service, Timings};
use crate::ports::{self, Access, Publish};
use crate::secretbox::{SandboxEnv, SecretBox};
use crate::secrets::Secrets;
use crate::templates::{ReadyBuild, RebuildReason, Slots, Startable, Templates};
use crate::tenancy::{Quotas, Tenant, Usage};
use crate::traces::{self, Traced};
use crate::volumes::Volumes;
use crate::warm::{self, PoolView};

mod fork;
pub mod jobs;
mod pressure;
pub mod services;

pub use fork::MAX_FORK;

struct Live {
    vm: Vm,
    channel: Channel,
    index: u32,
    expires_at: i64,
    volumes: bool,
    alive: watch::Sender<()>,
}

enum VmState {
    Running(Box<Live>),
    Paused { paused_at: i64, remaining_ms: i64 },
    Changing,
}

struct Checked {
    egress: Policy,
    volumes: Vec<db::VolumeRef>,
    attached: Vec<Attached>,
    placeholders: BTreeMap<String, String>,
    service_ports: BTreeMap<u16, Published>,
    own_env: SandboxEnv,
}

fn refused(tenant: &Tenant, refused: db::Refused) -> ApiError {
    match refused {
        db::Refused::Volume(name) => ApiError::new(
            Code::Conflict,
            format!("volume {name:?} is in use by another sandbox"),
        ),
        db::Refused::Busy(name, busy) => crate::volumes::busy(&name, busy),
        db::Refused::Persistent(in_use) => tenant
            .quotas
            .admit_persistent(in_use)
            .err()
            .unwrap_or_else(|| ApiError::internal("persistent sandbox refused")),
    }
}

struct Record {
    tenant: String,
    vm: VmState,
    env: BTreeMap<String, String>,
    ports: BTreeMap<u16, Published>,
    egress: Policy,
    secrets: Vec<Attached>,
    volumes: Vec<db::VolumeRef>,
    limits: Limits,
    idle_pause_s: u64,
    retention_ms: i64,
    busy: u32,
    last_active: Instant,
    lock: Arc<tokio::sync::Mutex<()>>,
    metered_at: i64,
    disk_bytes: u64,
    moving: Option<(Instant, bool)>,
    generation: i64,
    persistent: bool,
    services: Vec<Service>,
    protected: bool,
}

struct Booted {
    restored: Restored,
    index: u32,
    env: BTreeMap<String, String>,
    secrets: Vec<Attached>,
    mounted: bool,
    services: Vec<Service>,
    protected: bool,
    seq: u64,
}

const MOVE_TIMEOUT: Duration = Duration::from_secs(15 * 60);

pub const COLD_START_CLAIM: Duration = Duration::from_secs(120);

const MIN_BOOT: Duration = Duration::from_secs(10);

fn boot_budget(spent: Duration) -> Option<Duration> {
    COLD_START_CLAIM
        .checked_sub(spent)
        .filter(|left| *left >= MIN_BOOT)
}

impl Record {
    fn is_moving(&self) -> bool {
        self.moving
            .is_some_and(|(since, _)| since.elapsed() < MOVE_TIMEOUT)
    }

    fn rate(&self) -> Rate {
        match self.vm {
            VmState::Paused { .. } => Rate {
                disk_bytes: self.disk_bytes,
                ..Rate::default()
            },
            VmState::Running(_) | VmState::Changing => Rate {
                vcpus: self.limits.vcpus,
                memory_mib: self.limits.memory_mib,
                disk_bytes: self.disk_bytes,
            },
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum PauseReason {
    Api,
    Idle,
    Migrate,
    Pressure,
    Shutdown,
}

pub struct Export {
    pub sandbox: db::Sandbox,
    pub saved: String,
    pub was_running: bool,
    pub dir: PathBuf,
    pub volumes: Vec<PathBuf>,
}

#[derive(Clone, Serialize, Deserialize)]
pub struct Published {
    pub access: Access,
    pub token: Option<(String, i64)>,
}

#[derive(Clone, Serialize, Deserialize)]
struct Saved {
    #[serde(default)]
    env: BTreeMap<String, String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    sealed: Option<String>,
    ports: BTreeMap<u16, Published>,
    secrets: Vec<(String, String)>,
    vcpus: u8,
    memory_mib: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    disk_read_mbps: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    disk_write_mbps: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    disk_read_iops: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    disk_write_iops: Option<u32>,
    remaining_ms: i64,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    services: Vec<Service>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    protected: Option<bool>,
}

struct Inner {
    records: HashMap<String, Record>,
    starting: HashMap<String, Starting>,
    pausing: HashMap<String, (String, u64)>,
    waking: HashMap<String, Arc<tokio::sync::Mutex<()>>>,
    job_watchers: HashMap<String, jobs::Watcher>,
    snapshots_elsewhere: TenantBytes,
}

impl Inner {
    fn usage(&self, tenant: &str) -> Usage {
        let mut usage = Usage::default();
        let running = self.records.values().filter(|r| {
            r.tenant == tenant && matches!(r.vm, VmState::Running(_) | VmState::Changing)
        });
        let starting = self.starting.values().filter(|s| s.tenant == tenant);
        for limits in running
            .map(|r| &r.limits)
            .chain(starting.map(|s| &s.limits))
        {
            usage.add(u64::from(limits.vcpus), u64::from(limits.memory_mib));
        }
        usage
    }

    fn reserved_mib(&self, overhead_mib: u64) -> u64 {
        let running = self
            .records
            .values()
            .filter(|r| matches!(r.vm, VmState::Running(_) | VmState::Changing))
            .map(|r| u64::from(r.limits.memory_mib) + overhead_mib);
        let starting = self
            .starting
            .values()
            .filter(|s| s.here)
            .map(|s| u64::from(s.limits.memory_mib) + overhead_mib);
        running.chain(starting).sum()
    }

    fn snapshots_here(&self) -> TenantBytes {
        let paused = self
            .records
            .values()
            .filter(|r| matches!(r.vm, VmState::Paused { .. }))
            .map(|r| (&r.tenant, r.disk_bytes));
        let pausing = self.pausing.values().map(|(t, bytes)| (t, *bytes));
        let mut held = TenantBytes::new();
        for (tenant, bytes) in paused.chain(pausing) {
            *held.entry(tenant.clone()).or_default() += bytes;
        }
        held
    }

    fn snapshot_bytes(&self, tenant: &str) -> u64 {
        let of = |held: &TenantBytes| held.get(tenant).copied().unwrap_or_default();
        of(&self.snapshots_here()) + of(&self.snapshots_elsewhere)
    }
}

struct Starting {
    tenant: String,
    limits: Limits,
    here: bool,
}

struct Admission {
    inner: Arc<Mutex<Inner>>,
    id: String,
}

impl Drop for Admission {
    fn drop(&mut self) {
        lock(&self.inner).starting.remove(&self.id);
    }
}

pub struct Reservation(#[expect(dead_code, reason = "held for its drop")] Admission);

pub struct Busy {
    inner: Arc<Mutex<Inner>>,
    id: String,
    generation: i64,
}

impl Busy {
    pub fn generation(&self) -> i64 {
        self.generation
    }
}

impl Drop for Busy {
    fn drop(&mut self) {
        let mut inner = lock(&self.inner);
        if let Some(record) = inner.records.get_mut(&self.id)
            && record.generation == self.generation
        {
            record.busy = record.busy.saturating_sub(1);
            record.last_active = Instant::now();
        }
    }
}

struct Pausing {
    inner: Arc<Mutex<Inner>>,
    id: String,
}

impl Drop for Pausing {
    fn drop(&mut self) {
        lock(&self.inner).pausing.remove(&self.id);
    }
}

pub struct Opened {
    pub tenant: String,
    pub channel: Channel,
    pub gone: watch::Receiver<()>,
    pub env: BTreeMap<String, String>,
    pub busy: Busy,
}

pub struct WarmVm {
    id: String,
    vm: Vm,
    channel: Channel,
    index: u32,
}

type Warm = warm::Warm<NetMode, WarmVm, ReadyBuild>;
type WarmKey = warm::Key<NetMode>;

fn net_name(mode: &NetMode) -> &'static str {
    match mode {
        NetMode::Open => "open",
        NetMode::Restricted => "restricted",
        NetMode::Closed => "closed",
    }
}

pub struct Settings {
    pub max_timeout_s: u64,
    pub idle_pause_s: u64,
    pub paused_retention_s: u64,
    pub paused_dir: PathBuf,
    pub warm_memory_mib: u64,
    pub warm_min: usize,
    pub warm_reserve: usize,
    pub memory_limit_mib: u64,
    pub memory_overhead_mib: u64,
    pub memory_pressure_pct: u8,
    pub shutdown_pause_s: u64,
    pub cold_starts: bool,
}

#[derive(Clone)]
pub struct Sandboxes(Arc<Shared>);

pub struct Shared {
    node: Arc<Node>,
    db: Db,
    templates: Arc<Templates>,
    slots: Arc<Slots>,
    network: Arc<Network>,
    secrets: Arc<Secrets>,
    volumes: Arc<Volumes>,
    pub hub: Arc<Hub>,
    meter: Arc<Meter>,
    settings: Settings,
    inner: Arc<Mutex<Inner>>,
    warm: Warm,
    pressure: pressure::State,
    closing: AtomicBool,
    fenced: AtomicBool,
    pub report_now: tokio::sync::Notify,
}

impl Deref for Sandboxes {
    type Target = Shared;

    fn deref(&self) -> &Shared {
        &self.0
    }
}

fn lock(inner: &Mutex<Inner>) -> MutexGuard<'_, Inner> {
    inner.lock().unwrap_or_else(|e| e.into_inner())
}

pub struct Parts {
    pub node: Arc<Node>,
    pub db: Db,
    pub templates: Arc<Templates>,
    pub slots: Arc<Slots>,
    pub network: Arc<Network>,
    pub secrets: Arc<Secrets>,
    pub volumes: Arc<Volumes>,
    pub hub: Arc<Hub>,
    pub meter: Arc<Meter>,
}

impl Sandboxes {
    pub fn new(parts: Parts, settings: Settings) -> Self {
        let Parts {
            node,
            db,
            templates,
            slots,
            network,
            secrets,
            volumes,
            hub,
            meter,
        } = parts;
        Self(Arc::new(Shared {
            node,
            db,
            templates,
            slots,
            network,
            secrets,
            volumes,
            hub,
            meter,
            warm: Warm::new(settings.warm_memory_mib),
            pressure: pressure::State::default(),
            settings,
            inner: Arc::new(Mutex::new(Inner {
                records: HashMap::new(),
                starting: HashMap::new(),
                pausing: HashMap::new(),
                waking: HashMap::new(),
                job_watchers: HashMap::new(),
                snapshots_elsewhere: TenantBytes::new(),
            })),
            closing: AtomicBool::new(false),
            fenced: AtomicBool::new(false),
            report_now: tokio::sync::Notify::new(),
        }))
    }

    fn inner(&self) -> MutexGuard<'_, Inner> {
        lock(&self.inner)
    }

    pub fn event(&self, kind: &'static str, origin: &Origin, tenant: &str, id: &str, attrs: Value) {
        self.hub.record(kind, origin, Some(tenant), Some(id), attrs);
    }

    fn settle(&self, id: &str, record: &mut Record, now: i64) {
        self.meter
            .charge(&record.tenant, id, record.metered_at, now, record.rate());
        record.metered_at = record.metered_at.max(now);
    }

    pub fn flush_usage(&self) -> crate::db::Result<()> {
        {
            let now = now_ms();
            let mut inner = self.inner();
            for (id, record) in &mut inner.records {
                self.settle(id, record, now);
            }
        }
        self.meter.flush()
    }

    pub fn meter(&self) {
        let targets: Vec<(String, Option<PathBuf>, bool)> = self
            .inner()
            .records
            .iter()
            .filter_map(|(id, record)| match &record.vm {
                VmState::Running(live) => Some((id.clone(), live.vm.disk(), true)),
                VmState::Paused { .. } => Some((id.clone(), Some(self.paused_dir(id)), false)),
                VmState::Changing => None,
            })
            .collect();
        let measured: Vec<(String, u64, bool)> = targets
            .into_iter()
            .map(|(id, path, running)| (id, path.as_deref().map_or(0, stored_bytes), running))
            .collect();
        {
            let mut inner = self.inner();
            for (id, bytes, running) in measured {
                if let Some(record) = inner.records.get_mut(&id) {
                    let still = match record.vm {
                        VmState::Running(_) => running,
                        VmState::Paused { .. } => !running,
                        VmState::Changing => false,
                    };
                    if still {
                        record.disk_bytes = bytes;
                    }
                }
            }
        }
        if let Err(error) = self.flush_usage() {
            eprintln!("usage: write: {error}");
        }
        self.block_over_egress();
    }

    pub fn block_over_egress(&self) {
        let tenants = match self.db.list_tenants() {
            Ok(tenants) => tenants,
            Err(error) => {
                eprintln!("usage: read tenants: {error}");
                return;
            }
        };
        let now = now_ms();
        let blocked = tenants
            .into_iter()
            .filter(|tenant| {
                tenant.quotas.monthly_egress_bytes.is_some_and(|limit| {
                    self.meter
                        .month_egress(&tenant.id, now)
                        .is_ok_and(|used| used >= limit)
                })
            })
            .map(|tenant| tenant.id)
            .collect();
        self.network.proxy.block_tenants(blocked);
    }

    pub fn month_egress(&self, tenant: &str) -> crate::db::Result<u64> {
        self.meter.month_egress(tenant, now_ms())
    }

    pub fn snapshot_bytes(&self, tenant: &str) -> u64 {
        self.inner().snapshot_bytes(tenant)
    }

    pub fn snapshots_here(&self) -> TenantBytes {
        self.inner().snapshots_here()
    }

    pub fn set_snapshots_elsewhere(&self, bytes: TenantBytes) {
        self.inner().snapshots_elsewhere = bytes;
    }

    fn paused_dir(&self, id: &str) -> PathBuf {
        self.settings.paused_dir.join(id)
    }

    pub fn staging_dir(&self) -> anyhow::Result<PathBuf> {
        let name = format!(".incoming-{}", ids::base32(&ids::random::<10>()?));
        Ok(self.settings.paused_dir.join(name))
    }

    fn release(&self, index: u32) {
        self.network.unregister(index);
        self.slots.release(index);
    }

    async fn take_slot(&self, keep: Option<&WarmKey>) -> Result<u32, ApiError> {
        if let Some(index) = self.slots.try_take() {
            return Ok(index);
        }
        if let Some(vm) = self.warm.evict(keep) {
            self.stop_warm(vm).await;
        }
        self.slots.try_take().ok_or_else(Self::no_slot)
    }

    async fn stop_warm(&self, warm: WarmVm) {
        let WarmVm {
            vm, channel, index, ..
        } = warm;
        drop(channel);
        vm.stop().await;
        self.release(index);
    }

    async fn wake(&self, warm: WarmVm) -> anyhow::Result<Restored> {
        let WarmVm { vm, channel, .. } = warm;
        let started = Instant::now();
        if let Err(error) = vm.thaw().await {
            drop(channel);
            vm.stop().await;
            return Err(error);
        }
        let hello = round(started.elapsed().as_secs_f64() * 1000.0);
        Ok(Restored {
            vm,
            channel,
            started,
            steps: RestoreSteps {
                hello,
                ..RestoreSteps::default()
            },
        })
    }

    pub fn refill_warm(&self) {
        if !self.warm.enabled() || self.closing.load(Ordering::SeqCst) {
            return;
        }
        let mut wants = Vec::new();
        if self.settings.warm_min > 0
            && let Ok((_, base)) = self.templates.ready(None, BASE_TEMPLATE)
        {
            let key = WarmKey {
                build: base.id.clone(),
                kind: self.network.mode(&[Policy::allow_all()]),
            };
            let memory = u64::from(base.build.limits.memory_mib);
            wants.push(crate::warm::Want {
                key,
                template: BASE_TEMPLATE.to_owned(),
                source: base,
                memory_mib: memory,
                min: self.settings.warm_min,
            });
        }
        for (template, build, min) in self.templates.min_warm() {
            let tenant_policy = match crate::tenancy::split(&template).0 {
                Some(tenant) => self
                    .db
                    .get_tenant(tenant)
                    .ok()
                    .flatten()
                    .and_then(|t| t.egress),
                None => None,
            };
            let policies: Vec<Policy> = tenant_policy
                .into_iter()
                .chain([Policy::allow_all()])
                .collect();
            let key = WarmKey {
                build: build.id.clone(),
                kind: self.network.mode(&policies),
            };
            let memory = u64::from(build.build.limits.memory_mib);
            wants.push(crate::warm::Want {
                key,
                template,
                source: build,
                memory_mib: memory,
                min,
            });
        }
        self.warm.set_minimums(&wants);
        let free = self
            .slots
            .free_count()
            .saturating_sub(self.settings.warm_reserve);
        let plan = self.warm.plan(free, Instant::now());
        for vm in plan.stop {
            let this = self.clone();
            tokio::spawn(async move { this.stop_warm(vm).await });
        }
        for (key, build) in plan.fill {
            let this = self.clone();
            tokio::spawn(async move {
                let made = this.make_warm(&key, &build).await;
                drop(build);
                let made = match made {
                    Ok(vm) => vm,
                    Err(error) => {
                        eprintln!("warm pool {}: {error:#}", key.build);
                        None
                    }
                };
                if let Some(vm) = this.warm.filled(&key, made) {
                    this.stop_warm(vm).await;
                }
            });
        }
    }

    async fn make_warm(
        &self,
        key: &WarmKey,
        build: &Arc<ReadyBuild>,
    ) -> anyhow::Result<Option<WarmVm>> {
        self.templates
            .ensure_local(build)
            .await
            .map_err(|e| anyhow::anyhow!("{}", e.message))?;
        let Some(index) = self.slots.try_take() else {
            return Ok(None);
        };
        let id = ids::new_id("sbx")?;
        let name = ids::host_name(&id);
        let restored = match self
            .node
            .restore(&build.build, &name, index, key.kind, &[])
            .await
        {
            Ok(restored) => restored,
            Err(error) => {
                self.node.remove_failed(&name, index).await;
                self.release(index);
                return Err(error);
            }
        };
        let warm = WarmVm {
            id,
            vm: restored.vm,
            channel: restored.channel,
            index,
        };
        if let Err(error) = warm.vm.freeze().await {
            self.stop_warm(warm).await;
            return Err(error);
        }
        Ok(Some(warm))
    }

    pub fn warm_pools(&self) -> (u64, u64, Vec<PoolView>) {
        let (used, pools) = self.warm.view(net_name);
        (used, self.warm.budget_mib(), pools)
    }

    fn no_slot() -> ApiError {
        ApiError::new(
            Code::NoCapacity,
            "the sandbox limit on this host is reached",
        )
    }

    fn no_memory() -> ApiError {
        ApiError::new(
            Code::NoCapacity,
            "the memory of this host is reserved by other sandboxes",
        )
    }

    fn shutting_down() -> ApiError {
        ApiError::new(Code::NoCapacity, "server is shutting down")
    }

    fn check_fenced(&self) -> Result<(), ApiError> {
        if self.fenced.load(Ordering::SeqCst) {
            return Err(ApiError::new(
                Code::NodeUnreachable,
                "this host cannot reach the primary; try again later",
            ));
        }
        Ok(())
    }

    fn admit(
        &self,
        tenant: &str,
        quotas: &Quotas,
        id: &str,
        limits: Limits,
        here: bool,
    ) -> Result<Admission, ApiError> {
        let mut inner = self.inner();
        let mut usage = inner.usage(tenant);
        usage.merge(self.db.mirror_usage(tenant)?);
        quotas.admit(usage, u64::from(limits.vcpus), u64::from(limits.memory_mib))?;
        if here && self.under_pressure() {
            return Err(Self::pressure_error());
        }
        let overhead = self.settings.memory_overhead_mib;
        if here
            && inner.reserved_mib(overhead) + u64::from(limits.memory_mib) + overhead
                > self.settings.memory_limit_mib
        {
            return Err(Self::no_memory());
        }
        let starting = Starting {
            tenant: tenant.to_owned(),
            limits,
            here,
        };
        inner.starting.insert(id.to_owned(), starting);
        Ok(Admission {
            inner: Arc::clone(&self.inner),
            id: id.to_owned(),
        })
    }

    pub fn reserve(
        &self,
        tenant: &str,
        quotas: &Quotas,
        vcpus: u8,
        memory_mib: u32,
    ) -> Result<Reservation, ApiError> {
        let id = ids::new_id("res").map_err(ApiError::internal)?;
        let limits = Limits {
            vcpus,
            memory_mib,
            disk_io: Default::default(),
        };
        Ok(Reservation(self.admit(tenant, quotas, &id, limits, false)?))
    }

    pub fn free_slots(&self) -> usize {
        let warm: usize = self.warm_pools().2.iter().map(|p| p.ready).sum();
        self.slots.free_count().saturating_add(warm)
    }

    pub fn memory_reserved(&self) -> (u64, u64) {
        (
            self.inner().reserved_mib(self.settings.memory_overhead_mib),
            self.settings.memory_limit_mib,
        )
    }

    pub fn total_slots(&self) -> usize {
        self.slots.total() as usize
    }

    pub fn network_mode(&self, tenant: &Tenant, egress: Option<&Policy>) -> &'static str {
        let policies: Vec<Policy> = tenant
            .egress
            .iter()
            .cloned()
            .chain([egress.cloned().unwrap_or_else(Policy::allow_all)])
            .collect();
        net_name(&self.network.mode(&policies))
    }

    pub fn usage(&self, tenant: &str) -> Usage {
        let mut usage = self.inner().usage(tenant);
        if let Ok(mirrors) = self.db.mirror_usage(tenant) {
            usage.merge(mirrors);
        }
        usage
    }

    fn stored(&self, id: &str, tenant: &str, saved: Saved) -> Result<String, ApiError> {
        seal_saved(self.secrets.sbox(), tenant, id, saved)
    }

    fn retention_ms(&self, quotas: &Quotas) -> i64 {
        let seconds = quotas.paused_retention_s(self.settings.paused_retention_s);
        i64::try_from(seconds.saturating_mul(1000)).unwrap_or(i64::MAX)
    }

    pub async fn create(
        &self,
        tenant: Tenant,
        req: CreateSandbox,
        origin: &Origin,
    ) -> Result<(db::Sandbox, Timings), ApiError> {
        let mut origin = origin.clone();
        let span = traces::start(
            "sandbox.create",
            &mut origin,
            vec![
                KeyValue::new("spawnbox.tenant", tenant.id.clone()),
                KeyValue::new(
                    "spawnbox.template",
                    req.template.clone().unwrap_or_else(|| BASE_TEMPLATE.into()),
                ),
                KeyValue::new("spawnbox.backend", self.volumes.backend().name()),
            ],
        );
        let created = self.create_traced(tenant, req, &origin, &span).await;
        match &created {
            Ok((sandbox, _)) => span.attr(KeyValue::new("spawnbox.sandbox", sandbox.id.clone())),
            Err(error) => span.fail(error.message.clone()),
        }
        created
    }

    async fn create_traced(
        &self,
        tenant: Tenant,
        mut req: CreateSandbox,
        origin: &Origin,
        span: &Traced,
    ) -> Result<(db::Sandbox, Timings), ApiError> {
        let timeout_s = req.check(tenant.quotas.max_timeout_s(self.settings.max_timeout_s))?;
        if self.closing.load(Ordering::SeqCst) {
            return Err(Self::shutting_down());
        }
        let idle_pause_s = req.idle_pause_s.unwrap_or(self.settings.idle_pause_s);
        let persistent = req.persistent;
        let Checked {
            egress,
            volumes,
            attached,
            placeholders,
            service_ports,
            own_env,
        } = self.check_create(&tenant, &mut req)?;
        let protected = own_env.is_protected();
        let template = req.template.as_deref().unwrap_or(BASE_TEMPLATE);
        let (_, ready) = self.templates.ready(Some(&tenant.id), template)?;
        let asked = Instant::now();
        let (fetched, lazy) = match self.templates.ensure_startable(&ready).await? {
            Startable::Local { fetched } => (fetched, None),
            Startable::Lazy(lazy) => (true, Some(lazy)),
        };
        if fetched {
            span.step("fetch_build", asked, Instant::now());
        }
        span.attr(KeyValue::new("spawnbox.build", ready.id.clone()));
        tenant
            .quotas
            .admit_egress(self.meter.month_egress(&tenant.id, now_ms())?)?;
        let policies: Vec<Policy> = tenant
            .egress
            .iter()
            .cloned()
            .chain([egress.clone()])
            .collect();
        let mode = self.network.mode(&policies);
        let (send, receive) = self.network.rates(&policies);
        let key = WarmKey {
            build: ready.id.clone(),
            kind: mode,
        };
        let mut limits = ready.build.limits;
        if let Some(vcpus) = req.vcpus {
            limits.vcpus =
                u8::try_from(vcpus).map_err(|_| ApiError::invalid("vcpus out of range"))?;
        }
        if let Some(memory_mib) = req.memory_mib {
            limits.memory_mib = memory_mib;
        }
        let custom_limits = limits.vcpus != ready.build.limits.vcpus
            || limits.memory_mib != ready.build.limits.memory_mib;
        if custom_limits && self.volumes.backend() == Backend::Firecracker {
            return Err(ApiError::invalid(
                "vcpus and memory_mib overrides are not supported on Firecracker; set resources on the template",
            ));
        }
        let memory = u64::from(limits.memory_mib);
        let begin = Instant::now();
        let prepared = self.volumes.prepare(&volumes).await?;
        if !prepared.is_empty() {
            span.step("volumes", begin, Instant::now());
        }
        let claiming = Instant::now();
        let warm = if !custom_limits
            && (prepared.is_empty() || self.volumes.backend() == Backend::Firecracker)
        {
            self.warm
                .claim(&key, template, &ready, memory, Instant::now())
        } else {
            None
        };
        let pool = if warm.is_some() {
            "spawnbox_warm_pool_hits_total"
        } else {
            "spawnbox_warm_pool_misses_total"
        };
        metrics::inc(pool, vec![("build", ready.id.clone())]);
        let id = match &warm {
            Some(warm) => warm.id.clone(),
            None => ids::new_id("sbx").map_err(ApiError::internal)?,
        };
        let admitted = self.admit(&tenant.id, &tenant.quotas, &id, limits, true);
        let (_admission, index) = match (admitted, warm.as_ref().map(|w| w.index)) {
            (Ok(admission), Some(index)) => (admission, index),
            (Ok(admission), None) => (admission, self.take_slot(Some(&key)).await?),
            (Err(error), _) => {
                if let Some(vm) = warm.and_then(|vm| self.warm.put_back(&key, vm)) {
                    self.stop_warm(vm).await;
                }
                return Err(error);
            }
        };
        let now = now_ms();
        let mut sandbox = db::Sandbox {
            id,
            tenant: tenant.id.clone(),
            state: state::STARTING.into(),
            template: template.into(),
            build: Some(ready.id.clone()),
            labels: req.labels,
            secrets: req.secrets,
            egress: egress.clone(),
            created_at: now,
            expires_at: if persistent {
                i64::MAX
            } else {
                now.saturating_add(i64::try_from(timeout_s * 1000).unwrap_or(i64::MAX))
            },
            idle_pause_s,
            paused_at: None,
            node: None,
            vcpus: u32::from(limits.vcpus),
            memory_mib: limits.memory_mib,
            volumes,
            persistent,
            generation: 1,
            cold_starts: 0,
            last_cold_start_at: None,
            first_start: false,
        };
        let inserted = if persistent {
            serde_json::to_string(&ready.spec)
                .map_err(ApiError::internal)
                .and_then(|spec| {
                    self.start_record(&sandbox, &ready.id, spec, &own_env, &service_ports)
                })
                .and_then(|start| {
                    let key = req.create_key.as_deref();
                    self.insert_persistent(&tenant, &mut sandbox, &start, key)
                })
                .inspect(|()| self.templates.hold(&ready))
        } else {
            match self
                .db
                .insert_sandbox_resolving(&mut sandbox, req.create_key.as_deref())
            {
                Ok(Ok(())) => Ok(()),
                Ok(Err(why)) => Err(refused(&tenant, why)),
                Err(error) => Err(error.into()),
            }
        };
        if let Err(error) = inserted {
            match warm {
                Some(vm) => {
                    if let Some(vm) = self.warm.put_back(&key, vm) {
                        self.stop_warm(vm).await;
                    }
                }
                None => self.release(index),
            }
            return Err(error);
        }
        let mounts = self.volumes.attachments(&sandbox.volumes);
        let attaches: Vec<_> = mounts.iter().map(|(attach, _)| attach.clone()).collect();
        span.step_with(
            "claim",
            claiming,
            Instant::now(),
            vec![KeyValue::new("spawnbox.warm", warm.is_some())],
        );

        let name = ids::host_name(&sandbox.id);
        let from_pool = warm.is_some();
        if from_pool {
            self.refill_warm();
        }
        self.network.register(
            index,
            &sandbox.id,
            Some(&tenant.id),
            policies,
            attached.clone(),
        );
        let mut env: BTreeMap<String, String> = CA_ENV
            .iter()
            .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
            .collect();
        env.extend(ready.spec.env.clone());
        env.extend(req.env);
        env.extend(placeholders);
        let restoring = Instant::now();
        let mut build = ready.build.clone();
        build.limits = limits;
        let started = async {
            let cold = async {
                match &lazy {
                    Some(lazy) => {
                        let pages: Arc<dyn PageSource> = lazy.clone();
                        self.node
                            .restore_lazy(&build, &name, index, mode, &attaches, pages)
                            .await
                    }
                    None => {
                        self.node
                            .restore(&build, &name, index, mode, &attaches)
                            .await
                    }
                }
            };
            let (restored, warmed) = match warm {
                Some(vm) => match self.wake(vm).await {
                    Ok(restored) => {
                        if let Err(error) = restored.vm.attach(&attaches).await {
                            restored.vm.stop().await;
                            return Err(error);
                        }
                        (restored, true)
                    }
                    Err(error) => {
                        eprintln!(
                            "create {}: warm VM failed ({error:#}); restoring",
                            sandbox.id
                        );
                        (cold.await?, false)
                    }
                },
                None => (cold.await?, false),
            };
            let apply_start = restored.started.elapsed();
            let fixups = async {
                restored.vm.set_rates(send, receive).await?;
                guest::apply(&restored.channel, new_identity(&name)?).await?;
                guest::mount(&restored.channel, &mounts).await?;
                if req.services.is_empty() {
                    return anyhow::Ok(None);
                }
                Ok(Some(
                    services::start(&restored.channel, &env, &req.services).await?,
                ))
            };
            let seq = match fixups.await {
                Ok(seq) => seq,
                Err(error) => {
                    restored.vm.stop().await;
                    return Err(error);
                }
            };
            anyhow::Ok((restored, apply_start, warmed, seq))
        }
        .await;
        let (restored, apply_start, from_pool, seq) = match started {
            Ok(ok) => ok,
            Err(error) => {
                eprintln!("create {}: {error:#}", sandbox.id);
                self.node.remove_failed(&name, index).await;
                self.release(index);
                self.db.set_state(&sandbox.id, 1, state::FAILED, now_ms())?;
                self.event(
                    "sandbox.lost",
                    origin,
                    &tenant.id,
                    &sandbox.id,
                    json!({ "reason": "failed to start" }),
                );
                if services::unsupported(&error) {
                    return Err(services::unsupported_error());
                }
                return Err(ApiError::internal(format!(
                    "sandbox {} failed to start; see the server log",
                    sandbox.id
                )));
            }
        };
        let Restored {
            mut vm,
            channel,
            started,
            steps,
        } = restored;
        let lost = vm.take_lost();
        let applying = started + apply_start;
        span.step("restore", restoring, applying);
        span.step("fixups", applying, Instant::now());
        drop(ready);
        let ms = |d: Duration| round(d.as_secs_f64() * 1000.0);
        let timings = Timings {
            prepare: round(steps.prepare),
            restore: round(steps.hello),
            fixups: ms(started.elapsed() - apply_start),
            total: ms(begin.elapsed()),
            warm: from_pool,
        };
        let backend = self.volumes.backend().name();
        let path = match (from_pool, fetched, lazy.is_some()) {
            (true, _, _) => "warm",
            (false, _, true) => "lazy",
            (false, true, false) => "cold",
            (false, false, false) => "cached",
        };
        span.attr(KeyValue::new("spawnbox.path", path));
        metrics::observe(
            "spawnbox_create_seconds",
            vec![("path", path.into()), ("backend", backend.into())],
            asked.elapsed().as_secs_f64(),
        );
        for (step, ms) in [
            ("prepare", timings.prepare),
            ("restore", timings.restore),
            ("fixups", timings.fixups),
        ] {
            metrics::observe(
                "spawnbox_create_step_seconds",
                vec![("step", step.into()), ("backend", backend.into())],
                ms / 1000.0,
            );
        }

        let live = Live {
            vm,
            channel,
            index,
            expires_at: sandbox.expires_at,
            volumes: !mounts.is_empty(),
            alive: watch::Sender::default(),
        };
        if self.closing.load(Ordering::SeqCst) {
            self.stop(&sandbox.id, 1, live, state::DELETED).await;
            return Err(Self::shutting_down());
        }
        let created = json!({
            "template": sandbox.template,
            "build": sandbox.build,
            "vcpus": limits.vcpus,
            "memory_mib": limits.memory_mib,
            "timeout_s": (!persistent).then_some(timeout_s),
            "persistent": persistent,
            "idle_pause_s": idle_pause_s,
            "secrets": sandbox.secrets,
            "labels": sandbox.labels,
            "timings_ms": timings,
            "warm": from_pool,
            "services": req.services.iter().map(|s| &s.name).collect::<Vec<_>>(),
        });
        let tenant_id = tenant.id.clone();
        let disk_bytes = disk_bytes(&live.vm);
        self.inner().records.insert(
            sandbox.id.clone(),
            Record {
                tenant: tenant.id,
                vm: VmState::Running(Box::new(live)),
                env,
                ports: service_ports,
                egress,
                secrets: attached,
                volumes: sandbox.volumes.clone(),
                limits,
                idle_pause_s,
                retention_ms: self.retention_ms(&tenant.quotas),
                busy: 0,
                last_active: Instant::now(),
                lock: Arc::default(),
                metered_at: now_ms(),
                disk_bytes,
                moving: None,
                generation: 1,
                persistent,
                services: req.services,
                protected,
            },
        );
        let started = match self.db.start_running(&sandbox.id, 1) {
            Ok(true) => Ok(()),
            Ok(false) => Err(ApiError::new(
                Code::Conflict,
                "sandbox was deleted while it started",
            )),
            Err(error) => Err(error.into()),
        };
        if let Err(error) = started {
            let record = self.inner().records.remove(&sandbox.id);
            if let Some(Record {
                vm: VmState::Running(live),
                ..
            }) = record
            {
                let end = if error.code == Code::Conflict {
                    state::DELETED
                } else {
                    state::FAILED
                };
                self.stop(&sandbox.id, 1, *live, end).await;
            }
            return Err(error);
        }
        sandbox.state = state::RUNNING.into();
        self.event("sandbox.created", origin, &tenant_id, &sandbox.id, created);
        if let Some(seq) = seq {
            self.watch_services(&sandbox.id, 1, Some(seq));
        }
        if let Some(lost) = lost {
            let (this, id, origin) = (self.clone(), sandbox.id.clone(), origin.clone());
            tokio::spawn(async move {
                if let Ok(why) = lost.await {
                    let reason = "memory pages could not be fetched";
                    this.lose(&id, 1, &origin, &why, reason).await;
                }
            });
        }
        Ok((sandbox, timings))
    }

    fn check_create(&self, tenant: &Tenant, req: &mut CreateSandbox) -> Result<Checked, ApiError> {
        let egress = req.egress.take().unwrap_or_else(Policy::allow_all);
        let volumes = self.volumes.resolve(&tenant.id, &req.volumes)?;
        let mut attached = Vec::new();
        let mut placeholders = BTreeMap::new();
        for (key, spec) in self.secrets.specs(Some(&tenant.id), &req.secrets)? {
            let placeholder = ids::placeholder().map_err(ApiError::internal)?;
            if let Some(var) = &spec.env {
                if req.env.contains_key(var) || placeholders.contains_key(var) {
                    return Err(ApiError::invalid(format!(
                        "{var} is set by both env and secret {:?}",
                        spec.name
                    )));
                }
                placeholders.insert(var.clone(), placeholder.clone());
            }
            attached.push(Attached {
                name: key,
                placeholder,
            });
        }
        services::check_env(&req.services, &placeholders)?;
        let service_ports = services::ports(&req.services)?;
        let own_env = SandboxEnv {
            env: req.env.clone(),
            services: req.services.clone(),
        };
        Ok(Checked {
            egress,
            volumes,
            attached,
            placeholders,
            service_ports,
            own_env,
        })
    }

    fn insert_persistent(
        &self,
        tenant: &Tenant,
        sandbox: &mut db::Sandbox,
        start: &db::StartRecord,
        create_key: Option<&str>,
    ) -> Result<(), ApiError> {
        let limit = tenant.quotas.persistent_sandboxes;
        self.db
            .insert_persistent_resolving(sandbox, start, limit, create_key)?
            .map_err(|r| refused(tenant, r))
    }

    pub fn admit_first_start(
        &self,
        tenant: &Tenant,
        mut req: CreateSandbox,
        spec: String,
        build: &str,
        limits: Limits,
    ) -> Result<(db::Sandbox, db::StartRecord), ApiError> {
        req.check(tenant.quotas.max_timeout_s(self.settings.max_timeout_s))?;
        if !req.persistent {
            return Err(ApiError::internal("only persistent sandboxes start later"));
        }
        let Checked {
            egress,
            volumes,
            service_ports,
            own_env,
            ..
        } = self.check_create(tenant, &mut req)?;
        tenant
            .quotas
            .admit_egress(self.meter.month_egress(&tenant.id, now_ms())?)?;
        let mut sandbox = db::Sandbox {
            id: ids::new_id("sbx").map_err(ApiError::internal)?,
            tenant: tenant.id.clone(),
            state: state::COLD.into(),
            template: req.template.unwrap_or_else(|| BASE_TEMPLATE.into()),
            build: None,
            labels: req.labels,
            secrets: req.secrets,
            egress,
            created_at: now_ms(),
            expires_at: i64::MAX,
            idle_pause_s: req.idle_pause_s.unwrap_or(self.settings.idle_pause_s),
            paused_at: None,
            node: None,
            vcpus: u32::from(limits.vcpus),
            memory_mib: limits.memory_mib,
            volumes,
            persistent: true,
            generation: 0,
            cold_starts: 0,
            last_cold_start_at: None,
            first_start: true,
        };
        let mut start = self.start_record(&sandbox, build, spec, &own_env, &service_ports)?;
        self.insert_persistent(tenant, &mut sandbox, &start, req.create_key.as_deref())?;
        start.volumes = sandbox.volumes.clone();
        Ok((sandbox, start))
    }

    fn start_record(
        &self,
        sandbox: &db::Sandbox,
        build: &str,
        spec: String,
        env: &SandboxEnv,
        ports: &BTreeMap<u16, Published>,
    ) -> Result<db::StartRecord, ApiError> {
        let sealed = self
            .secrets
            .sbox()
            .seal_sandbox_env(&sandbox.tenant, &sandbox.id, env)
            .map_err(ApiError::internal)?;
        Ok(db::StartRecord {
            sandbox: sandbox.id.clone(),
            tenant: sandbox.tenant.clone(),
            template: sandbox.template.clone(),
            build: build.to_owned(),
            spec,
            vcpus: sandbox.vcpus,
            memory_mib: sandbox.memory_mib,
            egress: sandbox.egress.clone(),
            secrets: sandbox.secrets.clone(),
            volumes: sandbox.volumes.clone(),
            ports: to_json(ports),
            idle_pause_s: sandbox.idle_pause_s,
            env: sealed,
            created_at: sandbox.created_at,
            updated_at: sandbox.created_at,
        })
    }

    pub fn reap_exited(&self) {
        if self.closing.load(Ordering::SeqCst) {
            return;
        }
        let exited: Vec<(String, i64, String)> = self
            .inner()
            .records
            .iter_mut()
            .filter_map(|(id, record)| match &mut record.vm {
                VmState::Running(live) => live
                    .vm
                    .exited()
                    .map(|why| (id.clone(), record.generation, why)),
                _ => None,
            })
            .collect();
        for (id, generation, why) in exited {
            let this = self.clone();
            tokio::spawn(async move {
                this.lose(&id, generation, &Origin::system(), &why, "the VM exited")
                    .await;
            });
        }
    }

    async fn lose(&self, id: &str, generation: i64, origin: &Origin, why: &str, reason: &str) {
        eprintln!("{id}: {why}; it was stopped");
        for _ in 0..600 {
            let taken = {
                let mut inner = self.inner();
                let running = match inner.records.get(id) {
                    Some(record) if record.generation == generation => {
                        matches!(record.vm, VmState::Running(_))
                    }
                    _ => return,
                };
                if running {
                    inner.records.remove(id)
                } else {
                    None
                }
            };
            if let Some(mut record) = taken {
                self.settle(id, &mut record, now_ms());
                let VmState::Running(live) = record.vm else {
                    return;
                };
                if record.persistent {
                    self.stop(id, generation, *live, state::COLD).await;
                    let code = if reason == "the VM exited" {
                        "vm_exited"
                    } else {
                        "pages_lost"
                    };
                    self.cold_event(origin, &record.tenant, id, code);
                    return;
                }
                self.stop(id, generation, *live, state::FAILED).await;
                self.event(
                    "sandbox.lost",
                    origin,
                    &record.tenant,
                    id,
                    json!({ "reason": reason }),
                );
                return;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    }

    pub fn get(&self, id: &str) -> Result<db::Sandbox, ApiError> {
        if !ids::is_valid_id("sbx", id) {
            return Err(ApiError::not_found());
        }
        self.db.get_sandbox(id)?.ok_or_else(ApiError::not_found)
    }

    pub fn list(
        &self,
        tenant: Option<&str>,
        state: Option<&str>,
        labels: &[(String, String)],
        limit: u32,
        after: i64,
    ) -> Result<(Vec<db::Sandbox>, Option<i64>), ApiError> {
        Ok(self
            .db
            .list_sandboxes(tenant, state, labels, limit, after)?)
    }

    fn record_lock(&self, id: &str) -> Option<Arc<tokio::sync::Mutex<()>>> {
        self.inner().records.get(id).map(|r| Arc::clone(&r.lock))
    }

    fn not_running(&self, id: &str) -> ApiError {
        match self.get(id) {
            Ok(sandbox) => ApiError::new(
                Code::Conflict,
                format!("sandbox is {}, not running", sandbox.state),
            ),
            Err(error) => error,
        }
    }

    fn adopt_root(
        &self,
        id: &str,
        origin: &Origin,
        start: &mut db::StartRecord,
        ready: &Arc<ReadyBuild>,
        reason: RebuildReason,
    ) -> Result<(), ApiError> {
        if start.build == ready.id {
            return Ok(());
        }
        if !self
            .db
            .set_start_build(id, &start.build, &ready.id, now_ms())?
        {
            let now = self.db.get_start_record(id)?;
            if now.is_some_and(|now| now.build == ready.id) {
                start.build = ready.id.clone();
                return Ok(());
            }
            return Err(ApiError::new(
                Code::Conflict,
                "sandbox changed while it started; try again",
            ));
        }
        let from = std::mem::replace(&mut start.build, ready.id.clone());
        self.templates.hold(ready);
        self.templates.prune_roots();
        eprintln!(
            "{id} starts from build {} now; build {from} is {}",
            ready.id,
            reason.as_str()
        );
        crate::metrics::inc(
            "spawnbox_sandbox_rebuilds_total",
            vec![("reason", reason.as_str().into())],
        );
        self.event(
            "sandbox.rebuilt",
            origin,
            &start.tenant,
            id,
            json!({
                "from_build": from,
                "to_build": ready.id,
                "reason": reason.as_str(),
            }),
        );
        Ok(())
    }

    fn cold_event(&self, origin: &Origin, tenant: &str, id: &str, reason: &str) {
        eprintln!("{id} is cold: {reason}");
        self.event(
            "sandbox.cold",
            origin,
            tenant,
            id,
            json!({ "reason": reason }),
        );
    }

    pub async fn delete(&self, id: &str, origin: &Origin) -> Result<(), ApiError> {
        let sandbox = self.get(id)?;
        if let Some(lock) = self.record_lock(id) {
            let _changing = lock.lock().await;
            if self.inner().records.get(id).is_some_and(Record::is_moving) {
                return Err(ApiError::new(
                    Code::Conflict,
                    "sandbox is moving to another host; try again soon",
                ));
            }
            if let Some(tenant) = self.remove(id, state::DELETED).await {
                self.event("sandbox.killed", origin, &tenant, id, json!({}));
                return Ok(());
            }
        }
        let sandbox = self.get(id).unwrap_or(sandbox);
        if sandbox.persistent
            && (sandbox.state == state::COLD || sandbox.state == state::STARTING)
            && self.db.delete_cold(id, now_ms())?
        {
            self.inner().waking.remove(id);
            self.event(
                "sandbox.killed",
                origin,
                &sandbox.tenant,
                id,
                json!({ "previous_state": sandbox.state }),
            );
            return Ok(());
        }
        if sandbox.state == state::STARTING {
            return Err(ApiError::new(
                Code::Conflict,
                "sandbox is starting; delete it once it is running",
            ));
        }
        if sandbox.state != state::DELETED {
            if sandbox.node.is_none() {
                self.db
                    .set_state(id, sandbox.generation, state::DELETED, now_ms())?;
            } else if !self.db.delete_failed_mirror(id)? {
                if self.get(id)?.state == state::DELETED {
                    return Ok(());
                }
                return Err(ApiError::new(
                    Code::Conflict,
                    "sandbox changed while it was being deleted; try again",
                ));
            }
            self.event(
                "sandbox.killed",
                origin,
                &sandbox.tenant,
                id,
                json!({ "previous_state": sandbox.state }),
            );
        }
        Ok(())
    }

    async fn remove(&self, id: &str, final_state: &str) -> Option<String> {
        let mut record = self.inner().records.remove(id)?;
        self.settle(id, &mut record, now_ms());
        let generation = record.generation;
        match record.vm {
            VmState::Running(live) => self.stop(id, generation, *live, final_state).await,
            VmState::Paused { .. } | VmState::Changing => {
                remove_dir(&self.paused_dir(id));
                self.record_end(id, generation, final_state);
            }
        }
        Some(record.tenant)
    }

    fn record_end(&self, id: &str, generation: i64, final_state: &str) {
        let recorded = if final_state == state::COLD {
            self.db.set_cold(id, generation).map(drop)
        } else {
            self.db.set_state(id, generation, final_state, now_ms())
        };
        if let Err(error) = recorded {
            eprintln!("record {id} as {final_state}: {error}");
        }
    }

    async fn stop(&self, id: &str, generation: i64, live: Live, final_state: &str) {
        let Live {
            vm,
            channel,
            index,
            volumes,
            alive,
            ..
        } = live;
        if volumes {
            flush(&channel).await;
        }
        drop((channel, alive));
        vm.stop().await;
        self.release(index);
        if final_state == state::COLD {
            remove_dir(&self.paused_dir(id));
        }
        self.record_end(id, generation, final_state);
    }

    pub async fn open(&self, id: &str, origin: &Origin) -> Result<Opened, ApiError> {
        loop {
            let found = {
                let mut inner = self.inner();
                match inner.records.get_mut(id) {
                    None => None,
                    Some(record) => {
                        if let VmState::Running(live) = &record.vm {
                            record.busy += 1;
                            record.last_active = Instant::now();
                            return Ok(Opened {
                                tenant: record.tenant.clone(),
                                channel: live.channel.clone(),
                                gone: live.alive.subscribe(),
                                env: record.env.clone(),
                                busy: Busy {
                                    inner: Arc::clone(&self.inner),
                                    id: id.to_owned(),
                                    generation: record.generation,
                                },
                            });
                        }
                        Some(Arc::clone(&record.lock))
                    }
                }
            };
            let Some(lock) = found else {
                self.wake_cold(id, origin).await?;
                continue;
            };
            let this = self.clone();
            let id = id.to_owned();
            let origin = origin.clone();
            tokio::spawn(async move {
                let _changing = lock.lock().await;
                this.resume_locked(&id, &origin, "wake").await
            })
            .await
            .map_err(|error| ApiError::internal(format!("task failed: {error}")))??;
        }
    }

    async fn waking_lock(
        &self,
        id: &str,
        origin: &Origin,
    ) -> Result<Arc<tokio::sync::Mutex<()>>, ApiError> {
        if let Some(lock) = self.record_lock(id) {
            return Ok(lock);
        }
        self.wake_cold(id, origin).await?;
        self.record_lock(id).ok_or_else(|| self.not_running(id))
    }

    async fn wake_cold(&self, id: &str, origin: &Origin) -> Result<(), ApiError> {
        let sandbox = self.get(id)?;
        let cold = sandbox.state == state::COLD || sandbox.state == state::STARTING;
        if !sandbox.persistent || sandbox.node.is_some() || !cold {
            return Err(self.not_running(id));
        }
        if !self.settings.cold_starts {
            return Err(ApiError::new(
                Code::Cold,
                format!(
                    "sandbox is {} on this worker; the primary starts it again, try again",
                    sandbox.state
                ),
            ));
        }
        self.start_cold_gated(id, origin, None).await
    }

    pub fn waking_gate(&self, id: &str) -> Arc<tokio::sync::Mutex<()>> {
        Arc::clone(self.inner().waking.entry(id.to_owned()).or_default())
    }

    pub async fn start_cold_gated(
        &self,
        id: &str,
        origin: &Origin,
        fleet: Option<Instant>,
    ) -> Result<(), ApiError> {
        let gate = self.waking_gate(id);
        let this = self.clone();
        let (id, origin) = (id.to_owned(), origin.clone());
        tokio::spawn(async move {
            let _waking = gate.lock().await;
            if this.inner().records.contains_key(&id) {
                return Ok(());
            }
            let begin = Instant::now();
            let started = this.start_cold(&id, &origin, fleet).await;
            metrics::inc_result("spawnbox_cold_starts_total", &started);
            if started.is_ok() {
                metrics::observe(
                    "spawnbox_cold_start_seconds",
                    Vec::new(),
                    begin.elapsed().as_secs_f64(),
                );
            }
            started
        })
        .await
        .map_err(|error| ApiError::internal(format!("task failed: {error}")))?
    }

    async fn start_cold(
        &self,
        id: &str,
        origin: &Origin,
        fleet: Option<Instant>,
    ) -> Result<(), ApiError> {
        let begun = fleet.unwrap_or_else(Instant::now);
        let rebuild_wait = if fleet.is_some() {
            Duration::ZERO
        } else {
            crate::templates::REBUILD_WAIT
        };
        if self.closing.load(Ordering::SeqCst) {
            return Err(Self::shutting_down());
        }
        self.check_fenced()?;
        let sandbox = self.get(id)?;
        if sandbox.state == state::STARTING {
            return Err(ApiError::new(
                Code::Conflict,
                "sandbox is starting; try again soon",
            ));
        }
        if sandbox.state != state::COLD {
            return Err(self.not_running(id));
        }
        let mut start = self
            .db
            .get_start_record(id)?
            .ok_or_else(|| ApiError::internal(format!("sandbox {id} has no start record")))?;
        let row = self.db.get_tenant(&start.tenant)?;
        let quotas = row.as_ref().map(|t| t.quotas).unwrap_or_default();
        quotas.admit_egress(self.meter.month_egress(&start.tenant, now_ms())?)?;
        let root = self.templates.start_root(&start, rebuild_wait).await?;
        let ready = root.ready;
        let limits = Limits {
            vcpus: u8::try_from(start.vcpus).unwrap_or(u8::MAX),
            memory_mib: start.memory_mib,
            disk_io: spawn_node::io::DiskIoLimits {
                read_mbps: ready.spec.resources.disk_read_mbps,
                write_mbps: ready.spec.resources.disk_write_mbps,
                read_iops: ready.spec.resources.disk_read_iops,
                write_iops: ready.spec.resources.disk_write_iops,
            },
        };
        if let Some(reason) = root.rebuilt {
            self.adopt_root(id, origin, &mut start, &ready, reason)?;
        }
        let _admission = self.admit(&start.tenant, &quotas, id, limits, true)?;
        let Some(budget) = boot_budget(begun.elapsed()) else {
            return Err(ApiError::new(
                Code::NoCapacity,
                "the start ran out of time on this host; try again",
            ));
        };
        let claim = ids::base32(&ids::random::<10>().map_err(ApiError::internal)?);
        let claim_ms = i64::try_from(budget.as_millis()).unwrap_or(i64::MAX);
        if let Some(db::Refused::Busy(name, busy)) = self.db.volume_busy(&start.volumes)? {
            return Err(crate::volumes::busy(&name, busy));
        }
        let Some(generation) =
            self.db
                .claim_cold(id, None, &claim, now_ms().saturating_add(claim_ms))?
        else {
            return Err(self.not_running(id));
        };
        let begin = Instant::now();
        let policies: Vec<Policy> = row
            .and_then(|t| t.egress)
            .into_iter()
            .chain([start.egress.clone()])
            .collect();
        let mut slot = None;
        let booted =
            tokio::time::timeout(budget, self.boot_cold(&start, &ready, policies, &mut slot))
                .await
                .unwrap_or_else(|_| Err(ApiError::internal("the start took too long")));
        drop(ready);
        let booted = match booted {
            Ok(booted) => booted,
            Err(error) => {
                eprintln!("cold start {id}: {}", error.message);
                if let Some(index) = slot {
                    self.node.remove_failed(&ids::host_name(id), index).await;
                    self.release(index);
                }
                if let Err(error) = self.db.abandon_claim(id, None, generation, &claim) {
                    eprintln!("record {id} as cold: {error}");
                }
                return Err(match error.code {
                    Code::Internal => ApiError::internal(format!(
                        "sandbox {id} could not be started; see the server log"
                    )),
                    _ => error,
                });
            }
        };
        let Booted {
            restored,
            index,
            env,
            secrets,
            mounted,
            services,
            protected,
            seq,
        } = booted;
        let Restored {
            mut vm, channel, ..
        } = restored;
        let lost = vm.take_lost();
        let live = Live {
            vm,
            channel,
            index,
            expires_at: i64::MAX,
            volumes: mounted,
            alive: watch::Sender::default(),
        };
        let disk_bytes = disk_bytes(&live.vm);
        let lock: Arc<tokio::sync::Mutex<()>> = Arc::default();
        let changing = Arc::clone(&lock).lock_owned().await;
        self.inner().records.insert(
            id.to_owned(),
            Record {
                tenant: start.tenant.clone(),
                vm: VmState::Running(Box::new(live)),
                env,
                ports: serde_json::from_str(&start.ports).unwrap_or_default(),
                egress: start.egress.clone(),
                secrets,
                volumes: start.volumes.clone(),
                limits,
                idle_pause_s: start.idle_pause_s,
                retention_ms: self.retention_ms(&quotas),
                busy: 0,
                last_active: Instant::now(),
                lock,
                metered_at: now_ms(),
                disk_bytes,
                moving: None,
                generation,
                persistent: true,
                services,
                protected,
            },
        );
        let finished = if self.closing.load(Ordering::SeqCst) {
            Err(Self::shutting_down())
        } else if let Err(error) = self.check_fenced() {
            Err(error)
        } else {
            match self
                .db
                .finish_cold_start(id, None, generation, &claim, now_ms())
            {
                Ok(true) => Ok(()),
                Ok(false) => Err(ApiError::new(
                    Code::Conflict,
                    "sandbox was deleted while it started",
                )),
                Err(error) => Err(error.into()),
            }
        };
        if let Err(error) = finished {
            let record = self.inner().records.remove(id);
            if let Some(Record {
                vm: VmState::Running(live),
                ..
            }) = record
            {
                let Live {
                    vm,
                    channel,
                    index,
                    alive,
                    ..
                } = *live;
                drop((channel, alive));
                vm.stop().await;
                self.release(index);
            }
            if let Err(error) = self.db.abandon_claim(id, None, generation, &claim) {
                eprintln!("record {id} as cold: {error}");
            }
            return Err(error);
        }
        drop(changing);
        let duration_ms = begin.elapsed().as_millis();
        eprintln!("{id} started cold in {duration_ms} ms");
        let duration_ms = u64::try_from(duration_ms).unwrap_or(u64::MAX);
        let (kind, data) = if sandbox.first_start {
            (
                "sandbox.created",
                json!({
                    "template": start.template,
                    "build": start.build,
                    "vcpus": start.vcpus,
                    "memory_mib": start.memory_mib,
                    "persistent": true,
                    "idle_pause_s": start.idle_pause_s,
                    "secrets": start.secrets,
                    "generation": generation,
                    "duration_ms": duration_ms,
                }),
            )
        } else {
            (
                "sandbox.cold_started",
                json!({
                    "generation": generation,
                    "build": start.build,
                    "duration_ms": duration_ms,
                }),
            )
        };
        self.event(kind, origin, &start.tenant, id, data);
        self.watch_services(id, generation, Some(seq));
        if let Some(lost) = lost {
            let (this, id, origin) = (self.clone(), id.to_owned(), origin.clone());
            tokio::spawn(async move {
                if let Ok(why) = lost.await {
                    let reason = "memory pages could not be fetched";
                    this.lose(&id, generation, &origin, &why, reason).await;
                }
            });
        }
        Ok(())
    }

    async fn boot_cold(
        &self,
        start: &db::StartRecord,
        ready: &Arc<ReadyBuild>,
        policies: Vec<Policy>,
        slot: &mut Option<u32>,
    ) -> Result<Booted, ApiError> {
        let lazy = match self.templates.ensure_startable(ready).await? {
            Startable::Local { .. } => None,
            Startable::Lazy(lazy) => Some(lazy),
        };
        let spec: crate::model::TemplateSpec =
            serde_json::from_str(&start.spec).map_err(ApiError::internal)?;
        let own = self
            .secrets
            .sbox()
            .open_sandbox_env(&start.tenant, &start.sandbox, &start.env)
            .ok_or_else(|| ApiError::internal("the start record's env cannot be read"))?;
        let protected = own.is_protected();
        let SandboxEnv { env: own, services } = own;
        let mut env: BTreeMap<String, String> = CA_ENV
            .iter()
            .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
            .collect();
        env.extend(spec.env);
        env.extend(own);
        let mut secrets = Vec::new();
        for (key, spec) in self.secrets.specs(Some(&start.tenant), &start.secrets)? {
            let placeholder = ids::placeholder().map_err(ApiError::internal)?;
            if let Some(var) = &spec.env {
                env.insert(var.clone(), placeholder.clone());
            }
            secrets.push(Attached {
                name: key,
                placeholder,
            });
        }
        let mounts = self.volumes.prepare(&start.volumes).await?;
        let attaches: Vec<_> = mounts.iter().map(|(attach, _)| attach.clone()).collect();
        let mode = self.network.mode(&policies);
        let (send, receive) = self.network.rates(&policies);
        let index = self.take_slot(None).await?;
        *slot = Some(index);
        let name = ids::host_name(&start.sandbox);
        self.network.register(
            index,
            &start.sandbox,
            Some(&start.tenant),
            policies,
            secrets.clone(),
        );
        let restored = match &lazy {
            Some(lazy) => {
                let pages: Arc<dyn PageSource> = lazy.clone();
                self.node
                    .restore_lazy(&ready.build, &name, index, mode, &attaches, pages)
                    .await
            }
            None => {
                self.node
                    .restore(&ready.build, &name, index, mode, &attaches)
                    .await
            }
        }
        .map_err(|error| ApiError::internal(format!("{error:#}")))?;
        let fixups = async {
            restored.vm.set_rates(send, receive).await?;
            guest::apply(&restored.channel, new_identity(&name)?).await?;
            guest::mount(&restored.channel, &mounts).await?;
            if services.is_empty() {
                return anyhow::Ok(0);
            }
            services::start(&restored.channel, &env, &services).await
        };
        let seq = match fixups.await {
            Ok(seq) => seq,
            Err(error) => {
                restored.vm.stop().await;
                if services::unsupported(&error) {
                    return Err(services::unsupported_error());
                }
                return Err(ApiError::internal(format!("{error:#}")));
            }
        };
        Ok(Booted {
            restored,
            index,
            env,
            secrets,
            mounted: !mounts.is_empty(),
            services,
            protected,
            seq,
        })
    }

    pub async fn pause(&self, id: &str, origin: &Origin) -> Result<db::Sandbox, ApiError> {
        let lock = self.record_lock(id).ok_or_else(|| self.not_running(id))?;
        {
            let _changing = lock.lock().await;
            self.pause_locked(id, PauseReason::Api, origin).await?;
        }
        self.get(id)
    }

    pub async fn resume(&self, id: &str, origin: &Origin) -> Result<db::Sandbox, ApiError> {
        loop {
            let lock = self.waking_lock(id, origin).await?;
            {
                let _changing = lock.lock().await;
                self.resume_locked(id, origin, "api").await?;
            }
            if self.record_lock(id).is_some() {
                return self.get(id);
            }
        }
    }

    async fn pause_locked(
        &self,
        id: &str,
        why: PauseReason,
        origin: &Origin,
    ) -> Result<(), ApiError> {
        let only_if_idle = why == PauseReason::Idle;
        let not_running = || ApiError::new(Code::Conflict, "sandbox is not running");
        let tenant = self
            .inner()
            .records
            .get(id)
            .map(|r| r.tenant.clone())
            .ok_or_else(not_running)?;
        let quotas = self
            .db
            .get_tenant(&tenant)?
            .map(|t| t.quotas)
            .unwrap_or_default();
        let taken = 'take: {
            let mut inner = self.inner();
            let stored = inner.snapshot_bytes(&tenant);
            let record = inner.records.get_mut(id).ok_or_else(not_running)?;
            if only_if_idle && !is_idle(record) {
                return Ok(());
            }
            if why == PauseReason::Pressure && record.busy > 0 {
                return Ok(());
            }
            let asked = u64::from(record.limits.memory_mib) * (1 << 20) + record.disk_bytes;
            if let VmState::Running(_) = record.vm
                && why != PauseReason::Migrate
                && why != PauseReason::Pressure
                && why != PauseReason::Shutdown
                && let Err(error) = quotas.admit_snapshot(stored, asked)
            {
                if !only_if_idle {
                    return Err(error);
                }
                if !record.persistent {
                    eprintln!("{id} is idle but stays running: {}", error.message);
                    record.last_active = Instant::now();
                    return Ok(());
                }
                eprintln!("{id} is idle but cannot be saved: {}", error.message);
                let mut record = inner.records.remove(id).ok_or_else(not_running)?;
                self.settle(id, &mut record, now_ms());
                break 'take Err(record);
            }
            if only_if_idle {
                eprintln!("{id} is idle; pausing");
            }
            let live = match std::mem::replace(&mut record.vm, VmState::Changing) {
                VmState::Running(live) => live,
                other => {
                    record.vm = other;
                    return Ok(());
                }
            };
            let tenant = record.tenant.clone();
            inner.pausing.insert(id.to_owned(), (tenant.clone(), asked));
            let pausing = Pausing {
                inner: Arc::clone(&self.inner),
                id: id.to_owned(),
            };
            Ok((live, tenant, pausing))
        };
        let (live, tenant, _pausing) = match taken {
            Ok(taken) => taken,
            Err(record) => {
                if let VmState::Running(live) = record.vm {
                    self.stop(id, record.generation, *live, state::COLD).await;
                    self.cold_event(origin, &record.tenant, id, "pause_failed");
                }
                return Ok(());
            }
        };
        let begin = Instant::now();
        let dir = self.paused_dir(id);
        remove_dir(&dir);
        if live.volumes {
            flush(&live.channel).await;
        }
        let snapshot_ms = match self.node.pause(&live.vm, &dir).await {
            Ok(snapshot_ms) => snapshot_ms,
            Err(error) => {
                eprintln!("pause {id}: {error:#}");
                let (generation, persistent) = self
                    .inner()
                    .records
                    .get(id)
                    .map_or((0, false), |r| (r.generation, r.persistent));
                if persistent {
                    if let Some(mut record) = self.inner().records.remove(id) {
                        self.settle(id, &mut record, now_ms());
                    }
                    self.stop(id, generation, *live, state::COLD).await;
                    self.cold_event(origin, &tenant, id, "pause_failed");
                } else if error.downcast_ref::<spawn_node::Frozen>().is_some() {
                    if let Some(mut record) = self.inner().records.remove(id) {
                        self.settle(id, &mut record, now_ms());
                    }
                    self.stop(id, generation, *live, state::FAILED).await;
                    self.event(
                        "sandbox.lost",
                        origin,
                        &tenant,
                        id,
                        json!({ "reason": "froze while pausing" }),
                    );
                } else if let Some(record) = self.inner().records.get_mut(id) {
                    record.vm = VmState::Running(live);
                    record.last_active = Instant::now();
                }
                return Err(ApiError::internal(format!(
                    "sandbox {id} could not be paused; see the server log"
                )));
            }
        };
        let saved_ms = begin.elapsed().as_millis();
        let remaining_ms = (live.expires_at - now_ms()).max(0);
        let Live {
            vm,
            channel,
            index,
            alive,
            ..
        } = *live;
        drop((channel, alive));
        vm.stop().await;
        self.release(index);
        let stopped_ms = begin.elapsed().as_millis();
        let merge_dir = dir.clone();
        tokio::task::spawn_blocking(move || {
            if let Err(error) = spawn_node::finish_paused(&merge_dir)
                && merge_dir.exists()
            {
                eprintln!("{error:#}");
            }
        });
        let snapshot_bytes = stored_bytes(&dir);
        let paused_at = now_ms();
        let saved = {
            let mut inner = self.inner();
            inner.records.get_mut(id).map(|record| {
                self.settle(id, record, paused_at);
                record.vm = VmState::Paused {
                    paused_at,
                    remaining_ms,
                };
                record.disk_bytes = snapshot_bytes;
                (record.generation, saved(record, remaining_ms))
            })
        };
        if let Some((generation, saved)) = saved {
            let written = self
                .stored(id, &tenant, saved)
                .and_then(|saved| Ok(self.db.set_paused(id, generation, paused_at, &saved)?));
            if let Err(error) = written {
                eprintln!("record {id} as paused: {}", error.message);
            }
        }
        let total_ms = begin.elapsed().as_millis();
        eprintln!(
            "{id} paused in {total_ms} ms (snapshot {snapshot_ms:.0}, saved {saved_ms}, stopped {stopped_ms})"
        );
        self.event(
            "sandbox.paused",
            origin,
            &tenant,
            id,
            json!({
                "reason": match why {
                    PauseReason::Api => "api",
                    PauseReason::Idle => "idle",
                    PauseReason::Migrate => "migrate",
                    PauseReason::Pressure => "memory_pressure",
                    PauseReason::Shutdown => "shutdown",
                },
                "duration_ms": u64::try_from(total_ms).unwrap_or(u64::MAX),
            }),
        );
        Ok(())
    }

    fn guest_too_old(&self, id: &str) -> bool {
        self.db
            .get_start_record(id)
            .ok()
            .flatten()
            .and_then(|start| self.db.get_build(&start.build).ok().flatten())
            .is_some_and(|build| crate::templates::guest_too_old(&build))
    }

    fn paused_to_cold(
        &self,
        id: &str,
        generation: i64,
        origin: &Origin,
        tenant: &str,
        why: &str,
    ) -> Result<(), ApiError> {
        if let Some(mut record) = self.inner().records.remove(id) {
            self.settle(id, &mut record, now_ms());
        }
        remove_dir(&self.paused_dir(id));
        self.db.set_cold(id, generation)?;
        self.cold_event(origin, tenant, id, why);
        self.report_now.notify_one();
        Ok(())
    }

    async fn resume_locked(
        &self,
        id: &str,
        origin: &Origin,
        reason: &'static str,
    ) -> Result<(), ApiError> {
        if self.closing.load(Ordering::SeqCst) {
            return Err(Self::shutting_down());
        }
        let (tenant, remaining_ms, limits, egress, secrets, volumes, generation, persistent) = {
            let inner = self.inner();
            let record = inner
                .records
                .get(id)
                .ok_or_else(|| ApiError::new(Code::Conflict, "sandbox is not paused"))?;
            if record.is_moving() {
                return Err(ApiError::new(
                    Code::Conflict,
                    "sandbox is moving to another host; try again soon",
                ));
            }
            match record.vm {
                VmState::Paused { remaining_ms, .. } => (
                    record.tenant.clone(),
                    remaining_ms,
                    record.limits,
                    record.egress.clone(),
                    record.secrets.clone(),
                    record.volumes.clone(),
                    record.generation,
                    record.persistent,
                ),
                VmState::Running(_) => return Ok(()),
                VmState::Changing => {
                    return Err(ApiError::internal("sandbox is being paused"));
                }
            }
        };
        if persistent {
            self.check_fenced()?;
        }
        if persistent && reason != "migrate" && self.guest_too_old(id) {
            return self.paused_to_cold(id, generation, origin, &tenant, "guest_too_old");
        }
        let row = self.db.get_tenant(&tenant)?;
        let quotas = row.as_ref().map(|t| t.quotas).unwrap_or_default();
        quotas.admit_egress(self.meter.month_egress(&tenant, now_ms())?)?;
        let _admission = self.admit(&tenant, &quotas, id, limits, true)?;
        let policies: Vec<Policy> = row
            .and_then(|t| t.egress)
            .into_iter()
            .chain([egress])
            .collect();
        let begin = Instant::now();
        let index = self.take_slot(None).await?;
        if let Err(error) = self.db.set_state(id, generation, state::RUNNING, now_ms()) {
            self.slots.release(index);
            return Err(error.into());
        }
        let name = ids::host_name(id);
        let mode = self.network.mode(&policies);
        let (send, receive) = self.network.rates(&policies);
        self.network
            .register(index, id, Some(&tenant), policies, secrets);
        let dir = self.paused_dir(id);
        let attaches: Vec<_> = self
            .volumes
            .attachments(&volumes)
            .into_iter()
            .map(|(attach, _)| attach)
            .collect();
        let resumed = async {
            let restored = self
                .node
                .resume(&dir, limits, &name, index, mode, &attaches)
                .await?;
            let identity = async {
                restored.vm.set_rates(send, receive).await?;
                guest::apply(&restored.channel, new_identity(&name)?).await
            };
            if let Err(error) = identity.await {
                restored.vm.stop().await;
                return Err(ResumeError::After(error));
            }
            Ok(restored)
        }
        .await;
        let restored = match resumed {
            Ok(restored) => restored,
            Err(error) => {
                eprintln!("resume {id}: {error}");
                self.node.remove_failed(&name, index).await;
                self.release(index);
                if let ResumeError::Before(_) = error {
                    self.record_end(id, generation, state::PAUSED);
                } else if reason == "migrate" {
                    if let Some(mut record) = self.inner().records.remove(id) {
                        self.settle(id, &mut record, now_ms());
                    }
                    remove_dir(&dir);
                } else if persistent {
                    if matches!(&error, ResumeError::After(e) if guest::IncompatibleGuest::is(e)) {
                        return self.paused_to_cold(
                            id,
                            generation,
                            origin,
                            &tenant,
                            "guest_too_old",
                        );
                    }
                    self.paused_to_cold(id, generation, origin, &tenant, "resume_failed")?;
                } else {
                    if let Some(mut record) = self.inner().records.remove(id) {
                        self.settle(id, &mut record, now_ms());
                    }
                    remove_dir(&dir);
                    self.db.set_state(id, generation, state::FAILED, now_ms())?;
                    self.event(
                        "sandbox.lost",
                        origin,
                        &tenant,
                        id,
                        json!({ "reason": "failed to resume" }),
                    );
                }
                return Err(ApiError::internal(format!(
                    "sandbox {id} could not be resumed; see the server log"
                )));
            }
        };
        if persistent && let Err(error) = self.check_fenced() {
            restored.vm.stop().await;
            self.node.remove_failed(&name, index).await;
            self.release(index);
            if let Some(mut record) = self.inner().records.remove(id) {
                self.settle(id, &mut record, now_ms());
            }
            remove_dir(&dir);
            self.db.set_cold(id, generation)?;
            self.event(
                "sandbox.fenced",
                origin,
                &tenant,
                id,
                json!({ "reason": "resume_fenced", "generation": generation }),
            );
            return Err(error);
        }
        let expires_at = if persistent {
            i64::MAX
        } else {
            now_ms().saturating_add(remaining_ms)
        };
        let live = Live {
            vm: restored.vm,
            channel: restored.channel,
            index,
            expires_at,
            volumes: !volumes.is_empty(),
            alive: watch::Sender::default(),
        };
        if let Err(error) = self.db.set_resumed(id, generation, expires_at) {
            eprintln!("record {id} as resumed: {error}");
        }
        let disk_bytes = disk_bytes(&live.vm);
        match self.inner().records.get_mut(id) {
            Some(record) => {
                self.settle(id, record, now_ms());
                record.disk_bytes = disk_bytes;
                record.vm = VmState::Running(Box::new(live));
                record.last_active = Instant::now();
            }
            None => return Err(ApiError::internal("sandbox vanished while resuming")),
        }
        let total_ms = begin.elapsed().as_millis();
        eprintln!("{id} resumed in {total_ms} ms");
        self.event(
            "sandbox.resumed",
            origin,
            &tenant,
            id,
            json!({
                "reason": reason,
                "duration_ms": u64::try_from(total_ms).unwrap_or(u64::MAX),
            }),
        );
        Ok(())
    }

    pub fn pause_idle(&self) {
        if self.closing.load(Ordering::SeqCst) {
            return;
        }
        let idle: Vec<(String, Arc<tokio::sync::Mutex<()>>)> = self
            .inner()
            .records
            .iter()
            .filter(|(_, record)| is_idle(record))
            .map(|(id, record)| (id.clone(), Arc::clone(&record.lock)))
            .collect();
        for (id, lock) in idle {
            let this = self.clone();
            tokio::spawn(async move {
                let Ok(_changing) = lock.try_lock() else {
                    return;
                };
                if !this.closing.load(Ordering::SeqCst) {
                    let _ = this
                        .pause_locked(&id, PauseReason::Idle, &Origin::system())
                        .await;
                }
            });
        }
    }

    pub fn publish(
        &self,
        id: &str,
        req: &Publish,
        origin: &Origin,
    ) -> Result<(u16, Published), ApiError> {
        let (port, ttl_s) = req.check()?;
        let token = match ttl_s {
            Some(ttl) => Some((
                ports::new_token().map_err(ApiError::internal)?,
                now_ms().saturating_add(i64::try_from(ttl * 1000).unwrap_or(i64::MAX)),
            )),
            None => None,
        };
        let published = Published {
            access: req.access,
            token,
        };
        let tenant = self.with_record(id, |record| {
            record.ports.insert(port, published.clone());
            record.tenant.clone()
        })?;
        self.event(
            "port.published",
            origin,
            &tenant,
            id,
            json!({
                "port": port,
                "access": published.access,
                "token_expires_at": published.token.as_ref().map(|(_, at)| crate::model::rfc3339_ms(*at)),
            }),
        );
        Ok((port, published))
    }

    pub fn ports(&self, id: &str) -> Result<Vec<(u16, Published)>, ApiError> {
        let inner = self.inner();
        let record = inner.records.get(id);
        let Some(record) = record else {
            drop(inner);
            return Err(self.not_running(id));
        };
        Ok(record
            .ports
            .iter()
            .map(|(port, p)| (*port, p.clone()))
            .collect())
    }

    pub fn unpublish(&self, id: &str, port: u16, origin: &Origin) -> Result<(), ApiError> {
        let (removed, tenant) = self.with_record(id, |record| {
            (record.ports.remove(&port), record.tenant.clone())
        })?;
        removed.ok_or_else(|| {
            ApiError::new(Code::NotFound, format!("port {port} is not published"))
        })?;
        self.event(
            "port.unpublished",
            origin,
            &tenant,
            id,
            json!({ "port": port }),
        );
        Ok(())
    }

    pub fn generation(&self, id: &str) -> Option<i64> {
        self.inner().records.get(id).map(|record| record.generation)
    }

    pub fn published(&self, id: &str, port: u16) -> Option<Published> {
        self.inner().records.get(id)?.ports.get(&port).cloned()
    }

    fn with_record<T>(&self, id: &str, f: impl FnOnce(&mut Record) -> T) -> Result<T, ApiError> {
        let (result, saved, ports) = {
            let mut inner = self.inner();
            let Some(record) = inner.records.get_mut(id) else {
                drop(inner);
                return Err(self.not_running(id));
            };
            let result = f(record);
            let saved = match record.vm {
                VmState::Paused { remaining_ms, .. } => Some((
                    record.tenant.clone(),
                    record.generation,
                    saved(record, remaining_ms),
                )),
                _ => None,
            };
            let ports = record.persistent.then(|| to_json(&record.ports));
            (result, saved, ports)
        };
        if let Some((tenant, generation, saved)) = saved {
            let saved = self.stored(id, &tenant, saved)?;
            self.db.set_saved(id, generation, &saved)?;
        }
        if let Some(ports) = ports {
            self.db.set_start_ports(id, &ports, now_ms())?;
        }
        Ok(result)
    }

    pub async fn exec(
        &self,
        id: &str,
        req: Exec,
        origin: &Origin,
    ) -> Result<(Streaming<ExecEvent>, Busy, ExecLog), ApiError> {
        let timeout_s = req.check()?;
        let mut origin = origin.clone();
        let span = traces::start(
            "sandbox.exec",
            &mut origin,
            vec![KeyValue::new("spawnbox.sandbox", id.to_owned())],
        );
        let origin = &origin;
        let opening = Instant::now();
        let opened = self.open(id, origin).await;
        span.step("open", opening, Instant::now());
        let Opened {
            tenant,
            channel,
            mut env,
            busy,
            ..
        } = opened.inspect_err(|error| span.fail(error.message.clone()))?;
        let started = json!({
            "cmd": req.cmd,
            "cwd": req.cwd,
            "user": req.user,
            "timeout_s": timeout_s,
            "stdin_bytes": req.stdin.as_ref().map_or(0, String::len),
        });
        env.extend(req.env);
        let request = ExecRequest {
            cmd: req.cmd,
            cwd: req.cwd.unwrap_or_default(),
            env: env.into_iter().collect(),
            timeout_ms: timeout_s * 1000,
            user: req.user.unwrap_or_default(),
            stdin: req.stdin.map(String::into_bytes).unwrap_or_default(),
            no_new_privs: req.no_new_privs,
        };
        let starting = Instant::now();
        let events = guest::exec_stream(&channel, request)
            .await
            .map_err(|status| match status.code() {
                GrpcCode::InvalidArgument | GrpcCode::FailedPrecondition => {
                    ApiError::invalid(status.message())
                }
                _ => ApiError::internal(format!("guest agent: {}", status.message())),
            })
            .inspect_err(|error| span.fail(error.message.clone()))?;
        span.step("start", starting, Instant::now());
        let log = self.hub.exec(origin, &tenant, id, started, span);
        Ok((events, busy, log))
    }

    pub fn expire(&self) {
        let now = now_ms();
        let due: Vec<(String, Arc<tokio::sync::Mutex<()>>, &'static str)> = self
            .inner()
            .records
            .iter()
            .filter(|(_, record)| !record.is_moving())
            .filter_map(|(id, record)| {
                let reason = match &record.vm {
                    _ if record.persistent => return None,
                    VmState::Running(live) if live.expires_at <= now => "timeout",
                    VmState::Paused { paused_at, .. }
                        if paused_at.saturating_add(record.retention_ms) <= now =>
                    {
                        "paused_retention"
                    }
                    _ => return None,
                };
                Some((id.clone(), Arc::clone(&record.lock), reason))
            })
            .collect();
        for (id, lock, reason) in due {
            let this = self.clone();
            tokio::spawn(async move {
                let Ok(_changing) = lock.try_lock() else {
                    return;
                };
                eprintln!("{id} reached its {reason}; deleting");
                if let Some(tenant) = this.remove(&id, state::DELETED).await {
                    this.event(
                        "sandbox.expired",
                        &Origin::system(),
                        &tenant,
                        &id,
                        json!({ "reason": reason }),
                    );
                }
            });
        }
    }

    pub fn load_paused(&self) -> anyhow::Result<usize> {
        let mut loaded = HashSet::new();
        let mut kept = HashSet::new();
        let files = self.templates.backend().snapshot_files();
        for (sandbox, saved) in self.db.paused_sandboxes()? {
            let dir = self.paused_dir(&sandbox.id);
            let complete = files.iter().all(|name| dir.join(name).exists());
            let found = find_paused(
                self.secrets.sbox(),
                &sandbox.tenant,
                &sandbox.id,
                saved.as_deref(),
                complete,
            );
            let saved = match found {
                Paused::Resumable(saved) => saved,
                Paused::Unreadable => {
                    eprintln!("{}: cannot read its env; leaving it paused", sandbox.id);
                    kept.insert(sandbox.id);
                    continue;
                }
                Paused::Lost => {
                    if sandbox.persistent {
                        self.db.set_cold(&sandbox.id, sandbox.generation)?;
                        let origin = Origin::system();
                        self.cold_event(
                            &origin,
                            &sandbox.tenant,
                            &sandbox.id,
                            "paused_files_missing",
                        );
                        continue;
                    }
                    eprintln!("{}: paused files are missing; marking failed", sandbox.id);
                    self.db
                        .set_state(&sandbox.id, sandbox.generation, state::FAILED, now_ms())?;
                    self.event(
                        "sandbox.lost",
                        &Origin::system(),
                        &sandbox.tenant,
                        &sandbox.id,
                        json!({ "reason": "paused files are missing" }),
                    );
                    continue;
                }
            };
            let id = sandbox.id.clone();
            let record = self.paused_record(sandbox, saved, &dir)?;
            let watch = (!record.services.is_empty()).then_some(record.generation);
            loaded.insert(id.clone());
            self.inner().records.insert(id.clone(), record);
            self.watch_jobs(&id, None);
            if let Some(generation) = watch {
                self.watch_services(&id, generation, None);
            }
        }
        let count = loaded.len();
        kept.extend(loaded);
        remove_unowned_dirs(&self.settings.paused_dir, &kept);
        Ok(count)
    }

    fn paused_record(
        &self,
        sandbox: db::Sandbox,
        saved: Saved,
        dir: &Path,
    ) -> Result<Record, ApiError> {
        let quotas = self
            .db
            .get_tenant(&sandbox.tenant)?
            .map(|t| t.quotas)
            .unwrap_or_default();
        let protected = saved.protected.unwrap_or_else(|| guess_protected(&saved));
        Ok(Record {
            retention_ms: self.retention_ms(&quotas),
            tenant: sandbox.tenant,
            vm: VmState::Paused {
                paused_at: sandbox.paused_at.unwrap_or_else(now_ms),
                remaining_ms: saved.remaining_ms,
            },
            env: saved.env,
            ports: saved.ports,
            egress: sandbox.egress,
            secrets: saved
                .secrets
                .into_iter()
                .map(|(name, placeholder)| Attached { name, placeholder })
                .collect(),
            volumes: sandbox.volumes,
            limits: Limits {
                vcpus: saved.vcpus,
                memory_mib: saved.memory_mib,
                disk_io: spawn_node::io::DiskIoLimits {
                    read_mbps: saved.disk_read_mbps,
                    write_mbps: saved.disk_write_mbps,
                    read_iops: saved.disk_read_iops,
                    write_iops: saved.disk_write_iops,
                },
            },
            idle_pause_s: sandbox.idle_pause_s,
            busy: 0,
            last_active: Instant::now(),
            lock: Arc::default(),
            metered_at: now_ms(),
            disk_bytes: stored_bytes(dir),
            moving: None,
            generation: sandbox.generation,
            persistent: sandbox.persistent,
            protected,
            services: saved.services,
        })
    }

    pub async fn export(&self, id: &str) -> Result<Export, ApiError> {
        let lock = self.record_lock(id).ok_or_else(|| self.not_running(id))?;
        let _changing = lock.lock().await;
        let was_running = {
            let inner = self.inner();
            let record = inner.records.get(id).ok_or_else(|| self.not_running(id))?;
            if record.is_moving() {
                return Err(ApiError::new(Code::Conflict, "sandbox is already moving"));
            }
            matches!(record.vm, VmState::Running(_))
        };
        if was_running {
            self.pause_locked(id, PauseReason::Migrate, &Origin::system())
                .await?;
        }
        let dir = self.paused_dir(id);
        let merge_dir = dir.clone();
        tokio::task::spawn_blocking(move || spawn_node::finish_paused(&merge_dir))
            .await
            .map_err(ApiError::internal)?
            .map_err(|error| ApiError::internal(format!("{error:#}")))?;
        let saved = {
            let mut inner = self.inner();
            let record = inner
                .records
                .get_mut(id)
                .ok_or_else(|| ApiError::new(Code::Conflict, "sandbox ended while moving"))?;
            let VmState::Paused { remaining_ms, .. } = record.vm else {
                return Err(ApiError::new(Code::Conflict, "sandbox is not paused"));
            };
            record.moving = Some((Instant::now(), was_running));
            to_json(&saved(record, remaining_ms))
        };
        let sandbox = self.db.get_sandbox(id)?.ok_or_else(ApiError::not_found)?;
        let volumes = sandbox
            .volumes
            .iter()
            .map(|v| self.volumes.file(&v.volume))
            .collect();
        Ok(Export {
            sandbox,
            saved,
            was_running,
            dir,
            volumes,
        })
    }

    pub async fn adopt(
        &self,
        sandbox: db::Sandbox,
        saved: &str,
        staged: &Path,
        run: bool,
    ) -> Result<(), ApiError> {
        if self.closing.load(Ordering::SeqCst) {
            return Err(Self::shutting_down());
        }
        let (parsed, stored) = rewrap(self.secrets.sbox(), &sandbox.tenant, &sandbox.id, saved)?;
        let id = sandbox.id.clone();
        let dir = self.paused_dir(&id);
        let paused_at = sandbox.paused_at.unwrap_or_else(now_ms);
        let sandbox = db::Sandbox {
            paused_at: Some(paused_at),
            ..sandbox
        };
        let here =
            |inner: &Inner| inner.records.contains_key(&id) || inner.starting.contains_key(&id);
        if here(&self.inner()) {
            return Err(ApiError::new(Code::Conflict, "sandbox is already here"));
        }
        remove_dir(&dir);
        std::fs::rename(staged, &dir)
            .map_err(|error| ApiError::internal(format!("place snapshot: {error}")))?;
        let record = match self.paused_record(sandbox.clone(), parsed, &dir) {
            Ok(record) => record,
            Err(error) => {
                remove_dir(&dir);
                return Err(error);
            }
        };
        let lock = Arc::clone(&record.lock);
        let watch = (!record.services.is_empty()).then_some(record.generation);
        {
            let mut inner = self.inner();
            if here(&inner) {
                return Err(ApiError::new(Code::Conflict, "sandbox is already here"));
            }
            inner.records.insert(id.clone(), record);
        }
        self.watch_jobs(&id, None);
        if let Some(generation) = watch {
            self.watch_services(&id, generation, None);
        }
        let _changing = lock.lock().await;
        let prior = match self.db.take_over(&sandbox, paused_at, &stored) {
            Ok(prior) => prior,
            Err(error) => {
                self.inner().records.remove(&id);
                remove_dir(&dir);
                return Err(error.into());
            }
        };
        if run && let Err(error) = self.resume_locked(&id, &Origin::system(), "migrate").await {
            if let Some(mut record) = self.inner().records.remove(&id) {
                self.settle(&id, &mut record, now_ms());
            }
            remove_dir(&dir);
            if let Err(error) = self.db.undo_take_over(&id, prior) {
                eprintln!("undo take over of {id}: {error}");
            }
            return Err(error);
        }
        Ok(())
    }

    pub async fn forget(&self, id: &str, node: &str) -> Result<(), ApiError> {
        if let Some(lock) = self.record_lock(id) {
            let _changing = lock.lock().await;
            let record = self.inner().records.remove(id);
            if let Some(mut record) = record {
                for volume in &record.volumes {
                    self.volumes.remove_file(&volume.volume);
                }
                self.settle(id, &mut record, now_ms());
                if let VmState::Running(live) = record.vm {
                    let Live {
                        vm,
                        channel,
                        index,
                        alive,
                        ..
                    } = *live;
                    drop((channel, alive));
                    vm.stop().await;
                    self.release(index);
                }
            }
        }
        remove_dir(&self.paused_dir(id));
        self.db.hand_off(id, node)?;
        Ok(())
    }

    pub fn set_fenced(&self, fenced: bool) {
        self.fenced.store(fenced, Ordering::SeqCst);
    }

    pub fn is_fenced(&self) -> bool {
        self.fenced.load(Ordering::SeqCst)
    }

    async fn destroy_copy(&self, id: &str) -> (Option<(String, i64)>, bool) {
        let gone = self.node.kill(&ids::host_name(id)).await;
        let lock = self.record_lock(id);
        let _changing = match &lock {
            Some(lock) => tokio::time::timeout(Duration::from_secs(2), lock.lock())
                .await
                .ok(),
            None => None,
        };
        let record = self.inner().records.remove(id);
        let mut held = None;
        if let Some(mut record) = record {
            self.settle(id, &mut record, now_ms());
            held = Some((record.tenant.clone(), record.generation));
            if let VmState::Running(live) = record.vm {
                let Live {
                    vm,
                    channel,
                    index,
                    alive,
                    ..
                } = *live;
                drop((channel, alive));
                vm.stop().await;
                self.release(index);
            }
        }
        remove_dir(&self.paused_dir(id));
        if !gone {
            eprintln!("warning: {id}: processes are left in its cgroup");
        }
        (held, gone)
    }

    pub async fn fence_all(&self, reason: &str) -> usize {
        self.set_fenced(true);
        let ids: Vec<String> = self
            .inner()
            .records
            .iter()
            .filter(|(_, r)| r.persistent)
            .map(|(id, _)| id.clone())
            .collect();
        let copies = ids.iter().map(|id| self.destroy_copy(id));
        let destroyed = futures_util::future::join_all(copies).await;
        let mut stopped = 0;
        for (id, (held, gone)) in ids.iter().zip(destroyed) {
            let Some((tenant, generation)) = held else {
                continue;
            };
            stopped += 1;
            if !gone {
                continue;
            }
            if let Err(error) = self.db.set_cold(id, generation) {
                eprintln!("record {id} as cold: {error}");
            }
            self.event(
                "sandbox.fenced",
                &Origin::system(),
                &tenant,
                id,
                json!({ "reason": reason, "generation": generation }),
            );
        }
        crate::metrics::inc(
            "spawnbox_self_fences_total",
            vec![("reason", reason.into())],
        );
        eprintln!("fenced: stopped {stopped} persistent sandboxes ({reason})");
        stopped
    }

    pub async fn drop_stale(&self, id: &str) -> Result<(), ApiError> {
        let sandbox = self.db.get_sandbox(id)?;
        let (held, gone) = self.destroy_copy(id).await;
        if !gone {
            return Err(ApiError::internal(format!(
                "{id}: processes are left in its cgroup"
            )));
        }
        self.db.drop_copy(id)?;
        if let (Some(sandbox), Some((_, generation))) = (sandbox, held) {
            crate::metrics::inc("spawnbox_stale_copies_total", Vec::new());
            eprintln!("{id}: destroyed the copy of generation {generation}; a newer one runs");
            self.event(
                "sandbox.fenced",
                &Origin::system(),
                &sandbox.tenant,
                id,
                json!({ "reason": "stale_generation", "generation": generation }),
            );
        }
        Ok(())
    }

    pub async fn evict(
        &self,
        id: &str,
        generation: i64,
        origin: &Origin,
    ) -> Result<bool, ApiError> {
        let this = self.clone();
        let (id, origin) = (id.to_owned(), origin.clone());
        detached(async move { this.evict_now(&id, generation, &origin).await }).await
    }

    async fn evict_now(
        &self,
        id: &str,
        generation: i64,
        origin: &Origin,
    ) -> Result<bool, ApiError> {
        let Some(lock) = self.record_lock(id) else {
            return match leftover(self.db.get_sandbox(id)?.as_ref(), generation) {
                Leftover::Cold => Ok(false),
                Leftover::Gone => Err(self.not_running(id)),
                Leftover::Orphan { was_running } => {
                    let tenant = self
                        .db
                        .get_sandbox(id)?
                        .map(|r| r.tenant)
                        .unwrap_or_default();
                    self.finish_evict(id, generation, &tenant, origin).await?;
                    Ok(was_running)
                }
            };
        };
        let _changing = lock.lock().await;
        let mut record = {
            let mut inner = self.inner();
            let Some(record) = inner.records.get(id) else {
                return Err(self.not_running(id));
            };
            if !record.persistent {
                return Err(ApiError::new(Code::Conflict, "sandbox is not persistent"));
            }
            if record.generation != generation {
                return Err(ApiError::new(
                    Code::Conflict,
                    format!(
                        "this host runs generation {}, not {generation}",
                        record.generation
                    ),
                ));
            }
            if record.is_moving() {
                return Err(ApiError::new(
                    Code::Conflict,
                    "sandbox is moving to another host",
                ));
            }
            inner
                .records
                .remove(id)
                .ok_or_else(|| self.not_running(id))?
        };
        self.settle(id, &mut record, now_ms());
        let was_running = matches!(record.vm, VmState::Running(_));
        if let VmState::Running(live) = record.vm {
            let Live {
                vm,
                channel,
                index,
                volumes,
                alive,
                ..
            } = *live;
            if volumes {
                flush(&channel).await;
            }
            drop((channel, alive));
            vm.stop().await;
            self.release(index);
        }
        self.finish_evict(id, generation, &record.tenant, origin)
            .await?;
        Ok(was_running)
    }

    async fn finish_evict(
        &self,
        id: &str,
        generation: i64,
        tenant: &str,
        origin: &Origin,
    ) -> Result<(), ApiError> {
        remove_dir(&self.paused_dir(id));
        let mut gone = false;
        for attempt in 0..3 {
            if attempt > 0 {
                tokio::time::sleep(Duration::from_secs(1)).await;
            }
            gone = self.node.kill(&ids::host_name(id)).await;
            if gone {
                break;
            }
        }
        if !gone {
            return Err(ApiError::internal(format!(
                "{id}: processes are left in its cgroup; ask again to retry"
            )));
        }
        self.db.set_cold(id, generation)?;
        self.cold_event(origin, tenant, id, "drained");
        Ok(())
    }

    pub async fn abort_move(&self, id: &str) -> Result<(), ApiError> {
        let lock = self.record_lock(id).ok_or_else(|| self.not_running(id))?;
        let _changing = lock.lock().await;
        let was_running = self
            .inner()
            .records
            .get_mut(id)
            .and_then(|r| r.moving.take())
            .is_some_and(|(_, was_running)| was_running);
        if was_running {
            self.resume_locked(id, &Origin::system(), "api").await?;
        }
        Ok(())
    }

    pub async fn stop_all(&self) {
        self.closing.store(true, Ordering::SeqCst);
        for vm in self.warm.close() {
            self.stop_warm(vm).await;
        }
        let persistent: Vec<(String, Arc<tokio::sync::Mutex<()>>)> = self
            .inner()
            .records
            .iter()
            .filter(|(_, r)| r.persistent && matches!(r.vm, VmState::Running(_)))
            .map(|(id, record)| (id.clone(), Arc::clone(&record.lock)))
            .collect();
        let pauses = persistent.into_iter().map(|(id, lock)| async move {
            let _changing = lock.lock().await;
            let _ = self
                .pause_locked(&id, PauseReason::Shutdown, &Origin::system())
                .await;
        });
        let limit = Duration::from_secs(self.settings.shutdown_pause_s);
        if tokio::time::timeout(limit, futures_util::future::join_all(pauses))
            .await
            .is_err()
        {
            eprintln!("persistent sandboxes did not all pause in {limit:?}");
        }
        let all: Vec<(String, Arc<tokio::sync::Mutex<()>>)> = self
            .inner()
            .records
            .iter()
            .map(|(id, record)| (id.clone(), Arc::clone(&record.lock)))
            .collect();
        for (id, lock) in all {
            let _changing = lock.lock().await;
            let mut record = self.inner().records.remove(&id);
            if let Some(record) = record.as_mut() {
                self.settle(&id, record, now_ms());
            }
            match record {
                Some(Record {
                    vm: VmState::Running(live),
                    tenant,
                    persistent: true,
                    generation,
                    ..
                }) => {
                    self.stop(&id, generation, *live, state::COLD).await;
                    self.cold_event(&Origin::system(), &tenant, &id, "shutdown");
                }
                Some(Record {
                    vm: VmState::Changing,
                    tenant,
                    persistent: true,
                    generation,
                    ..
                }) => {
                    remove_dir(&self.paused_dir(&id));
                    self.record_end(&id, generation, state::COLD);
                    self.cold_event(&Origin::system(), &tenant, &id, "shutdown");
                }
                Some(Record {
                    vm: VmState::Running(live),
                    tenant,
                    generation,
                    ..
                }) => {
                    self.stop(&id, generation, *live, state::DELETED).await;
                    self.event(
                        "sandbox.killed",
                        &Origin::system(),
                        &tenant,
                        &id,
                        json!({ "reason": "server stopped" }),
                    );
                }
                _ => {}
            }
        }
    }
}

fn is_idle(record: &Record) -> bool {
    matches!(record.vm, VmState::Running(_))
        && !record.is_moving()
        && record.idle_pause_s > 0
        && record.busy == 0
        && record.last_active.elapsed() >= Duration::from_secs(record.idle_pause_s)
}

fn saved(record: &Record, remaining_ms: i64) -> Saved {
    Saved {
        env: record.env.clone(),
        sealed: None,
        ports: record.ports.clone(),
        secrets: record
            .secrets
            .iter()
            .map(|a| (a.name.clone(), a.placeholder.clone()))
            .collect(),
        vcpus: record.limits.vcpus,
        memory_mib: record.limits.memory_mib,
        disk_read_mbps: record.limits.disk_io.read_mbps,
        disk_write_mbps: record.limits.disk_io.write_mbps,
        disk_read_iops: record.limits.disk_io.read_iops,
        disk_write_iops: record.limits.disk_io.write_iops,
        remaining_ms,
        services: record.services.clone(),
        protected: Some(record.protected),
    }
}

fn disk_bytes(vm: &Vm) -> u64 {
    vm.disk().as_deref().map_or(0, stored_bytes)
}

fn stored_bytes(path: &Path) -> u64 {
    use std::os::unix::fs::MetadataExt;
    let Ok(meta) = std::fs::metadata(path) else {
        return 0;
    };
    if meta.is_dir() {
        std::fs::read_dir(path)
            .into_iter()
            .flatten()
            .flatten()
            .map(|entry| stored_bytes(&entry.path()))
            .sum()
    } else if meta.nlink() > 1 {
        0
    } else {
        meta.blocks() * 512
    }
}

fn seal_saved(
    sbox: &SecretBox,
    tenant: &str,
    id: &str,
    mut saved: Saved,
) -> Result<String, ApiError> {
    let plain = SandboxEnv {
        env: std::mem::take(&mut saved.env),
        services: std::mem::take(&mut saved.services),
    };
    let sealed = sbox
        .seal_sandbox_env(tenant, id, &plain)
        .map_err(ApiError::internal)?;
    saved.sealed = Some(B64.encode(sealed));
    Ok(to_json(&saved))
}

fn open_saved(sbox: &SecretBox, tenant: &str, id: &str, json: &str) -> Option<Saved> {
    let mut saved: Saved = serde_json::from_str(json).ok()?;
    let sealed = B64.decode(saved.sealed.take()?).ok()?;
    let plain = sbox.open_sandbox_env(tenant, id, &sealed)?;
    saved.env = plain.env;
    saved.services = plain.services;
    Some(saved)
}

enum Paused {
    Resumable(Saved),
    Lost,
    Unreadable,
}

fn find_paused(
    sbox: &SecretBox,
    tenant: &str,
    id: &str,
    saved: Option<&str>,
    complete: bool,
) -> Paused {
    let Some(json) = saved else {
        return Paused::Lost;
    };
    match open_saved(sbox, tenant, id, json) {
        None => Paused::Unreadable,
        Some(_) if !complete => Paused::Lost,
        Some(saved) => Paused::Resumable(saved),
    }
}

fn remove_unowned_dirs(paused_dir: &Path, keep: &HashSet<String>) {
    let Ok(entries) = std::fs::read_dir(paused_dir) else {
        return;
    };
    for entry in entries.flatten() {
        if !keep.contains(entry.file_name().to_string_lossy().as_ref()) {
            remove_dir(&entry.path());
        }
    }
}

fn rewrap(
    sbox: &SecretBox,
    tenant: &str,
    id: &str,
    json: &str,
) -> Result<(Saved, String), ApiError> {
    let unreadable = || ApiError::invalid("saved state cannot be read");
    let saved: Saved = serde_json::from_str(json).map_err(|_| unreadable())?;
    if saved.sealed.is_some() {
        return Err(unreadable());
    }
    let stored = seal_saved(sbox, tenant, id, saved.clone())?;
    Ok((saved, stored))
}

fn guess_protected(saved: &Saved) -> bool {
    saved.services.iter().any(|s| !s.env.is_empty())
        || saved.env.iter().any(|(name, value)| {
            !CA_ENV.iter().any(|(ca, _)| ca == name)
                && !saved
                    .secrets
                    .iter()
                    .any(|(_, placeholder)| placeholder == value)
        })
}

fn to_json(value: &impl Serialize) -> String {
    serde_json::to_string(value).unwrap_or_default()
}

fn remove_dir(dir: &std::path::Path) {
    match std::fs::remove_dir_all(dir) {
        Err(error) if error.kind() != std::io::ErrorKind::NotFound => {
            eprintln!("warning: remove {}: {error}", dir.display());
        }
        _ => {}
    }
}

async fn flush(channel: &Channel) {
    match tokio::time::timeout(Duration::from_secs(10), guest::exec(channel, "sync")).await {
        Ok(Ok(_)) => {}
        Ok(Err(error)) => eprintln!("warning: sync volumes: {error:#}"),
        Err(_) => eprintln!("warning: sync volumes: timed out"),
    }
}

pub fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| i64::try_from(d.as_millis()).unwrap_or(i64::MAX))
        .unwrap_or(0)
}

fn round(ms: f64) -> f64 {
    (ms * 10.0).round() / 10.0
}

#[derive(Debug, PartialEq, Eq)]
enum Leftover {
    Cold,
    Orphan { was_running: bool },
    Gone,
}

fn leftover(row: Option<&db::Sandbox>, generation: i64) -> Leftover {
    match row {
        Some(row) if row.persistent && row.generation == generation => match row.state.as_str() {
            state::COLD => Leftover::Cold,
            state::RUNNING | state::PAUSED => Leftover::Orphan {
                was_running: row.state == state::RUNNING,
            },
            _ => Leftover::Gone,
        },
        _ => Leftover::Gone,
    }
}

async fn detached<T: Send + 'static>(
    work: impl Future<Output = Result<T, ApiError>> + Send + 'static,
) -> Result<T, ApiError> {
    tokio::spawn(work)
        .await
        .map_err(|error| ApiError::internal(format!("task failed: {error}")))?
}

#[cfg(test)]
mod tests {
    use super::*;

    fn row(state: &str, generation: i64, persistent: bool) -> db::Sandbox {
        db::Sandbox {
            id: "sbx_a".into(),
            tenant: "t".into(),
            state: state.into(),
            template: "base".into(),
            build: None,
            labels: Default::default(),
            secrets: Vec::new(),
            egress: spawn_egress::Policy {
                mode: spawn_egress::Mode::Allowlist,
                allow: Vec::new(),
                deny: Vec::new(),
                max_egress_mbps: None,
                max_ingress_mbps: None,
            },
            created_at: 1,
            expires_at: 2,
            idle_pause_s: 0,
            paused_at: None,
            node: None,
            vcpus: 1,
            memory_mib: 256,
            volumes: Vec::new(),
            persistent,
            generation,
            cold_starts: 0,
            last_cold_start_at: None,
            first_start: false,
        }
    }

    #[test]
    fn an_evict_that_stopped_halfway_is_finished_by_the_next() {
        assert_eq!(
            leftover(Some(&row(state::RUNNING, 4, true)), 4),
            Leftover::Orphan { was_running: true }
        );
        assert_eq!(
            leftover(Some(&row(state::PAUSED, 4, true)), 4),
            Leftover::Orphan { was_running: false }
        );
        assert_eq!(
            leftover(Some(&row(state::COLD, 4, true)), 4),
            Leftover::Cold
        );
        assert_eq!(
            leftover(Some(&row(state::RUNNING, 5, true)), 4),
            Leftover::Gone
        );
        assert_eq!(
            leftover(Some(&row(state::RUNNING, 4, false)), 4),
            Leftover::Gone
        );
        assert_eq!(
            leftover(Some(&row(state::STARTING, 4, true)), 4),
            Leftover::Gone
        );
        assert_eq!(leftover(None, 4), Leftover::Gone);
    }

    #[tokio::test]
    async fn detached_work_ends_when_its_caller_is_dropped() {
        let (started_tx, started) = tokio::sync::oneshot::channel();
        let (release, gate) = tokio::sync::oneshot::channel::<()>();
        let (done_tx, done) = tokio::sync::oneshot::channel();
        let call = tokio::spawn(detached(async move {
            started_tx.send(()).unwrap();
            gate.await.unwrap();
            done_tx.send(()).unwrap();
            Ok(())
        }));
        started.await.unwrap();
        call.abort();
        assert!(call.await.unwrap_err().is_cancelled());
        release.send(()).unwrap();
        tokio::time::timeout(Duration::from_secs(5), done)
            .await
            .expect("the work ran to its end")
            .unwrap();
    }

    #[test]
    fn a_cold_start_boots_only_in_what_is_left_of_its_claim() {
        let s = Duration::from_secs;
        assert_eq!(boot_budget(s(0)), Some(COLD_START_CLAIM));
        assert_eq!(boot_budget(s(60)), Some(COLD_START_CLAIM - s(60)));
        assert_eq!(boot_budget(COLD_START_CLAIM - MIN_BOOT), Some(MIN_BOOT));
        assert_eq!(boot_budget(COLD_START_CLAIM - s(5)), None);
        assert_eq!(boot_budget(s(200)), None);
    }

    const CANARY: &str = "svc-secret-env";

    fn sample() -> Saved {
        Saved {
            env: BTreeMap::from([("TOKEN".to_owned(), "hunter2".to_owned())]),
            sealed: None,
            ports: BTreeMap::new(),
            secrets: Vec::new(),
            vcpus: 1,
            memory_mib: 256,
            disk_read_mbps: None,
            disk_write_mbps: None,
            disk_read_iops: None,
            disk_write_iops: None,
            remaining_ms: 5,
            services: serde_json::from_str(&format!(
                r#"[{{"name":"web","command":["srv"],"env":{{"KEY":"{CANARY}"}}}}]"#
            ))
            .unwrap(),
            protected: Some(true),
        }
    }

    #[test]
    fn saved_env_is_sealed_to_its_sandbox() {
        let sbox = SecretBox::new(&[7; 32]).unwrap();
        let saved = sample();
        let stored = seal_saved(&sbox, "t", "sbx_a", saved.clone()).unwrap();
        assert!(!stored.contains("hunter2"));
        assert!(!stored.contains(CANARY));
        assert!(!stored.contains("TOKEN"));
        let opened = open_saved(&sbox, "t", "sbx_a", &stored).unwrap();
        assert_eq!(opened.env, saved.env);
        assert_eq!(opened.services, saved.services);
        assert_eq!(opened.protected, Some(true));
        assert!(open_saved(&sbox, "t", "sbx_b", &stored).is_none());
        assert!(open_saved(&sbox, "u", "sbx_a", &stored).is_none());
        assert!(open_saved(&sbox, "t", "sbx_a", &to_json(&saved)).is_none());
    }

    #[test]
    fn a_paused_sandbox_survives_a_start_with_the_wrong_key() {
        let right = SecretBox::new(&[7; 32]).unwrap();
        let wrong = SecretBox::new(&[8; 32]).unwrap();
        let stored = seal_saved(&right, "t", "sbx_a", sample()).unwrap();
        let root = std::env::temp_dir().join(format!("spawnbox-paused-{}", now_ms()));
        for id in ["sbx_a", "sbx_gone"] {
            std::fs::create_dir_all(root.join(id)).unwrap();
            std::fs::write(root.join(id).join("mem"), "snapshot").unwrap();
        }
        assert!(matches!(
            find_paused(&wrong, "t", "sbx_a", Some(&stored), true),
            Paused::Unreadable
        ));
        assert!(matches!(
            find_paused(&wrong, "t", "sbx_a", Some(&stored), false),
            Paused::Unreadable
        ));
        remove_unowned_dirs(&root, &HashSet::from(["sbx_a".to_owned()]));
        assert!(root.join("sbx_a").join("mem").exists());
        assert!(!root.join("sbx_gone").exists());
        let Paused::Resumable(saved) = find_paused(&right, "t", "sbx_a", Some(&stored), true)
        else {
            panic!("the right key should resume it");
        };
        assert_eq!(saved.env, sample().env);
        assert_eq!(saved.services, sample().services);
        assert!(matches!(
            find_paused(&right, "t", "sbx_a", Some(&stored), false),
            Paused::Lost
        ));
        assert!(matches!(
            find_paused(&right, "t", "sbx_a", None, true),
            Paused::Lost
        ));
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn a_fork_seals_under_its_own_id() {
        let sbox = SecretBox::new(&[7; 32]).unwrap();
        let parent = seal_saved(&sbox, "t", "sbx_parent", sample()).unwrap();
        let opened = open_saved(&sbox, "t", "sbx_parent", &parent).unwrap();
        let child = seal_saved(&sbox, "t", "sbx_child", opened).unwrap();
        assert!(open_saved(&sbox, "t", "sbx_child", &child).is_some());
        assert!(open_saved(&sbox, "t", "sbx_parent", &child).is_none());
        assert!(open_saved(&sbox, "t", "sbx_child", &parent).is_none());
    }

    #[test]
    fn a_move_seals_under_the_destination_key() {
        let source = SecretBox::new(&[7; 32]).unwrap();
        let destination = SecretBox::new(&[8; 32]).unwrap();
        let stored = seal_saved(&source, "t", "sbx_a", sample()).unwrap();
        let sent = to_json(&open_saved(&source, "t", "sbx_a", &stored).unwrap());
        let (saved, kept) = rewrap(&destination, "t", "sbx_a", &sent).unwrap();
        assert_eq!(saved.services, sample().services);
        assert!(!kept.contains(CANARY));
        assert!(open_saved(&destination, "t", "sbx_a", &kept).is_some());
        assert!(open_saved(&source, "t", "sbx_a", &kept).is_none());
        assert!(rewrap(&destination, "t", "sbx_a", &stored).is_err());
    }

    #[test]
    fn guesses_protection_for_earlier_saved_states() {
        let mut saved = sample();
        saved.protected = None;
        assert!(guess_protected(&saved));
        saved.services[0].env.clear();
        saved.env = CA_ENV
            .iter()
            .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
            .collect();
        saved.env.insert("GH_TOKEN".into(), "ph_1".into());
        saved.secrets = vec![("gh".into(), "ph_1".into())];
        assert!(!guess_protected(&saved));
        saved.env.insert("MODE".into(), "dev".into());
        assert!(guess_protected(&saved));
    }

    #[test]
    fn no_env_value_is_stored_in_plain() {
        let dir = std::env::temp_dir().join(format!("spawnbox-canary-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("spawnbox.db");
        let db = Db::open(&path).unwrap();
        let sbox = SecretBox::new(&[7; 32]).unwrap();
        let row = |id: &str| db::Sandbox {
            id: id.into(),
            tenant: "t".into(),
            state: state::RUNNING.into(),
            template: BASE_TEMPLATE.into(),
            build: Some("bld_1".into()),
            labels: BTreeMap::new(),
            secrets: Vec::new(),
            egress: Policy::allow_all(),
            created_at: 1,
            expires_at: i64::MAX,
            idle_pause_s: 0,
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
        let own = SandboxEnv {
            env: sample().env,
            services: sample().services,
        };
        let start = db::StartRecord {
            sandbox: "sbx_a".into(),
            tenant: "t".into(),
            template: BASE_TEMPLATE.into(),
            build: "bld_1".into(),
            spec: "{}".into(),
            vcpus: 1,
            memory_mib: 256,
            egress: Policy::allow_all(),
            secrets: Vec::new(),
            volumes: Vec::new(),
            ports: "{}".into(),
            idle_pause_s: 0,
            env: sbox.seal_sandbox_env("t", "sbx_a", &own).unwrap(),
            created_at: 1,
            updated_at: 1,
        };
        db.insert_persistent(&row("sbx_a"), &start, None)
            .unwrap()
            .unwrap();
        let saved = seal_saved(&sbox, "t", "sbx_a", sample()).unwrap();
        db.set_paused("sbx_a", 1, 2, &saved).unwrap();
        db.set_cold("sbx_a", 1).unwrap();
        let opened = db.get_start_record("sbx_a").unwrap().unwrap();
        assert_eq!(sbox.open_sandbox_env("t", "sbx_a", &opened.env), Some(own));
        db.insert_sandbox(&db::Sandbox {
            persistent: false,
            ..row("sbx_b")
        })
        .unwrap()
        .unwrap();
        let child = seal_saved(&sbox, "t", "sbx_b", sample()).unwrap();
        db.set_paused("sbx_b", 1, 2, &child).unwrap();
        db.truncate_log().unwrap();
        for value in [CANARY, "hunter2"] {
            assert!(!crate::reseal::tests::on_disk(&path, value), "{value}");
        }
        drop(db);
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
