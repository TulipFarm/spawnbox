export interface SpawnboxClientOptions {
  baseUrl: string;
  apiKey?: string;
  maxRetries?: number;
  fetch?: typeof globalThis.fetch;
}

export interface CreateSandboxRequest {
  template: string;
  timeout_s?: number;
  idle_pause_s?: number;
  persistent?: boolean;
  labels?: Record<string, string>;
  env?: Record<string, string>;
  secrets?: string[];
  egress?: Record<string, unknown>;
  volumes?: Array<Record<string, unknown>>;
  services?: Array<Record<string, unknown>>;
  [key: string]: unknown;
}

export interface CreateSandboxOptions {
  idempotencyKey?: string;
}

export interface ListSandboxesOptions {
  labels?: Record<string, string>;
}

export interface SandboxInfo {
  id: string;
  state: string;
  template?: string;
  [key: string]: unknown;
}

export interface ExecRequest {
  cmd: string;
  cwd?: string;
  env?: Record<string, string>;
  user?: string;
  timeout_s?: number;
  stdin?: string;
  no_new_privs?: boolean;
}

export interface ExecResult {
  exit_code: number;
  stdout: string;
  stderr: string;
  timed_out?: boolean;
  [key: string]: unknown;
}

export interface ExecStreamEvent {
  event: string;
  data: unknown;
}

export interface TtySize {
  cols: number;
  rows: number;
}

export interface StartJobRequest {
  id?: string;
  cmd: string;
  cwd?: string;
  env?: Record<string, string>;
  user?: string;
  timeout_s?: number;
  no_new_privs?: boolean;
  tty?: Partial<TtySize>;
}

export interface Job {
  id: string;
  state: "running" | "finished" | "lost";
  exit_code: number | null;
  signal: number | null;
  timed_out: boolean;
  cancelled: boolean;
  started_at: string;
  finished_at: string | null;
  duration_ms: number | null;
  stdout_bytes: number;
  stderr_bytes: number;
  stdout_truncated: boolean;
  stderr_truncated: boolean;
  output_removed: boolean;
  tty: TtySize | null;
}

export interface JobOutputOptions {
  stream?: "stdout" | "stderr";
  offset?: number;
  waitS?: number;
}

export interface JobOutput {
  data: Uint8Array;
  nextOffset: number;
  end: boolean;
  truncated: boolean;
}

export interface GitCloneRequest {
  url: string;
  path?: string;
  branch?: string;
  depth?: number;
  user?: string;
}

export interface CodeRunOptions {
  contextId?: string;
  timeoutS?: number;
}

export interface CodeRunResult {
  context_id?: string;
  stdout: string;
  stderr: string;
  results: Array<Record<string, unknown>>;
  error: unknown;
}

export interface BrowserOptions {
  cdpPort?: number;
  vncPort?: number;
  apiPort?: number;
}

export interface ArchiveSummary {
  path: string;
  entries: number;
  bytes: number;
}

export interface PublishPortRequest {
  port: number;
  access?: "public" | "token" | "private";
}

export interface ForkResponse {
  sandboxes: Sandbox[];
  failed: unknown[];
}

export class CodeInterpreter {
  private readonly sandbox: Sandbox;
  private readonly port: number;

  constructor(sandbox: Sandbox, port = 8888) {
    this.sandbox = sandbox;
    this.port = port;
  }

  async runCode(code: string, options?: CodeRunOptions): Promise<CodeRunResult> {
    const payload = JSON.stringify({
      code,
      context_id: options?.contextId ?? "default",
      timeout_s: options?.timeoutS ?? 30,
    });
    const res = await this.sandbox.exec({
      cmd: `curl -sfS -X POST http://127.0.0.1:${this.port}/exec -H 'Content-Type: application/json' --data-binary @-`,
      stdin: payload,
      timeout_s: Math.ceil((options?.timeoutS ?? 30) + 15),
    });
    if (res.exit_code !== 0) {
      throw new Error(`code-interpreter failed (exit ${res.exit_code}): ${res.stderr}`);
    }
    return JSON.parse(res.stdout) as CodeRunResult;
  }

  async interrupt(contextId = "default"): Promise<Record<string, unknown>> {
    const res = await this.sandbox.exec({
      cmd: `curl -sfS -X POST http://127.0.0.1:${this.port}/interrupt -H 'Content-Type: application/json' --data-binary @-`,
      stdin: JSON.stringify({ context_id: contextId }),
    });
    return JSON.parse(res.stdout) as Record<string, unknown>;
  }

  async restart(contextId = "default"): Promise<Record<string, unknown>> {
    const res = await this.sandbox.exec({
      cmd: `curl -sfS -X POST http://127.0.0.1:${this.port}/restart -H 'Content-Type: application/json' --data-binary @-`,
      stdin: JSON.stringify({ context_id: contextId }),
    });
    return JSON.parse(res.stdout) as Record<string, unknown>;
  }
}

export class SandboxBrowser {
  private readonly sandbox: Sandbox;
  private readonly cdpPort: number;
  private readonly vncPort: number;
  private readonly apiPort: number;

  constructor(sandbox: Sandbox, options?: BrowserOptions) {
    this.sandbox = sandbox;
    this.cdpPort = options?.cdpPort ?? 9222;
    this.vncPort = options?.vncPort ?? 6080;
    this.apiPort = options?.apiPort ?? 6081;
  }

  async cdpUrl(access: "public" | "token" | "private" = "token"): Promise<Record<string, unknown>> {
    const published = await this.sandbox.publishPort({ port: this.cdpPort, access });
    const url = typeof published.url === "string" ? published.url : "";
    const wsUrl = url.startsWith("https://")
      ? `wss://${url.slice("https://".length)}`
      : url.startsWith("http://")
        ? `ws://${url.slice("http://".length)}`
        : url;
    return { ...published, ws_url: wsUrl };
  }

  liveViewUrl(access: "public" | "token" | "private" = "token"): Promise<Record<string, unknown>> {
    return this.sandbox.publishPort({ port: this.vncPort, access });
  }

  async screenshot(): Promise<{ format: string; base64: string }> {
    const res = await this.sandbox.exec({
      cmd: `curl -sfS http://127.0.0.1:${this.apiPort}/screenshot`,
    });
    return JSON.parse(res.stdout) as { format: string; base64: string };
  }

  private async postAction(path: string, body: Record<string, unknown>): Promise<Record<string, unknown>> {
    const res = await this.sandbox.exec({
      cmd: `curl -sfS -X POST http://127.0.0.1:${this.apiPort}${path} -H 'Content-Type: application/json' --data-binary @-`,
      stdin: JSON.stringify(body),
    });
    return JSON.parse(res.stdout) as Record<string, unknown>;
  }

  click(x: number, y: number, button = 1): Promise<Record<string, unknown>> {
    return this.postAction("/click", { x, y, button });
  }

  doubleClick(x: number, y: number): Promise<Record<string, unknown>> {
    return this.postAction("/double_click", { x, y });
  }

  move(x: number, y: number): Promise<Record<string, unknown>> {
    return this.postAction("/move", { x, y });
  }

  type(text: string, delayMs = 12): Promise<Record<string, unknown>> {
    return this.postAction("/type", { text, delay_ms: delayMs });
  }

  key(key: string): Promise<Record<string, unknown>> {
    return this.postAction("/key", { key });
  }

  scroll(deltaY: number): Promise<Record<string, unknown>> {
    return this.postAction("/scroll", { delta_y: deltaY });
  }
}

export interface VolumeBackup {
  id: string;
  volume: string;
  volume_id: string;
  tenant: string;
  size_gib: number;
  backend: string;
  state: "creating" | "ready" | "failed";
  stored_bytes: number;
  error: string | null;
  created_at: string;
  finished_at: string | null;
}

export class SpawnboxError extends Error {
  readonly status: number;
  readonly body: string;

  constructor(status: number, body: string, message?: string) {
    super(message ?? `Spawnbox API error (${status}): ${body}`);
    this.name = "SpawnboxError";
    this.status = status;
    this.body = body;
  }
}

export class Sandbox {
  readonly id: string;
  readonly info: SandboxInfo;
  private readonly client: SpawnboxClient;

  constructor(client: SpawnboxClient, info: SandboxInfo) {
    this.client = client;
    this.id = info.id;
    this.info = info;
  }

  exec(request: ExecRequest): Promise<ExecResult> {
    return this.client.exec(this.id, request);
  }

  execStream(request: ExecRequest): AsyncGenerator<ExecStreamEvent> {
    return this.client.execStream(this.id, request);
  }

  startJob(request: StartJobRequest): Promise<Job> {
    return this.client.startJob(this.id, request);
  }

  listJobs(): Promise<Job[]> {
    return this.client.listJobs(this.id);
  }

  getJob(jobId: string): Promise<Job | null> {
    return this.client.getJob(this.id, jobId);
  }

  cancelJob(jobId: string): Promise<Job> {
    return this.client.cancelJob(this.id, jobId);
  }

  jobOutput(jobId: string, options?: JobOutputOptions): Promise<JobOutput> {
    return this.client.jobOutput(this.id, jobId, options);
  }

  codeInterpreter(port = 8888): CodeInterpreter {
    return new CodeInterpreter(this, port);
  }

  browser(options?: BrowserOptions): SandboxBrowser {
    return new SandboxBrowser(this, options);
  }

  readFile(path: string): Promise<Uint8Array> {
    return this.client.readFile(this.id, path);
  }

  async readTextFile(path: string): Promise<string> {
    const bytes = await this.readFile(path);
    return new TextDecoder().decode(bytes);
  }

  writeFile(path: string, content: string | Uint8Array): Promise<void> {
    return this.client.writeFile(this.id, path, content);
  }

  listFiles(path: string): Promise<unknown> {
    return this.client.listFiles(this.id, path);
  }

  deleteFile(path: string): Promise<void> {
    return this.client.deleteFile(this.id, path);
  }

  uploadArchive(path: string, tarZst: Uint8Array, user?: string): Promise<ArchiveSummary> {
    return this.client.uploadArchive(this.id, path, tarZst, user);
  }

  downloadArchive(path: string, user?: string): Promise<Uint8Array> {
    return this.client.downloadArchive(this.id, path, user);
  }

  fork(options?: { count?: number }): Promise<ForkResponse> {
    return this.client.forkSandbox(this.id, options);
  }

  snapshot(name: string): Promise<Record<string, unknown>> {
    return this.client.snapshotSandbox(this.id, name);
  }

  pause(): Promise<SandboxInfo> {
    return this.client.pauseSandbox(this.id);
  }

  resume(): Promise<SandboxInfo> {
    return this.client.resumeSandbox(this.id);
  }

  publishPort(request: PublishPortRequest): Promise<Record<string, unknown>> {
    return this.client.publishPort(this.id, request);
  }

  listPorts(): Promise<Record<string, unknown>> {
    return this.client.listPorts(this.id);
  }

  unpublishPort(port: number): Promise<boolean> {
    return this.client.unpublishPort(this.id, port);
  }

  portReady(port: number, waitS?: number): Promise<boolean> {
    return this.client.portReady(this.id, port, waitS);
  }

  listServices(): Promise<Record<string, unknown>> {
    return this.client.listServices(this.id);
  }

  restartService(name: string): Promise<void> {
    return this.client.restartService(this.id, name);
  }

  serviceLogs(name: string): Promise<string> {
    return this.client.serviceLogs(this.id, name);
  }

  gitClone(request: GitCloneRequest): Promise<Record<string, unknown>> {
    return this.client.gitClone(this.id, request);
  }

  events(params?: { limit?: number }): Promise<Record<string, unknown>> {
    return this.client.sandboxEvents(this.id, params);
  }

  delete(): Promise<boolean> {
    return this.client.deleteSandbox(this.id);
  }
}

export class SpawnboxClient {
  private readonly baseUrl: string;
  private readonly apiKey: string;
  private readonly maxRetries: number;
  private readonly fetchImpl: typeof globalThis.fetch;

  constructor(options: SpawnboxClientOptions) {
    this.baseUrl = options.baseUrl.replace(/\/+$/, "");
    this.apiKey = options.apiKey ?? "";
    this.maxRetries = options.maxRetries ?? 2;
    this.fetchImpl = options.fetch ?? globalThis.fetch;
  }

  async createSandbox(
    request: CreateSandboxRequest,
    options: CreateSandboxOptions = {},
  ): Promise<Sandbox> {
    const info = await this.requestJson<SandboxInfo>(
      "POST",
      "/v1/sandboxes",
      request,
      options.idempotencyKey === undefined
        ? undefined
        : { "idempotency-key": options.idempotencyKey },
    );
    return new Sandbox(this, info);
  }

  async getSandbox(sandboxId: string): Promise<SandboxInfo | null> {
    const res = await this.rawRequest("GET", `/v1/sandboxes/${encodeURIComponent(sandboxId)}`);
    if (res.status === 404) {
      return null;
    }
    return this.parseJson<SandboxInfo>(res);
  }

  async listSandboxes(options: ListSandboxesOptions = {}): Promise<SandboxInfo[]> {
    const query = new URLSearchParams(
      Object.entries(options.labels ?? {}).map(([key, value]) => ["label", `${key}=${value}`]),
    ).toString();
    const data = await this.requestJson<SandboxInfo[] | { sandboxes?: SandboxInfo[] }>(
      "GET",
      query ? `/v1/sandboxes?${query}` : "/v1/sandboxes",
    );
    return Array.isArray(data) ? data : (data.sandboxes ?? []);
  }

  async deleteSandbox(sandboxId: string): Promise<boolean> {
    const res = await this.rawRequest("DELETE", `/v1/sandboxes/${encodeURIComponent(sandboxId)}`);
    if (res.status === 404) {
      return false;
    }
    if (!res.ok) {
      throw new SpawnboxError(res.status, await res.text());
    }
    return true;
  }

  exec(sandboxId: string, request: ExecRequest): Promise<ExecResult> {
    return this.requestJson<ExecResult>(
      "POST",
      `/v1/sandboxes/${encodeURIComponent(sandboxId)}/exec`,
      request,
    );
  }

  async *execStream(sandboxId: string, request: ExecRequest): AsyncGenerator<ExecStreamEvent> {
    const encoded = new TextEncoder().encode(JSON.stringify(request));
    const res = await this.rawRequest(
      "POST",
      `/v1/sandboxes/${encodeURIComponent(sandboxId)}/exec`,
      encoded,
      "application/json",
      { accept: "text/event-stream" },
    );
    if (!res.ok) {
      throw new SpawnboxError(res.status, await res.text());
    }
    if (!res.body) {
      return;
    }
    const reader = res.body.getReader();
    const decoder = new TextDecoder();
    let buffer = "";
    let eventName = "message";
    const dataLines: string[] = [];
    while (true) {
      const { value, done } = await reader.read();
      if (done) {
        break;
      }
      buffer += decoder.decode(value, { stream: true });
      const lines = buffer.split("\n");
      buffer = lines.pop() ?? "";
      for (const rawLine of lines) {
        const line = rawLine.replace(/\r$/, "");
        if (line === "") {
          if (dataLines.length > 0) {
            const rawData = dataLines.join("\n");
            let parsed: unknown = rawData;
            try {
              parsed = JSON.parse(rawData);
            } catch {
              parsed = rawData;
            }
            yield { event: eventName, data: parsed };
            dataLines.length = 0;
            eventName = "message";
          }
          continue;
        }
        if (line.startsWith("event:")) {
          eventName = line.slice(6).trim();
        } else if (line.startsWith("data:")) {
          dataLines.push(line.slice(5).trimStart());
        }
      }
    }
    if (dataLines.length > 0) {
      const rawData = dataLines.join("\n");
      let parsed: unknown = rawData;
      try {
        parsed = JSON.parse(rawData);
      } catch {
        parsed = rawData;
      }
      yield { event: eventName, data: parsed };
    }
  }

  startJob(sandboxId: string, request: StartJobRequest): Promise<Job> {
    const id = request.id ?? `job_${crypto.randomUUID().replaceAll("-", "")}`;
    return this.requestJson<Job>("POST", this.jobsPath(sandboxId), { ...request, id });
  }

  async listJobs(sandboxId: string): Promise<Job[]> {
    const data = await this.requestJson<{ jobs?: Job[] }>("GET", this.jobsPath(sandboxId));
    return data.jobs ?? [];
  }

  async getJob(sandboxId: string, jobId: string): Promise<Job | null> {
    const res = await this.rawRequest("GET", this.jobPath(sandboxId, jobId));
    if (res.status === 404) {
      return null;
    }
    return this.parseJson<Job>(res);
  }

  cancelJob(sandboxId: string, jobId: string): Promise<Job> {
    return this.requestJson<Job>("POST", `${this.jobPath(sandboxId, jobId)}:cancel`);
  }

  async jobOutput(
    sandboxId: string,
    jobId: string,
    options: JobOutputOptions = {},
  ): Promise<JobOutput> {
    const query = new URLSearchParams({
      stream: options.stream ?? "stdout",
      offset: String(options.offset ?? 0),
      wait_s: String(options.waitS ?? 0),
    }).toString();
    const res = await this.rawRequest("GET", `${this.jobPath(sandboxId, jobId)}/output?${query}`);
    if (!res.ok) {
      throw new SpawnboxError(res.status, await res.text());
    }
    return {
      data: new Uint8Array(await res.arrayBuffer()),
      nextOffset: Number(res.headers.get("x-spawnbox-next-offset")),
      end: res.headers.get("x-spawnbox-output-end") === "true",
      truncated: res.headers.get("x-spawnbox-output-truncated") === "true",
    };
  }

  private jobsPath(sandboxId: string): string {
    return `/v1/sandboxes/${encodeURIComponent(sandboxId)}/jobs`;
  }

  private jobPath(sandboxId: string, jobId: string): string {
    return `${this.jobsPath(sandboxId)}/${encodeURIComponent(jobId)}`;
  }

  async readFile(sandboxId: string, path: string): Promise<Uint8Array> {
    const query = new URLSearchParams({ path }).toString();
    const res = await this.rawRequest(
      "GET",
      `/v1/sandboxes/${encodeURIComponent(sandboxId)}/files?${query}`,
    );
    if (!res.ok) {
      throw new SpawnboxError(res.status, await res.text());
    }
    return new Uint8Array(await res.arrayBuffer());
  }

  async writeFile(sandboxId: string, path: string, content: string | Uint8Array): Promise<void> {
    const query = new URLSearchParams({ path }).toString();
    const body = typeof content === "string" ? new TextEncoder().encode(content) : content;
    const res = await this.rawRequest(
      "PUT",
      `/v1/sandboxes/${encodeURIComponent(sandboxId)}/files?${query}`,
      body,
      "application/octet-stream",
    );
    if (!res.ok) {
      throw new SpawnboxError(res.status, await res.text());
    }
  }

  listFiles(sandboxId: string, path: string): Promise<unknown> {
    const query = new URLSearchParams({ path }).toString();
    return this.requestJson<unknown>(
      "GET",
      `/v1/sandboxes/${encodeURIComponent(sandboxId)}/files?${query}`,
    );
  }

  async deleteFile(sandboxId: string, path: string): Promise<void> {
    const query = new URLSearchParams({ path }).toString();
    const res = await this.rawRequest(
      "DELETE",
      `/v1/sandboxes/${encodeURIComponent(sandboxId)}/files?${query}`,
    );
    if (!res.ok && res.status !== 404) {
      throw new SpawnboxError(res.status, await res.text());
    }
  }

  async uploadArchive(
    sandboxId: string,
    path: string,
    tarZst: Uint8Array,
    user?: string,
  ): Promise<ArchiveSummary> {
    const params = new URLSearchParams({ path });
    if (user) {
      params.set("user", user);
    }
    const res = await this.rawRequest(
      "PUT",
      `/v1/sandboxes/${encodeURIComponent(sandboxId)}/files:archive?${params.toString()}`,
      tarZst,
      "application/zstd",
    );
    return this.parseJson<ArchiveSummary>(res);
  }

  async downloadArchive(sandboxId: string, path: string, user?: string): Promise<Uint8Array> {
    const params = new URLSearchParams({ path });
    if (user) {
      params.set("user", user);
    }
    const res = await this.rawRequest(
      "GET",
      `/v1/sandboxes/${encodeURIComponent(sandboxId)}/files:archive?${params.toString()}`,
    );
    if (!res.ok) {
      throw new SpawnboxError(res.status, await res.text());
    }
    return new Uint8Array(await res.arrayBuffer());
  }

  async forkSandbox(sandboxId: string, options?: { count?: number }): Promise<ForkResponse> {
    const raw = await this.requestJson<{ sandboxes?: SandboxInfo[]; failed?: unknown[] }>(
      "POST",
      `/v1/sandboxes/${encodeURIComponent(sandboxId)}:fork`,
      options ?? {},
    );
    return {
      sandboxes: (raw.sandboxes ?? []).map((info) => new Sandbox(this, info)),
      failed: raw.failed ?? [],
    };
  }

  pauseSandbox(sandboxId: string): Promise<SandboxInfo> {
    return this.requestJson<SandboxInfo>(
      "POST",
      `/v1/sandboxes/${encodeURIComponent(sandboxId)}:pause`,
      {},
    );
  }

  resumeSandbox(sandboxId: string): Promise<SandboxInfo> {
    return this.requestJson<SandboxInfo>(
      "POST",
      `/v1/sandboxes/${encodeURIComponent(sandboxId)}:resume`,
      {},
    );
  }

  publishPort(sandboxId: string, request: PublishPortRequest): Promise<Record<string, unknown>> {
    return this.requestJson<Record<string, unknown>>(
      "POST",
      `/v1/sandboxes/${encodeURIComponent(sandboxId)}/ports`,
      request,
    );
  }

  listPorts(sandboxId: string): Promise<Record<string, unknown>> {
    return this.requestJson<Record<string, unknown>>(
      "GET",
      `/v1/sandboxes/${encodeURIComponent(sandboxId)}/ports`,
    );
  }

  async unpublishPort(sandboxId: string, port: number): Promise<boolean> {
    const res = await this.rawRequest(
      "DELETE",
      `/v1/sandboxes/${encodeURIComponent(sandboxId)}/ports/${port}`,
    );
    if (res.status === 404) {
      return false;
    }
    if (!res.ok) {
      throw new SpawnboxError(res.status, await res.text());
    }
    return true;
  }

  async portReady(sandboxId: string, port: number, waitS?: number): Promise<boolean> {
    const query = waitS === undefined ? "" : `?wait_s=${waitS}`;
    const res = await this.rawRequest(
      "GET",
      `/v1/sandboxes/${encodeURIComponent(sandboxId)}/ports/${port}/ready${query}`,
    );
    if (res.status === 503 || res.status === 404) {
      return false;
    }
    if (!res.ok) {
      throw new SpawnboxError(res.status, await res.text());
    }
    return true;
  }

  snapshotSandbox(sandboxId: string, name: string): Promise<Record<string, unknown>> {
    return this.requestJson<Record<string, unknown>>(
      "POST",
      `/v1/sandboxes/${encodeURIComponent(sandboxId)}:snapshot`,
      { name },
    );
  }

  listServices(sandboxId: string): Promise<Record<string, unknown>> {
    return this.requestJson<Record<string, unknown>>(
      "GET",
      `/v1/sandboxes/${encodeURIComponent(sandboxId)}/services`,
    );
  }

  async restartService(sandboxId: string, name: string): Promise<void> {
    const res = await this.rawRequest(
      "POST",
      `/v1/sandboxes/${encodeURIComponent(sandboxId)}/services/${encodeURIComponent(name)}:restart`,
    );
    if (!res.ok) {
      throw new SpawnboxError(res.status, await res.text());
    }
  }

  async serviceLogs(sandboxId: string, name: string): Promise<string> {
    const res = await this.rawRequest(
      "GET",
      `/v1/sandboxes/${encodeURIComponent(sandboxId)}/services/${encodeURIComponent(name)}/logs`,
    );
    if (!res.ok) {
      throw new SpawnboxError(res.status, await res.text());
    }
    return res.text();
  }

  gitClone(sandboxId: string, request: GitCloneRequest): Promise<Record<string, unknown>> {
    return this.requestJson<Record<string, unknown>>(
      "POST",
      `/v1/sandboxes/${encodeURIComponent(sandboxId)}/git:clone`,
      request,
    );
  }

  sandboxEvents(sandboxId: string, params?: { limit?: number }): Promise<Record<string, unknown>> {
    const query = params?.limit === undefined ? "" : `?limit=${params.limit}`;
    return this.requestJson<Record<string, unknown>>(
      "GET",
      `/v1/sandboxes/${encodeURIComponent(sandboxId)}/events${query}`,
    );
  }

  listEvents(params?: { limit?: number }): Promise<Record<string, unknown>> {
    const query = params?.limit === undefined ? "" : `?limit=${params.limit}`;
    return this.requestJson<Record<string, unknown>>("GET", `/v1/events${query}`);
  }

  createVolume(
    name: string,
    sizeGib?: number,
    options?: { fromBackup?: string },
  ): Promise<Record<string, unknown>> {
    const payload: Record<string, unknown> = { name };
    if (sizeGib !== undefined) {
      payload.size_gib = sizeGib;
    }
    if (options?.fromBackup !== undefined) {
      payload.from_backup = options.fromBackup;
    }
    return this.requestJson<Record<string, unknown>>("POST", "/v1/volumes", payload);
  }

  createVolumeBackup(name: string): Promise<VolumeBackup> {
    return this.requestJson<VolumeBackup>(
      "POST",
      `/v1/volumes/${encodeURIComponent(name)}/backups`,
    );
  }

  listVolumeBackups(name: string): Promise<{ backups: VolumeBackup[] }> {
    return this.requestJson<{ backups: VolumeBackup[] }>(
      "GET",
      `/v1/volumes/${encodeURIComponent(name)}/backups`,
    );
  }

  async getVolumeBackup(name: string, backupId: string): Promise<VolumeBackup | null> {
    const res = await this.rawRequest(
      "GET",
      `/v1/volumes/${encodeURIComponent(name)}/backups/${encodeURIComponent(backupId)}`,
    );
    if (res.status === 404) {
      return null;
    }
    return this.parseJson<VolumeBackup>(res);
  }

  async deleteVolumeBackup(name: string, backupId: string): Promise<boolean> {
    const res = await this.rawRequest(
      "DELETE",
      `/v1/volumes/${encodeURIComponent(name)}/backups/${encodeURIComponent(backupId)}`,
    );
    if (res.status === 404) {
      return false;
    }
    if (!res.ok) {
      throw new SpawnboxError(res.status, await res.text());
    }
    return true;
  }

  restoreVolume(name: string, backupId: string): Promise<Record<string, unknown>> {
    return this.requestJson<Record<string, unknown>>(
      "POST",
      `/v1/volumes/${encodeURIComponent(name)}:restore`,
      { backup: backupId },
    );
  }

  listVolumes(): Promise<unknown> {
    return this.requestJson<unknown>("GET", "/v1/volumes");
  }

  async getVolume(name: string): Promise<Record<string, unknown> | null> {
    const res = await this.rawRequest("GET", `/v1/volumes/${encodeURIComponent(name)}`);
    if (res.status === 404) {
      return null;
    }
    return this.parseJson<Record<string, unknown>>(res);
  }

  async deleteVolume(name: string): Promise<boolean> {
    const res = await this.rawRequest("DELETE", `/v1/volumes/${encodeURIComponent(name)}`);
    if (res.status === 404) {
      return false;
    }
    if (!res.ok) {
      throw new SpawnboxError(res.status, await res.text());
    }
    return true;
  }

  listTemplates(): Promise<unknown> {
    return this.requestJson<unknown>("GET", "/v1/templates");
  }

  async getTemplate(name: string): Promise<Record<string, unknown> | null> {
    const res = await this.rawRequest("GET", `/v1/templates/${encodeURIComponent(name)}`);
    if (res.status === 404) {
      return null;
    }
    return this.parseJson<Record<string, unknown>>(res);
  }

  putTemplate(spec: Record<string, unknown>): Promise<Record<string, unknown>> {
    return this.requestJson<Record<string, unknown>>("POST", "/v1/templates", spec);
  }

  async deleteTemplate(name: string): Promise<boolean> {
    const res = await this.rawRequest("DELETE", `/v1/templates/${encodeURIComponent(name)}`);
    if (res.status === 404) {
      return false;
    }
    if (!res.ok) {
      throw new SpawnboxError(res.status, await res.text());
    }
    return true;
  }

  listSecrets(): Promise<unknown> {
    return this.requestJson<unknown>("GET", "/v1/secrets");
  }

  upsertSecret(spec: Record<string, unknown>): Promise<Record<string, unknown>> {
    return this.requestJson<Record<string, unknown>>("POST", "/v1/secrets", spec);
  }

  async deleteSecret(name: string): Promise<boolean> {
    const res = await this.rawRequest("DELETE", `/v1/secrets/${encodeURIComponent(name)}`);
    if (res.status === 404) {
      return false;
    }
    if (!res.ok) {
      throw new SpawnboxError(res.status, await res.text());
    }
    return true;
  }

  private async requestJson<T>(
    method: string,
    path: string,
    body?: unknown,
    extraHeaders?: Record<string, string>,
  ): Promise<T> {
    const encoded = body === undefined ? undefined : new TextEncoder().encode(JSON.stringify(body));
    const res = await this.rawRequest(
      method,
      path,
      encoded,
      body === undefined ? undefined : "application/json",
      extraHeaders,
    );
    return this.parseJson<T>(res);
  }

  private async parseJson<T>(res: Response): Promise<T> {
    const text = await res.text();
    if (!res.ok) {
      throw new SpawnboxError(res.status, text);
    }
    return text.length === 0 ? ({} as T) : (JSON.parse(text) as T);
  }

  private async rawRequest(
    method: string,
    path: string,
    body?: Uint8Array,
    contentType?: string,
    extraHeaders?: Record<string, string>,
  ): Promise<Response> {
    const url = `${this.baseUrl}${path}`;
    const headers: Record<string, string> = { ...extraHeaders };
    if (this.apiKey) {
      headers.authorization = `Bearer ${this.apiKey}`;
    }
    if (contentType) {
      headers["content-type"] = contentType;
    }

    let attempt = 0;
    while (true) {
      const res = await this.fetchImpl(url, {
        method,
        headers,
        body: body ? new Uint8Array(body) : undefined,
      });
      if (
        (res.status === 429 || res.status === 502 || res.status === 503 || res.status === 504) &&
        attempt < this.maxRetries
      ) {
        attempt += 1;
        await new Promise((resolve) => setTimeout(resolve, 100 * attempt));
        continue;
      }
      return res;
    }
  }
}
