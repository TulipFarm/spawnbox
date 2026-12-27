# Configuration and Troubleshooting

## Configuration

To change a setting:

1. On the host, open the settings file:

   ```sh
   sudo nano /etc/spawnbox/spawnbox.env
   ```

2. Add the flags to the `SPAWNBOX_ARGS` line.
3. Save the file.
4. Restart the service:

   ```sh
   sudo systemctl restart spawnbox
   ```

> **CAUTION:** A restart deletes running sandboxes. Paused sandboxes stay.
> Running persistent sandboxes pause, or become `cold`.

To see all the flags, type `/opt/spawnbox/bin/spawn-api serve --help`.

| Flag | Default | Function |
| --- | --- | --- |
| `--backend` | `auto` | `firecracker`, `gvisor` or `auto`. `auto` uses Firecracker if `/dev/kvm` opens, and gVisor if it does not. Refer to [Firecracker or gVisor](#firecracker-or-gvisor). |
| `--listen` | `127.0.0.1:8080` | API address |
| `--tls-cert`, `--tls-key` | None | HTTPS for the API (PEM files). Spawnbox reads the files again when they change. |
| `--preview-listen` | `127.0.0.1:8081` | Preview proxy address |
| `--preview-url` | `http://{label}.localhost:8081` | URL pattern for previews |
| `--preview-tls-cert`, `--preview-tls-key` | None | HTTPS for previews, usually a wildcard certificate |
| `--data-dir` | `/var/lib/spawnbox` | Database, builds, paused sandboxes and logs |
| `--max-sandboxes` | 50 | Maximum number of sandboxes that run at the same time |
| `--memory-overcommit-pct` | 150 | Percent of host memory that the `memory_mib` of running sandboxes can add up to. Over 100 fits more sandboxes that do not use all their memory. 100 means the host never gives out more memory than it has. |
| `--vcpus`, `--memory-mib`, `--upper-disk-gib` | 2, 1024, 20 | Size of `base`, and the default size for templates |
| `--max-timeout-s` | 86400 | Maximum `timeout_s` of a sandbox |
| `--memory-pressure-pct` | 10 | Pause idle sandboxes to disk and refuse new ones when free host memory is below this percent, or processes wait for memory (PSI) this percent of the time. `0` turns it off. |
| `--ksm` | off | Let the kernel merge equal memory pages across Firecracker VMs. Saves memory when sandboxes run the same programs, but a sandbox can learn what another holds by timing its writes. Use it only when all sandboxes trust each other. Needs Linux 6.7 or later. |
| `--pin-vcpus` | `on` | Keep each Firecracker vCPU on one host CPU. A VM's vCPUs share one L3 cache while it has free CPUs, and VMs go to the least used L3 caches, so they do not share a link to memory. Firecracker's disk and network threads run on any CPU. vCPUs that move between CPUs lose their caches: on a 96-core bare-metal host, a Node.js allocation benchmark took 25 to 45% longer unpinned. Under nested virtualization they can also crash (`KVM_EXIT_FAIL_ENTRY` in the sandbox log) once many VMs share each CPU. One L3 has one link to memory, so a VM's memory bandwidth is that of one L3 (on the same host, STREAM fell from about 140 to 53 GB/s). `auto` pins only when the host is itself a VM; `off` never pins, which lets the kernel spread a VM over L3 caches and move busy vCPUs to idle CPUs. |
| `--disk-io-engine` | `sync` | Firecracker's disk IO engine. `async` is opt-in and uses Firecracker's io_uring engine, which Firecracker marks as a developer preview. It needs Linux 5.10.51 or later. Snapshots keep the engine they were made with, so a change makes all builds outdated: Spawnbox builds the templates again at the next start, and snapshot templates can no longer be used. Paused sandboxes keep their engine. |
| `--huge-pages` | off | Back Firecracker sandboxes' memory with 2 MiB pages from the host's hugetlbfs pool, so the guest maps memory with 512 times fewer entries. Memory heavy work gets faster: on a 96-core bare-metal host, a Better-Auth typecheck took 10% less time, its build 7% less and its `pnpm install` 28% less. Set the pool aside first, for example `sysctl vm.nr_hugepages=40960` for 80 GiB; that memory is then used for nothing else. Each sandbox takes its whole `memory_mib` from the pool when it starts, and once the pool is full, sandboxes use normal pages. Its memory is copied in from the snapshot in the background, and before that wherever the guest touches it first. Pausing it saves all its memory, not only what changed. |
| `--idle-pause-s` | 600 | Pause a sandbox after this time without requests. `0` means never. |
| `--paused-retention-s` | 604800 | Delete paused sandboxes after this time. Persistent sandboxes are kept. |
| `--shutdown-pause-s` | 30 | On SIGTERM, time for running persistent sandboxes to pause. The ones that do not pause in this time stop and become `cold`. |
| `--forward-listen` | None | Address of the [forward listener](#forward-requests-from-a-gateway) for your gateway. Off if not set. |
| `--forward-tls-cert`, `--forward-tls-key` | None | HTTPS for the forward listener |
| `--forward-max-wakes`, `--forward-wake-queue-s` | 8, 10 | Wakes from forwarded requests that run at once, and how long a request waits for one. The tenant quota `concurrent_wakes` limits the part of one tenant. |
| `--forward-max-in-flight` | 1024 | Forwarded and preview requests in flight for one sandbox |
| `--forward-max-response-s` | 600 | Longest `X-Spawnbox-Timeout-Ms` a gateway can ask for, in seconds |
| `--endpoint-propagation-s` | 2 | After an endpoint switch, the time before the old target starts to drain |
| `--max-builds` | 2 | Maximum number of template builds at the same time |
| `--egress-policy` | `{"mode":"allow_all"}` | Network policy for all sandboxes |
| `--dns` | `1.1.1.1` | DNS server that the DNS forwarder sends queries to |
| `--dns-port` | 15053 | Host port (UDP and TCP) of the DNS forwarder. Only sandboxes can connect to it. |
| `--secrets-key-file` | `<data-dir>/secrets.key` | Key that encrypts secrets |
| `--allow-unreadable-env` | Off | Start even if the secrets key cannot read the stored env of some sandboxes. Spawnbox leaves those sandboxes as they are. It does not help with a different key: the egress CA key and stored secrets need the right one. |
| `--database-url` | None | Keep the state in this Postgres database, not in SQLite. Primaries on the same database fail over. You can also use `SPAWNBOX_DATABASE_URL`. Refer to [Keep the API up when the primary stops](#keep-the-api-up-when-the-primary-stops). |
| `--database-ca-file` | None | PEM CA certificates for the TLS certificate of the database |
| `--import-sqlite` | None | On the first start, copy this SQLite database into the empty Postgres database |
| `--events-retention-s` | 604800 | Time to keep events. `0` means always. |
| `--events-output-bytes` | 65536 | Bytes of output kept in `exec.finished` |
| `--warm-pool-memory-pct` | 10 | Percent of host memory for warm VMs. `0` turns warm pools off. |
| `--warm-pool-min` | 1 | Minimum number of warm VMs for `base` |
| `--build-store` | None | Object store for template builds and [volume backups](api-reference.md#volume-backups): `s3://bucket/prefix` or `file:///path`. Refer to [Keep builds in an object store](#keep-builds-in-an-object-store). |
| `--build-cache-gib` | 0 | Maximum disk for builds on the host. `0` means no limit. Needs `--build-store`. |
| `--otlp-endpoint` | None | OpenTelemetry collector for events and traces. You can also use `OTEL_EXPORTER_OTLP_ENDPOINT`. |
| `--metrics-listen` | None | Address for Prometheus metrics at `/metrics`, for example `127.0.0.1:9464`. It has no authentication. Refer to [See metrics in Prometheus](#see-metrics-in-prometheus). |
| `--fleet-listen` | None | Make this host a primary. Workers connect to this address. Refer to [Use more than one host](#use-more-than-one-host). |
| `--primary` | None | Make this host a worker of the primary at this URL, for example `https://10.0.0.1:7443`. For primaries that fail over, give each URL, separated by commas. |
| `--node-listen` | None | Worker: address for requests from the primary |
| `--advertise` | None | Worker: URL of `--node-listen` for the primary, for example `https://10.0.0.2:7444` |
| `--join-token` | None | Worker: token from `POST /v1/nodes/tokens`. You can also use `SPAWNBOX_JOIN_TOKEN`. Necessary only for the first start. |
| `--primary-ca-sha256` | None | Worker: `ca_sha256` from the same response. Necessary only for the first start. |
| `--self-fence` | Off | Worker: stop persistent VMs after `--fence-after-s` without the primary. Use it on every worker. A leader always stops them when it loses its lease. Refer to [Fence lost hosts](#fence-lost-hosts). |
| `--fence-after-s` | 60 | Seconds without the primary before a worker with `--self-fence` stops its persistent VMs. A new leader waits this time plus `--fence-margin-s` before the old leader's persistent sandboxes become `cold`. |
| `--fence-margin-s` | 30 | Primary: seconds added to the fence time of a worker before its persistent sandboxes become `cold` |
| `--persistent-placement` | `primary` | Primary: where the first VM of a new persistent sandbox starts. `primary`, or `any` for a worker that has a build of its template, else the primary |
| `--autoscale-hook` | None | Primary: program (absolute path) or webhook URL that adds and removes workers. Refer to [Add and remove workers automatically](#add-and-remove-workers-automatically). |
| `--autoscale-secret` | None | Key to sign webhook requests. You can also use `SPAWNBOX_AUTOSCALE_SECRET`. |
| `--autoscale-min-workers` | 0 | Minimum number of workers |
| `--autoscale-max-workers` | 10 | Maximum number of workers |
| `--autoscale-up-pct` | 70 | Add a worker when the load is above this percent |
| `--autoscale-up-after-s` | 120 | Seconds the load must stay high |
| `--autoscale-down-pct` | 30 | Remove a worker when the load is below this percent |
| `--autoscale-down-after-s` | 1200 | Seconds the load must stay low |
| `--autoscale-worker-warmup-s` | 180 | Maximum seconds to wait for a newly joined worker to report ready templates before scaling again (`0` disables) |

To show previews on the internet:

1. Point a wildcard DNS name, for example `*.preview.example.com`, to the
   host.
2. Add these flags:
   `--preview-listen 0.0.0.0:8081 --preview-url https://{label}.preview.example.com`.
3. Keep `--listen` on `127.0.0.1`, or use `--tls-cert` and `--tls-key`.

Use a registrable domain only for previews, such as
`*.example-preview.com`, not a name under the domain of your own site.
An app in a sandbox can set cookies for its parent domains. Under your
own domain, it could set cookies that your site reads. Previews of
different sandboxes can also set cookies for each other. To stop that,
add the preview domain to the [Public Suffix List](https://publicsuffix.org/).

## Troubleshooting

Type these commands on the host.

| Problem | Cause | Action |
| --- | --- | --- |
| The log shows `sandboxes run in gvisor`, but you want Firecracker | Spawnbox cannot open `/dev/kvm` | Type `spawnbox doctor`. Use a bare-metal server, or turn on nested virtualization. |
| Spawnbox does not start, and the log shows `--backend firecracker needs /dev/kvm` | You set `--backend firecracker` on a host without KVM | Remove `--backend firecracker`, or use a host with KVM. |
| A create gives `503 no_capacity` with `the memory of this host is reserved by other sandboxes` | The running sandboxes reserve `--memory-overcommit-pct` of the host memory | Delete or pause sandboxes, add a worker, or use smaller templates. |
| A create gives `503 no_capacity` with `this host is short of memory` | Free host memory is below `--memory-pressure-pct`; the host is pausing idle sandboxes | Wait and try again, add a worker, or give the sandboxes less memory. |
| A create gives `503 no_capacity` for a `microvm-only` tenant | No Firecracker host has space | Add a Firecracker host, or set `isolation` of the tenant to `any`. |
| The installer stops with `only Debian and Ubuntu are supported` | Wrong operating system | Use Ubuntu 22.04 or later, or Debian 12 or later. |
| `curl .../healthz` shows `Connection refused` | The service is not running | Type `sudo systemctl status spawnbox`. Then read the log with `sudo journalctl -u spawnbox -n 50`. |
| A request gives `401 unauthorized` | The key is wrong or missing | Make sure that `$A` contains `Authorization: Bearer` and your full key. |
| A request gives `429 quota_exceeded` | The tenant is at a quota limit | Delete or pause sandboxes, or increase the quota with `PATCH /v1/tenants/{id}`. |
| A create request gives `409` | The template build is not ready | Wait until `latest_build.state` is `ready`. |
| A snapshot gives `409 protected_env` | The sandbox was created with `env` values, which the template would show | Use secrets for the values, or create the sandbox without `env`. |
| The server stops at start with `cannot read the stored env of ...` | `secrets.key` is not the key that encrypted them, or their rows are damaged | Put back the earlier `secrets.key`, or set `--secrets-key-file`, and restart. If the key is right, add `--allow-unreadable-env` to start without those sandboxes; they stay as they are. |
| You are not sure that `secrets.key` reads the database, for example after you moved or restored it | | Stop the server and type `sudo /opt/spawnbox/bin/spawn-api check-data` (add `--database-url` for Postgres). It decrypts each secret, sandbox env and CA key, and tells which ones fail. |
| `spawnbox-backup.service` fails | The passphrase file is missing, the target cannot be written, `pg_dump` is older than the database server, or the backup ran longer than its 4-hour limit (`TimeoutStartSec`) | Read `sudo journalctl -u spawnbox-backup`. Refer to [Back up and restore](#back-up-and-restore). |
| The server stops at start with `downgrades are not supported` | An earlier release runs on a database that a newer release changed | Install the newer release again, or restore the backup from before the upgrade. |
| A move gives `no host has the same backend, kernel, base disk, Firecracker or runsc, egress CA and CPU model` | The hosts have different backends, files or CPUs | Compare `fingerprint`, `backend` and `cpu` in `GET /v1/nodes`. Sandboxes cannot move between Firecracker and gVisor hosts. Copy `/opt/spawnbox/vmlinux` and `/opt/spawnbox/rootfs.ext4` from the primary to the worker, then restart the worker. |
| A request gives `503 node_unreachable` | The worker that runs the sandbox does not answer | On the primary, look at the worker with `GET /v1/nodes`. On the worker, type `sudo systemctl status spawnbox`. |
| A request for a persistent sandbox gives `503 node_unreachable` for a long time | Its worker is `down`, and no proof says that its VM is stopped | Bring the worker back, or stop its machine and call `POST /v1/nodes/{id}:fenced`. Refer to [Fence lost hosts](#fence-lost-hosts). |
| A request for a cold sandbox gives `503 volume_unavailable` | The only copy of its volume is on a host that is `down` | Bring the host back. |
| A request for a cold sandbox gives `503 rebuilding` | This host is building the sandbox's template spec again, because it cannot use the recorded build | Try again in a minute. Refer to [Upgrades and old builds](#upgrades-and-old-builds). |
| A request gives `503 sandbox_cold` | The sandbox's worker found it `cold`, and the primary did not learn it in time to start it again | Try again. Refer to [Upgrades and old builds](#upgrades-and-old-builds). |
| A request for a cold sandbox gives `409 build_failed` | The sandbox's template spec cannot be built on this host now, for example a setup command fails | Read the error. Fix what the setup needs, such as network access, then try again after 5 minutes. |
| A worker stops with `the join token is unknown, used or expired` | The token was used or is older than one hour | Make a new token on the primary. |
| A worker log shows `not a node of this fleet` | The worker was removed | Remove `/var/lib/spawnbox/fleet/worker/` and add the worker again with a new token. |

To check the host in more detail, type this command:

```sh
spawnbox doctor
```

`doctor` checks cgroup v2, and shows the backend that the host uses:
Firecracker if KVM operates, or gVisor if it does not. Exit code `0`
means that no check failed.

`doctor` also gives `WARN` when `--data-dir` (default `/var/lib/spawnbox`)
is not on a dm-crypt or LUKS disk. Memory files and disks of sandboxes are
not encrypted. On AWS, the encryption of an EBS volume cannot be seen from
the instance, so `doctor` says that it cannot tell. Check the volume in
the EC2 console. Instance store disks are encrypted by AWS.

To remove Spawnbox, type `sudo /opt/spawnbox/install.sh --uninstall`. This
keeps your data. To remove the data too, type
`sudo /opt/spawnbox/install.sh --purge`.

