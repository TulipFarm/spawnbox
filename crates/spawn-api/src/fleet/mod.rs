pub mod autoscale;
pub mod backups;
pub mod demand;
pub mod edge;
pub mod forward;
pub mod migrate;
pub mod pki;
pub mod primary;
pub mod retire;
pub mod volumes;
pub mod worker;

use std::collections::BTreeMap;
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use serde::{Deserialize, Serialize};

use crate::db;
use crate::events::Event;
use crate::metering::{Key as UsageKey, Totals};
pub use crate::secrets::SecretCopy;
use crate::server::App;
use crate::tenancy::Tenant;

pub const HEARTBEAT_EVERY: Duration = Duration::from_secs(5);
pub const SUSPECT_AFTER_MS: i64 = 15_000;
pub const DOWN_AFTER_MS: i64 = 30_000;
pub const REPORT_ENDED_MS: i64 = 10 * 60_000;
pub const ROUTE_HEADER: &str = "x-spawnbox-route";
pub const NODE_HEADER: &str = "x-spawnbox-node";

pub enum Role {
    Single,
    Primary(Arc<primary::Primary>),
    Worker(Arc<worker::Worker>),
}

static SELF_NODE: OnceLock<String> = OnceLock::new();

pub fn self_node() -> Option<&'static str> {
    SELF_NODE.get().map(String::as_str)
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ReadyTemplate {
    pub key: String,
    pub spec_sha256: String,
    pub vcpus: u8,
    pub memory_mib: u32,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct WarmCount {
    pub template: String,
    pub network: String,
    pub ready: usize,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct Capacity {
    pub free_slots: usize,
    #[serde(default)]
    pub slots: usize,
    pub memory_available_mib: u64,
    #[serde(default)]
    pub memory_total_mib: u64,
    #[serde(default)]
    pub memory_reserved_mib: u64,
    #[serde(default)]
    pub memory_limit_mib: u64,
    #[serde(default)]
    pub memory_pressure: bool,
    pub templates: Vec<ReadyTemplate>,
    #[serde(default)]
    pub building: Vec<ReadyTemplate>,
    pub warm: Vec<WarmCount>,
    #[serde(default)]
    pub fingerprint: String,
    #[serde(default)]
    pub cpu: String,
    #[serde(default)]
    pub backend: String,
    #[serde(default)]
    pub first_starts: bool,
}

impl Capacity {
    pub fn memory_unreserved_mib(&self) -> u64 {
        if self.memory_pressure {
            return 0;
        }
        if self.memory_limit_mib == 0 {
            return u64::MAX;
        }
        self.memory_limit_mib
            .saturating_sub(self.memory_reserved_mib)
    }

    pub fn memory_room_mib(&self) -> u64 {
        self.memory_available_mib.min(self.memory_unreserved_mib())
    }

    pub fn template(&self, key: &str) -> Option<&ReadyTemplate> {
        self.templates.iter().find(|t| t.key == key)
    }

    pub fn warm_ready(&self, template: &str, network: &str) -> usize {
        self.warm
            .iter()
            .filter(|w| w.template == template && w.network == network)
            .map(|w| w.ready)
            .sum()
    }
}

pub type TenantBytes = BTreeMap<String, u64>;

fn elsewhere<'a>(
    asking: Option<&str>,
    primary: Option<&TenantBytes>,
    hosts: impl Iterator<Item = (&'a str, &'a TenantBytes)>,
) -> TenantBytes {
    let mut total = primary.cloned().unwrap_or_default();
    for (tenant, bytes) in hosts
        .filter(|(host, _)| Some(*host) != asking)
        .flat_map(|(_, held)| held)
    {
        let sum = total.entry(tenant.clone()).or_default();
        *sum = sum.saturating_add(*bytes);
    }
    total
}

#[derive(Serialize, Deserialize)]
pub struct Heartbeat {
    pub url: String,
    pub boot: String,
    pub seq: i64,
    pub config_version: u64,
    pub capacity: Capacity,
    pub sandboxes: Vec<db::Sandbox>,
    #[serde(default)]
    pub self_fence: bool,
    #[serde(default)]
    pub fence_after_s: u64,
    #[serde(default)]
    pub version: String,
    #[serde(default)]
    pub snapshots: TenantBytes,
}

#[derive(Serialize, Deserialize)]
pub struct HeartbeatReply {
    pub config_version: u64,
    pub events_after: i64,
    #[serde(default)]
    pub release: Vec<String>,
    #[serde(default)]
    pub stale: Vec<String>,
    #[serde(default)]
    pub snapshots_elsewhere: TenantBytes,
}

#[derive(Serialize, Deserialize)]
pub struct ColdStart {
    pub sandbox: db::Sandbox,
    pub start: db::StartRecord,
    pub env: crate::secretbox::SandboxEnv,
    pub generation: i64,
}

#[derive(Clone, Serialize, Deserialize)]
pub struct EgressCa {
    pub cert_pem: String,
    pub key_pem: String,
}

#[derive(Serialize, Deserialize)]
pub struct JoinRequest {
    pub token: String,
    pub csr_pem: String,
    pub url: String,
    #[serde(default = "worker_kind")]
    pub kind: String,
}

fn worker_kind() -> String {
    db::node_kind::WORKER.to_owned()
}

#[derive(Serialize, Deserialize)]
pub struct JoinReply {
    pub node: String,
    pub cert_pem: String,
    pub ca_pem: String,
}

#[derive(Serialize, Deserialize)]
pub struct ConfigRequest {
    pub held: Vec<String>,
}

#[derive(Clone, Serialize, Deserialize)]
pub struct KeyCopy {
    pub key: db::Key,
    pub hash: String,
}

#[derive(Clone, Serialize, Deserialize)]
pub struct TemplateCopy {
    pub key: String,
    pub spec: String,
    #[serde(default)]
    pub uses: u64,
}

#[derive(Serialize, Deserialize)]
pub struct Config {
    pub version: u64,
    pub tenants: Vec<Tenant>,
    pub keys: Vec<KeyCopy>,
    pub templates: Vec<TemplateCopy>,
    pub secrets: Vec<SecretCopy>,
    #[serde(default)]
    pub gone: Vec<String>,
    #[serde(default)]
    pub session_key: Option<String>,
    #[serde(default)]
    pub edges: Vec<String>,
}

#[derive(Default, Serialize, Deserialize)]
pub struct Routes {
    pub nodes: Vec<(String, String)>,
    pub sandboxes: Vec<(String, String)>,
}

#[derive(Serialize, Deserialize)]
pub struct SecretPush {
    pub secrets: Vec<SecretCopy>,
}

#[derive(Serialize, Deserialize)]
pub struct EventBatch {
    pub events: Vec<Event>,
}

#[derive(Serialize, Deserialize)]
pub struct EventReply {
    pub events_after: i64,
}

#[derive(Serialize, Deserialize)]
pub struct UsageBatch {
    pub rows: Vec<(UsageKey, Totals)>,
}

#[derive(Serialize, Deserialize)]
pub struct SyncReply {
    pub config_version: u64,
}

pub fn build_hash(spec: &str) -> String {
    match serde_json::from_str::<crate::model::TemplateSpec>(spec)
        .and_then(|s| serde_json::to_string(&s.for_build()))
    {
        Ok(json) => sha256_hex(json.as_bytes()),
        Err(_) => sha256_hex(spec.as_bytes()),
    }
}

pub fn sha256_hex(bytes: &[u8]) -> String {
    pki::fingerprint(bytes)
}

pub fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

pub fn unhex(text: &str) -> Option<Vec<u8>> {
    if !text.len().is_multiple_of(2) {
        return None;
    }
    (0..text.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(text.get(i..i + 2)?, 16).ok())
        .collect()
}

pub fn local_capacity(app: &App) -> Capacity {
    let templates = app
        .templates
        .ready_builds()
        .into_iter()
        .filter_map(|(key, build, limits)| {
            let spec = app.db.get_build(&build).ok().flatten()?.spec;
            Some(ReadyTemplate {
                key,
                spec_sha256: build_hash(&spec),
                vcpus: limits.vcpus,
                memory_mib: limits.memory_mib,
            })
        })
        .collect();
    let building = app
        .templates
        .building()
        .into_iter()
        .map(|(key, spec, limits)| ReadyTemplate {
            key,
            spec_sha256: build_hash(&spec),
            vcpus: limits.vcpus,
            memory_mib: limits.memory_mib,
        })
        .collect();
    let (_, _, pools) = app.sandboxes.warm_pools();
    let warm = pools
        .into_iter()
        .filter(|p| p.ready > 0)
        .map(|p| WarmCount {
            template: p.template,
            network: p.network.to_owned(),
            ready: p.ready,
        })
        .collect();
    let (memory_reserved_mib, memory_limit_mib) = app.sandboxes.memory_reserved();
    Capacity {
        free_slots: app.sandboxes.free_slots(),
        slots: app.sandboxes.total_slots(),
        memory_available_mib: memory_available_mib().unwrap_or(0),
        memory_total_mib: memory_total_mib().unwrap_or(0),
        memory_reserved_mib,
        memory_limit_mib,
        memory_pressure: app.sandboxes.under_pressure(),
        templates,
        building,
        warm,
        fingerprint: app.templates.fingerprint().to_owned(),
        cpu: app.templates.cpu().to_owned(),
        backend: app.templates.backend().name().to_owned(),
        first_starts: true,
    }
}

pub fn memory_available_mib() -> Option<u64> {
    meminfo_mib("MemAvailable:")
}

pub fn memory_total_mib() -> Option<u64> {
    meminfo_mib("MemTotal:")
}

fn meminfo_mib(field: &str) -> Option<u64> {
    let info = std::fs::read_to_string("/proc/meminfo").ok()?;
    let line = info.lines().find(|l| l.starts_with(field))?;
    let kib: u64 = line.split_whitespace().nth(1)?.parse().ok()?;
    Some(kib / 1024)
}

pub fn check_node_url(url: &str) -> Result<(), String> {
    let rest = url
        .strip_prefix("https://")
        .ok_or("must start with https://")?;
    let (host, port) = rest.rsplit_once(':').ok_or("must have a port")?;
    let ok_host = !host.is_empty()
        && host
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b'[' | b']' | b':'));
    if !ok_host || port.parse::<u16>().map_or(true, |p| p == 0) {
        return Err("must be https://host:port with no path or user".into());
    }
    Ok(())
}

pub struct Primaries {
    urls: Vec<String>,
    current: std::sync::atomic::AtomicUsize,
}

impl Primaries {
    pub fn parse(text: &str) -> Result<Self, String> {
        let urls: Vec<String> = text.split(',').map(|u| u.trim().to_owned()).collect();
        for url in &urls {
            check_node_url(url).map_err(|e| format!("{url}: {e}"))?;
        }
        Ok(Self {
            urls,
            current: std::sync::atomic::AtomicUsize::new(0),
        })
    }

    pub fn current(&self) -> &str {
        let i = self.current.load(std::sync::atomic::Ordering::Relaxed);
        &self.urls[i % self.urls.len()]
    }

    pub fn unreachable(&self, url: &str) {
        if let Some(i) = self.urls.iter().position(|u| u == url) {
            let next = (i + 1) % self.urls.len();
            let _ = self.current.compare_exchange(
                i,
                next,
                std::sync::atomic::Ordering::Relaxed,
                std::sync::atomic::Ordering::Relaxed,
            );
        }
    }

    pub async fn call<T: Serialize, R: serde::de::DeserializeOwned>(
        &self,
        tls: &Arc<rustls::ClientConfig>,
        path: &str,
        node: Option<&str>,
        body: &T,
    ) -> Result<R, forward::Failure> {
        let mut last = None;
        for _ in 0..self.urls.len() {
            let url = self.current().to_owned();
            match forward::call(Arc::clone(tls), &url, path, node, body).await {
                Err(forward::Failure::Unreachable(error)) => {
                    self.unreachable(&url);
                    last = Some(error);
                }
                result => return result,
            }
        }
        Err(forward::Failure::Unreachable(
            last.unwrap_or_else(|| anyhow::anyhow!("no primary URL")),
        ))
    }
}

impl std::fmt::Display for Primaries {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.urls.join(","))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_heartbeat_from_an_older_worker_has_no_version() {
        let hb: Heartbeat = serde_json::from_value(serde_json::json!({
            "url": "https://10.0.0.2:7443",
            "boot": "b",
            "seq": 1,
            "config_version": 1,
            "capacity": serde_json::to_value(Capacity::default()).unwrap(),
            "sandboxes": [],
        }))
        .unwrap();
        assert_eq!(hb.version, "");
        assert!(hb.snapshots.is_empty());
        let reply: HeartbeatReply = serde_json::from_value(serde_json::json!({
            "config_version": 1,
            "events_after": 0,
        }))
        .unwrap();
        assert!(reply.snapshots_elsewhere.is_empty());
    }

    #[test]
    fn a_host_gets_the_snapshot_bytes_of_the_other_hosts() {
        let bytes = |held: &[(&str, u64)]| -> TenantBytes {
            held.iter().map(|(t, n)| ((*t).to_owned(), *n)).collect()
        };
        let own = bytes(&[("acme", 1)]);
        let a = bytes(&[("acme", 10), ("globex", 5)]);
        let b = bytes(&[("acme", 100)]);
        let hosts = || [("a", &a), ("b", &b)].into_iter();
        assert_eq!(
            elsewhere(Some("a"), Some(&own), hosts()),
            bytes(&[("acme", 101)])
        );
        assert_eq!(
            elsewhere(Some("b"), Some(&own), hosts()),
            bytes(&[("acme", 11), ("globex", 5)])
        );
        assert_eq!(
            elsewhere(None, None, hosts()),
            bytes(&[("acme", 110), ("globex", 5)])
        );
    }

    #[test]
    fn primaries_move_on_when_unreachable() {
        let p = Primaries::parse("https://a:1, https://b:2").unwrap();
        assert_eq!(p.current(), "https://a:1");
        p.unreachable("https://b:2");
        assert_eq!(p.current(), "https://a:1");
        p.unreachable("https://a:1");
        assert_eq!(p.current(), "https://b:2");
        p.unreachable("https://b:2");
        assert_eq!(p.current(), "https://a:1");
        assert!(Primaries::parse("https://a:1,http://b:2").is_err());
    }

    #[test]
    fn hex_round_trips() {
        let bytes = [0u8, 1, 0xab, 0xff];
        assert_eq!(unhex(&hex(&bytes)).unwrap(), bytes);
        assert!(unhex("abc").is_none());
        assert!(unhex("zz").is_none());
    }

    #[test]
    fn node_urls_are_host_and_port_only() {
        assert!(check_node_url("https://10.0.0.5:8443").is_ok());
        assert!(check_node_url("https://node-2.internal:8443").is_ok());
        for bad in [
            "http://10.0.0.5:8443",
            "https://10.0.0.5",
            "https://10.0.0.5:8443/x",
            "https://user@10.0.0.5:8443",
            "https://:8443",
            "https://10.0.0.5:0",
        ] {
            assert!(check_node_url(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn build_hash_ignores_min_warm() {
        let plain = r#"{"name":"py","setup":["true"],"warmup":[],"env":{},"resources":{"vcpus":1,"memory_mib":512,"disk_gib":1}}"#;
        let warm = plain.replace(r#""name":"py","#, r#""name":"py","min_warm":2,"#);
        assert_eq!(build_hash(plain), build_hash(&warm));
        assert_eq!(build_hash(plain), sha256_hex(plain.as_bytes()));
        assert_ne!(
            build_hash(plain),
            build_hash(&plain.replace("true", "false"))
        );
    }
}
