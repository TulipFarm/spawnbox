use std::net::Ipv4Addr;

use spawn_egress::{Attached, Egress, Mode, Policy, Registration, policy::strictest};
use spawn_node::net::NetMode;
use spawn_node::netplan::link_addresses;

pub struct Network {
    pub proxy: Egress,
    pub policy: Policy,
    pub ca_pem: String,
}

pub const CA_ENV: [(&str, &str); 4] = [
    ("SSL_CERT_FILE", BUNDLE),
    ("REQUESTS_CA_BUNDLE", BUNDLE),
    ("NODE_EXTRA_CA_CERTS", BUNDLE),
    ("CURL_CA_BUNDLE", BUNDLE),
];
const BUNDLE: &str = "/etc/ssl/certs/ca-certificates.crt";

impl Network {
    pub fn mode(&self, policies: &[Policy]) -> NetMode {
        net_mode(&self.policy, policies)
    }

    pub fn rates(&self, policies: &[Policy]) -> (Option<u32>, Option<u32>) {
        spawn_egress::policy::rates(std::iter::once(&self.policy).chain(policies))
    }

    pub fn register(
        &self,
        index: u32,
        sandbox: &str,
        tenant: Option<&str>,
        policies: Vec<Policy>,
        secrets: Vec<Attached>,
    ) {
        if let Some(addr) = source(index) {
            self.proxy.register(
                addr,
                Registration {
                    sandbox: sandbox.to_owned(),
                    tenant: tenant.map(str::to_owned),
                    policies,
                    secrets,
                },
            );
        }
    }

    pub fn unregister(&self, index: u32) {
        if let Some(addr) = source(index) {
            self.proxy.unregister(addr);
        }
    }
}

fn net_mode(server: &Policy, policies: &[Policy]) -> NetMode {
    let all = || std::iter::once(server).chain(policies);
    let mode = all().fold(server.mode, |mode, policy| strictest(mode, policy.mode));
    match mode {
        Mode::AllowAll if all().any(|p| !p.deny.is_empty()) => NetMode::Restricted,
        Mode::AllowAll => NetMode::Open,
        Mode::Allowlist => NetMode::Restricted,
        Mode::DenyAll => NetMode::Closed,
    }
}

fn source(index: u32) -> Option<Ipv4Addr> {
    link_addresses(index).map(|(_, ns)| ns)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn policy(json: &str) -> Policy {
        let mut p: Policy = serde_json::from_str(json).unwrap();
        p.check().unwrap();
        p
    }

    #[test]
    fn a_deny_list_forwards_only_tcp_and_dns() {
        let open = Policy::allow_all();
        let deny = policy(r#"{"mode":"allow_all","deny":["example.com"]}"#);
        assert_eq!(net_mode(&open, &[]), NetMode::Open);
        assert_eq!(net_mode(&open, std::slice::from_ref(&open)), NetMode::Open);
        assert_eq!(
            net_mode(&open, std::slice::from_ref(&deny)),
            NetMode::Restricted
        );
        assert_eq!(
            net_mode(&deny, std::slice::from_ref(&open)),
            NetMode::Restricted
        );
        let closed = policy(r#"{"mode":"deny_all"}"#);
        assert_eq!(net_mode(&deny, &[closed]), NetMode::Closed);
    }
}
