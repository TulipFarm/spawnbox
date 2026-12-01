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
  env?: Record<string, string>;
  secrets?: string[];
  egress?: Record<string, unknown>;
  volumes?: Array<Record<string, unknown>>;
  [key: string]: unknown;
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
}

export interface ExecResult {
  exit_code: number;
  stdout: string;
  stderr: string;
  timed_out?: boolean;
  [key: string]: unknown;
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

  pause(): Promise<SandboxInfo> {
    return this.client.pauseSandbox(this.id);
  }

  resume(): Promise<SandboxInfo> {
    return this.client.resumeSandbox(this.id);
  }

  publishPort(request: PublishPortRequest): Promise<Record<string, unknown>> {
    return this.client.publishPort(this.id, request);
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

  async createSandbox(request: CreateSandboxRequest): Promise<Sandbox> {
    const info = await this.requestJson<SandboxInfo>("POST", "/v1/sandboxes", request);
    return new Sandbox(this, info);
  }

  async getSandbox(sandboxId: string): Promise<SandboxInfo | null> {
    const res = await this.rawRequest("GET", `/v1/sandboxes/${encodeURIComponent(sandboxId)}`);
    if (res.status === 404) {
      return null;
    }
    return this.parseJson<SandboxInfo>(res);
  }

  async listSandboxes(): Promise<SandboxInfo[]> {
    const data = await this.requestJson<SandboxInfo[] | { sandboxes?: SandboxInfo[] }>(
      "GET",
      "/v1/sandboxes",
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

  listTemplates(): Promise<unknown> {
    return this.requestJson<unknown>("GET", "/v1/templates");
  }

  putTemplate(spec: Record<string, unknown>): Promise<Record<string, unknown>> {
    return this.requestJson<Record<string, unknown>>("POST", "/v1/templates", spec);
  }

  upsertSecret(spec: Record<string, unknown>): Promise<Record<string, unknown>> {
    return this.requestJson<Record<string, unknown>>("POST", "/v1/secrets", spec);
  }

  private async requestJson<T>(method: string, path: string, body?: unknown): Promise<T> {
    const encoded = body === undefined ? undefined : new TextEncoder().encode(JSON.stringify(body));
    const res = await this.rawRequest(
      method,
      path,
      encoded,
      body === undefined ? undefined : "application/json",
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
  ): Promise<Response> {
    const url = `${this.baseUrl}${path}`;
    const headers: Record<string, string> = {};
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
        body: body ? Buffer.from(body) : undefined,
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
