# ADR-0002: Firecracker Snapshot Paging, Storage Layout, and gVisor Parity

## Context

Spawnbox restores sandboxes from template snapshots and supports pausing, resuming, and forking microVMs across Firecracker (default on KVM hosts) and gVisor (fallback on non-KVM hosts). Several kernel, ext4, cgroup, and userfaultfd behaviors are subtle and easy to regress.

## Decision

1. **Fixed guest drive order and sparse-friendly ext4 (`crates/spawn-node/src/node.rs`, `volume.rs`, `crates/spawn-guest/src/init.rs`, `volumes.rs`)**:
   - Firecracker attaches drives in a fixed order so the guest sees `vda` (base disk), `vdb` (writable disk), `vdc`–`vdj` (volume slots), and `vdk` (layer).
   - Writable disks and volumes are mounted with `noinit_itable` so the kernel's background inode-table zeroing thread does not write across the whole sparse file and bloat clone disk copies.
   - Read-only volumes cannot replay an ext4 journal; layers frozen clean before snapshot have no journal to replay.
   - `/dev/shm` is sized large enough for Chromium (which crashes under the default small `/dev/shm`).
2. **Kernel boot flags and balloon reclamation (`crates/spawn-node/src/node.rs`, `firecracker.rs`)**:
   - Guest kernel boots with `haltpoll` enabled (Linux only auto-enables it for hosts advertising dedicated vCPUs, which Firecracker does not) and transparent huge pages for memory-heavy workloads.
   - The virtio-balloon device returns freed guest pages to the host and is preserved across snapshots so restored clones inherit it.
   - `prctl` settings set in `pre_exec` are preserved across jailer fork/exec on Linux 6.7+, and vCPU threads are pinned after Firecracker spawns them.
3. **Userfaultfd lazy paging and pause flush (`crates/spawn-node/src/uffd.rs`, `diff.rs`, `node.rs`)**:
   - Huge pages are never backed by a file and are always served through the UFFD pager; huge-page zero ranges are copied one page at a time.
   - When the guest balloon returns pages, the kernel refuses `UFFDIO_COPY` until the remove event is drained from the uffd descriptor; balloon-freed pages read as zeros.
   - During pause, `lift_memory_max` temporarily raises the cgroup memory limit while vCPUs are stopped (so the guest cannot allocate) and memory flush is deferred (`flush_later`) after the pause API returns, while disk move happens last to commit the pause.
   - Memory diffs overwrite the sandbox's own prior memory file in place, but copy when the memory is shared with a template.
4. **gVisor backend parity (`crates/spawn-node/src/gvisor.rs`, `crates/spawn-guest/src/agent.rs`)**:
   - Every gVisor container mounts all volume slots so checkpoints restore with arbitrary volume bindings.
   - gVisor's cgroup memory limit equals the sandbox RAM directly (no separate VMM overhead cap).
   - gVisor shares the host clock and entropy source, so restored clones do not require VMGenID reseeding.

## Consequences

- Snapshot restores stay fast and sparse without hidden background disk bloat or UFFD deadlocks.
- Both Firecracker and gVisor preserve consistent volume, memory, and clone semantics.
