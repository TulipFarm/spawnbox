# @tulipfarm/spawnbox

Official zero-dependency TypeScript/JavaScript SDK for the self-hosted [Spawnbox](https://github.com/TulipFarm/spawnbox) microVM sandbox runtime.

## Requirements

- Node.js `>= 20` (ESM package using native `fetch` and Web Streams; zero runtime dependencies)
- A running [Spawnbox](https://github.com/TulipFarm/spawnbox) server

## Install

```sh
npm install @tulipfarm/spawnbox
```

```sh
pnpm add @tulipfarm/spawnbox
```

## Quick start

```ts
import { SpawnboxClient } from "@tulipfarm/spawnbox";

const client = new SpawnboxClient({
  baseUrl: process.env.SPAWNBOX_URL ?? "http://127.0.0.1:8080",
  apiKey: process.env.SPAWNBOX_API_KEY,
});

const sandbox = await client.createSandbox({ template: "python-3.12" });
try {
  const result = await sandbox.exec({
    cmd: "python3 -c 'print(6 * 7)'",
    no_new_privs: true,
  });
  console.log(result.stdout);

  for await (const event of sandbox.execStream({
    cmd: "for i in 1 2 3; do echo $i; done",
  })) {
    console.log(event.event, event.data);
  }
} finally {
  await sandbox.delete();
}
```

## Configuration & environment variables

`SpawnboxClient` accepts a `SpawnboxClientOptions` object:

| Option | Type | Default | Description |
| --- | --- | --- | --- |
| `baseUrl` | `string` | Required | Base URL of the Spawnbox API server (trailing slashes are stripped) |
| `apiKey` | `string` | `""` | Bearer token sent in the `Authorization` header when non-empty |
| `maxRetries` | `number` | `2` | Retries on HTTP `429`, `502`, `503`, and `504` with `100ms * attempt` backoff |
| `fetch` | `typeof globalThis.fetch` | `globalThis.fetch` | Custom `fetch` implementation for testing or custom transports |

The SDK does not read environment variables automatically; pass `SPAWNBOX_URL` and `SPAWNBOX_API_KEY` from `process.env` as shown in the quick start.

## API reference

### Sandboxes

`SpawnboxClient` methods:

| Method | Returns | Description |
| --- | --- | --- |
| `createSandbox(request: CreateSandboxRequest, options?: { idempotencyKey?: string })` | `Promise<Sandbox>` | Create a sandbox and wrap it in a `Sandbox` handle. A repeat with the same `idempotencyKey` and request gives the same sandbox |
| `getSandbox(sandboxId)` | `Promise<SandboxInfo \| null>` | Fetch sandbox metadata, or `null` if not found (`404`) |
| `listSandboxes(options?: { labels?: Record<string, string> })` | `Promise<SandboxInfo[]>` | List visible sandboxes, or only those that have all of `labels` |
| `deleteSandbox(sandboxId)` | `Promise<boolean>` | Delete a sandbox (`false` if `404`, `true` otherwise) |
| `forkSandbox(sandboxId, options?)` | `Promise<ForkResponse>` | Fork a sandbox (`options?: { count?: number }`) |
| `snapshotSandbox(sandboxId, name)` | `Promise<Record<string, unknown>>` | Save a sandbox snapshot as a named template |
| `pauseSandbox(sandboxId)` | `Promise<SandboxInfo>` | Pause a running sandbox |
| `resumeSandbox(sandboxId)` | `Promise<SandboxInfo>` | Resume a paused sandbox |

`CreateSandboxRequest` fields: `template` (required), `timeout_s`, `idle_pause_s`, `persistent`, `labels`, `env`, `secrets`, `egress`, `volumes`, `services`, plus any additional server fields.

`Sandbox` exposes `id`, `info`, and bound shortcuts: `fork(options?)`, `snapshot(name)`, `pause()`, `resume()`, and `delete()`.

```ts
const forked = await sandbox.fork({ count: 2 });
await sandbox.snapshot("my-checkpoint");
await sandbox.pause();
await sandbox.resume();
```

### Command execution & streaming

| Method | Returns | Description |
| --- | --- | --- |
| `exec(sandboxId, request)` / `sandbox.exec(request)` | `Promise<ExecResult>` | Run a command and return `{ exit_code, stdout, stderr, timed_out? }` |
| `execStream(sandboxId, request)` / `sandbox.execStream(request)` | `AsyncGenerator<ExecStreamEvent>` | Stream command output over SSE (`{ event, data }`) |

`ExecRequest` fields: `cmd` (required), `cwd`, `env`, `user`, `timeout_s`, `stdin`, `no_new_privs`.

```ts
const res = await sandbox.exec({
  cmd: "cat",
  stdin: "hello from stdin\n",
  cwd: "/workspace",
  env: { FOO: "bar" },
  timeout_s: 30,
  no_new_privs: true,
});

for await (const ev of sandbox.execStream({ cmd: "seq 1 5" })) {
  console.log(ev.event, ev.data);
}
```

### Background jobs

| Method | Returns | Description |
| --- | --- | --- |
| `startJob(sandboxId, request)` / `sandbox.startJob(request)` | `Promise<Job>` | Start a command in the background. A repeat with the same `id` and fields gives the same job. Without `id`, the SDK makes one |
| `listJobs(sandboxId)` / `sandbox.listJobs()` | `Promise<Job[]>` | List the jobs, the oldest first |
| `getJob(sandboxId, jobId)` / `sandbox.getJob(jobId)` | `Promise<Job \| null>` | Get a job, or `null` if `404`. `state` is `running`, `finished` or `lost` |
| `cancelJob(sandboxId, jobId)` / `sandbox.cancelJob(jobId)` | `Promise<Job>` | Stop a job |
| `jobOutput(sandboxId, jobId, options?)` / `sandbox.jobOutput(jobId, options?)` | `Promise<JobOutput>` | Read up to 1 MiB of output (`{ data, nextOffset, end, truncated }`). Options: `stream`, `offset` and `waitS`, the seconds to wait for output |

`StartJobRequest` fields: `cmd` (required), `id`, `cwd`, `env`, `user`, `timeout_s`, `no_new_privs`, `tty`. `tty: { cols: 120, rows: 40 }` runs the command on a terminal.

```ts
const job = await sandbox.startJob({ cmd: "make test", timeout_s: 7200 });
const decoder = new TextDecoder();
let offset = 0;
for (let end = false; !end; ) {
  const out = await sandbox.jobOutput(job.id, { offset, waitS: 30 });
  process.stdout.write(decoder.decode(out.data, { stream: true }));
  offset = out.nextOffset;
  end = out.end;
}
console.log((await sandbox.getJob(job.id))?.exit_code);
```

### Files & archives

| Method | Returns | Description |
| --- | --- | --- |
| `readFile(sandboxId, path)` / `sandbox.readFile(path)` | `Promise<Uint8Array>` | Read raw file bytes |
| `sandbox.readTextFile(path)` | `Promise<string>` | Read a UTF-8 text file |
| `writeFile(sandboxId, path, content)` / `sandbox.writeFile(path, content)` | `Promise<void>` | Write a `string` or `Uint8Array` |
| `listFiles(sandboxId, path)` / `sandbox.listFiles(path)` | `Promise<unknown>` | List entries at `path` |
| `deleteFile(sandboxId, path)` / `sandbox.deleteFile(path)` | `Promise<void>` | Delete a file (`404` succeeds silently) |
| `uploadArchive(sandboxId, path, tarZst, user?)` / `sandbox.uploadArchive(path, tarZst, user?)` | `Promise<ArchiveSummary>` | Extract a `.tar.zst` archive at `path` (`{ path, entries, bytes }`) |
| `downloadArchive(sandboxId, path, user?)` / `sandbox.downloadArchive(path, user?)` | `Promise<Uint8Array>` | Download a `.tar.zst` archive of `path` |

```ts
await sandbox.writeFile("/workspace/hello.txt", "hello world\n");
const text = await sandbox.readTextFile("/workspace/hello.txt");
const entries = await sandbox.listFiles("/workspace");
const archive = await sandbox.downloadArchive("/workspace");
await sandbox.deleteFile("/workspace/hello.txt");
```

### Ports, services, git & events

| Method | Returns | Description |
| --- | --- | --- |
| `publishPort(sandboxId, request)` / `sandbox.publishPort(request)` | `Promise<Record<string, unknown>>` | Publish a port (`{ port, access?: "public" \| "token" \| "private" }`) |
| `listPorts(sandboxId)` / `sandbox.listPorts()` | `Promise<Record<string, unknown>>` | List published ports |
| `unpublishPort(sandboxId, port)` / `sandbox.unpublishPort(port)` | `Promise<boolean>` | Unpublish a port (`false` if `404`) |
| `portReady(sandboxId, port, waitS?)` / `sandbox.portReady(port, waitS?)` | `Promise<boolean>` | Check or wait for port readiness (`false` on `404`/`503`) |
| `listServices(sandboxId)` / `sandbox.listServices()` | `Promise<Record<string, unknown>>` | List managed services |
| `restartService(sandboxId, name)` / `sandbox.restartService(name)` | `Promise<void>` | Restart a service |
| `serviceLogs(sandboxId, name)` / `sandbox.serviceLogs(name)` | `Promise<string>` | Read service logs as text |
| `gitClone(sandboxId, request)` / `sandbox.gitClone(request)` | `Promise<Record<string, unknown>>` | Clone a repository (`{ url, path?, branch?, depth?, user? }`) |
| `sandboxEvents(sandboxId, params?)` / `sandbox.events(params?)` | `Promise<Record<string, unknown>>` | Fetch sandbox events (`params?: { limit?: number }`) |
| `listEvents(params?)` | `Promise<Record<string, unknown>>` | Fetch workspace events (`params?: { limit?: number }`) |

```ts
await sandbox.gitClone({
  url: "https://github.com/TulipFarm/spawnbox.git",
  path: "/workspace/spawnbox",
  depth: 1,
});
const ready = await sandbox.portReady(3000, 10);
if (ready) {
  const published = await sandbox.publishPort({ port: 3000, access: "token" });
  console.log(published.url);
}
```

### Volumes, templates & secrets

| Method | Returns | Description |
| --- | --- | --- |
| `createVolume(name, sizeGib?, { fromBackup? })` | `Promise<Record<string, unknown>>` | Create a persistent volume, empty or from a backup |
| `listVolumes()` | `Promise<unknown>` | List volumes |
| `getVolume(name)` | `Promise<Record<string, unknown> \| null>` | Get a volume, or `null` if `404` |
| `deleteVolume(name)` | `Promise<boolean>` | Delete a volume (`false` if `404`) |
| `createVolumeBackup(name)` | `Promise<VolumeBackup>` | Start a backup. Poll `getVolumeBackup` until `state` is `ready` or `failed` |
| `listVolumeBackups(name)` | `Promise<{ backups: VolumeBackup[] }>` | List the backups, the newest first |
| `getVolumeBackup(name, backupId)` | `Promise<VolumeBackup \| null>` | Get a backup, or `null` if `404` |
| `deleteVolumeBackup(name, backupId)` | `Promise<boolean>` | Delete a backup (`false` if `404`) |
| `restoreVolume(name, backupId)` | `Promise<Record<string, unknown>>` | Replace the content of a volume. Poll `getVolume` until `state` is `ready` |
| `listTemplates()` | `Promise<unknown>` | List templates |
| `getTemplate(name)` | `Promise<Record<string, unknown> \| null>` | Get a template, or `null` if `404` |
| `putTemplate(spec)` | `Promise<Record<string, unknown>>` | Create or update a template |
| `deleteTemplate(name)` | `Promise<boolean>` | Delete a template (`false` if `404`) |
| `listSecrets()` | `Promise<unknown>` | List secrets |
| `upsertSecret(spec)` | `Promise<Record<string, unknown>>` | Create or update a secret |
| `deleteSecret(name)` | `Promise<boolean>` | Delete a secret (`false` if `404`) |

```ts
await client.createVolume("workspace-cache", 10);
await client.putTemplate({ name: "python-custom", base: "python-3.12" });
await client.upsertSecret({ name: "API_TOKEN", value: "secret" });
```

### CodeInterpreter & SandboxBrowser helpers

- `sandbox.codeInterpreter(port = 8888)` returns a `CodeInterpreter` with `runCode(code, { contextId?, timeoutS? })`, `interrupt(contextId = "default")`, and `restart(contextId = "default")`.
- `sandbox.browser({ cdpPort = 9222, vncPort = 6080, apiPort = 6081 })` returns a `SandboxBrowser` with `cdpUrl(access = "token")`, `liveViewUrl(access = "token")`, `screenshot()`, `click(x, y, button = 1)`, `doubleClick(x, y)`, `move(x, y)`, `type(text, delayMs = 12)`, `key(key)`, and `scroll(deltaY)`.

```ts
const ci = await client.createSandbox({ template: "code-interpreter" });
try {
  const interpreter = ci.codeInterpreter();
  const run = await interpreter.runCode("x = 41\nprint(x + 1)", {
    contextId: "session-1",
    timeoutS: 30,
  });
  console.log(run.stdout);
  await interpreter.restart("session-1");
} finally {
  await ci.delete();
}

const browserSb = await client.createSandbox({ template: "browser-computer-use" });
try {
  const browser = browserSb.browser();
  const cdp = await browser.cdpUrl("token");
  const live = await browser.liveViewUrl("token");
  const shot = await browser.screenshot();
  await browser.click(640, 360);
  await browser.type("https://spawnbox.tulipfarm.ai");
  await browser.key("Return");
  console.log(cdp.ws_url, live.url, shot.format);
} finally {
  await browserSb.delete();
}
```

## Error handling

Non-2xx API responses throw `SpawnboxError` (except `404` on `get*`/`delete*`/`unpublishPort`/`deleteFile` and `404`/`503` on `portReady`, which map to `null`, `false`, or `void`). `CodeInterpreter.runCode` throws an `Error` if the underlying `exec` exits non-zero.

```ts
import { SpawnboxError } from "@tulipfarm/spawnbox";

try {
  await client.createSandbox({ template: "does-not-exist" });
} catch (err) {
  if (err instanceof SpawnboxError) {
    console.error(err.status, err.body);
  }
}
```

## License

[MIT](https://github.com/TulipFarm/spawnbox/blob/main/LICENSE)

---

## More from TulipFarm

<p align="center">
  <a href="https://tulipfarm.ai">
    <picture>
      <source media="(prefers-color-scheme: dark)" srcset="https://tulipfarm.ai/banners/tulipfarm-readme-footer-dark.svg" />
      <img src="https://tulipfarm.ai/banners/tulipfarm-readme-footer.svg" alt="TulipFarm — Build and run business operations with agents" width="100%" />
    </picture>
  </a>
</p>

| Project | Description |
| --- | --- |
| [**TulipFarm**](https://github.com/TulipFarm/tulipfarm) | Open-source workspace for business operations with agents, records, knowledge & workflows |
| [**Spawnbox**](https://github.com/TulipFarm/spawnbox) | Self-hosted microVM sandboxes (Firecracker & gVisor) for AI agents, written in Rust |
| [**Huntsman**](https://github.com/TulipFarm/huntsman) | Self-hosted Go + Lightpanda web scraper with Firecrawl-compatible API & MCP server |
| [**Keep**](https://github.com/TulipFarm/keep) | Open-source memory and knowledge server for AI agents, written in Rust |
| [**Sprõut**](https://github.com/TulipFarm/sprout) | Accessible React 19 + Base UI + Tailwind CSS 4 component library |
