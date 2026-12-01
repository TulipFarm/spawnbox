# ADR-0003: Egress Proxy Host Binding, Secret Isolation, and Preview Security

## Context

Sandboxes execute untrusted code and must never obtain raw secret values, bypass egress allow/deny policies via DNS/SNI spoofing, or steal preview session cookies.

## Decision

1. **Policy-checked name equals dial target (`crates/spawn-egress/src/proxy.rs`)**:
   - The hostname checked against the egress policy (from TLS SNI or HTTP `Host`) must be the exact name the proxy dials, preventing a sandbox from sending an allowed hostname to an attacker-controlled IP.
   - In deny-list mode, every port requires a resolvable/identifiable hostname so unnamed raw-IP connections cannot reach a denied host.
2. **Write-only placeholder secrets and fleet scoping (`crates/spawn-egress/src/secrets.rs`, `crates/spawn-api/src/fleet/primary.rs`, `model.rs`, `server.rs`)**:
   - Sandboxes only receive opaque placeholder strings in their environment; the host egress proxy swaps placeholders for real secret values in outbound headers during TLS interception.
   - Updating a secret's allowed hosts cannot add new hosts without re-supplying the secret value (removing hosts is allowed), preventing a caller from redirecting an existing stored secret to a new destination.
   - Workers only receive secret values attached to their own sandboxes or template pulls, never arbitrary keys.
   - Every host in a fleet shares the primary's egress CA so running/paused sandboxes can migrate between hosts without breaking TLS trust.
   - Template setup steps receive no secrets.
3. **Preview cookie stripping and wake ordering (`crates/spawn-api/src/preview.rs`, `server.rs`)**:
   - The preview session cookie is stripped on every port before forwarding so sandbox applications never observe a visitor's session token.
   - Authorization checks execute before waking a paused or cold sandbox so unauthorized requests cannot trigger VM wakes.
   - Percent-encoded sandbox IDs are rejected before tenant authorization checks so an encoded ID cannot bypass routing checks while decoding in handlers.

## Consequences

- Compromised code inside a sandbox cannot exfiltrate secret values, spoof allowed destinations, or harvest preview cookies.
- Multi-host migration preserves transparent TLS interception without guest CA re-provisioning.
