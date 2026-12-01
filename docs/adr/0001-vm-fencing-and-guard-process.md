# ADR-0001: VM Fencing and Guard Process

## Context

In a multi-host Spawnbox fleet, persistent sandboxes can be started on another host after the original host's leader lease or heartbeat expires. If the original host's `spawn-api` process dies (or loses its lease) while its Firecracker VMs or gVisor containers keep running, two hosts could run the same persistent sandbox concurrently and corrupt its volumes or state.

## Decision

1. **Close-on-exec guard pipe and separate process group (`crates/spawn-api/src/guard.rs`)**:
   - `spawn-api` spawns a dedicated guard process before starting any VM.
   - Both ends of the liveness pipe are marked close-on-exec (`FD_CLOEXEC`) so Firecracker, the jailer, and other child processes never inherit the write end; otherwise the guard would never observe EOF when `spawn-api` dies.
   - The guard runs in its own process group and ignores `SIGINT`, `SIGTERM`, and `SIGTTOU` before `exec` so Ctrl-C does not kill the guard before it can clean up VMs, and background logging to a closed terminal does not stop it.
   - If the guard dies unexpectedly while `spawn-api` is alive, `spawn-api` fails safe immediately (like a lost lease) because the fleet's fence guarantee would no longer hold.
2. **Fence-flag ordering (`crates/spawn-api/src/runtime.rs`, `server.rs`)**:
   - `fence_all` sets the fence flag *before* enumerating active sandbox records, so any concurrent `start_cold` or `resume` either has its cgroup killed by the fence pass or observes the flag and aborts.
   - After failover, the new leader waits for the old host's fence time plus safety margin before starting that host's persistent sandboxes elsewhere.
   - A standby taking over serves requests immediately while building its own `base` template (workers handle creates), whereas a brand-new fleet waits for its first `base` build.

## Consequences

- Persistent sandbox volumes and state are protected against split-brain execution across crashes and failovers.
- Guard startup must always precede any VM launch on a host.
