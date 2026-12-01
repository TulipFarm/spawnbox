import assert from "node:assert/strict";
import http from "node:http";
import test from "node:test";

import { SpawnboxClient, SpawnboxError } from "../src/index.ts";

async function withMockServer(
  handler: (req: http.IncomingMessage, body: Buffer, res: http.ServerResponse) => void,
  fn: (baseUrl: string) => Promise<void>,
): Promise<void> {
  const server = http.createServer((req, res) => {
    const chunks: Buffer[] = [];
    req.on("data", (c) => chunks.push(c));
    req.on("end", () => handler(req, Buffer.concat(chunks), res));
  });
  await new Promise<void>((resolve) => server.listen(0, "127.0.0.1", resolve));
  const address = server.address();
  if (!address || typeof address === "string") {
    throw new Error("unexpected server address");
  }
  try {
    await fn(`http://127.0.0.1:${address.port}`);
  } finally {
    server.close();
  }
}

test("createSandbox, exec, files, archive, fork, and delete", async () => {
  const seen: Array<{ method?: string; url?: string; auth?: string }> = [];

  await withMockServer(
    (req, body, res) => {
      seen.push({ method: req.method, url: req.url, auth: req.headers.authorization });
      if (req.method === "POST" && req.url === "/v1/sandboxes") {
        res.writeHead(201, { "content-type": "application/json" });
        res.end(JSON.stringify({ id: "sbx_123", state: "running" }));
        return;
      }
      if (req.method === "POST" && req.url === "/v1/sandboxes/sbx_123/exec") {
        res.writeHead(200, { "content-type": "application/json" });
        res.end(JSON.stringify({ exit_code: 0, stdout: "ok\n", stderr: "" }));
        return;
      }
      if (req.method === "PUT" && req.url === "/v1/sandboxes/sbx_123/files:archive?path=%2Fwork") {
        res.writeHead(200, { "content-type": "application/json" });
        res.end(JSON.stringify({ path: "/work", entries: 3, bytes: body.length }));
        return;
      }
      if (req.method === "GET" && req.url === "/v1/sandboxes/sbx_123/files:archive?path=%2Fwork") {
        res.writeHead(200, { "content-type": "application/zstd" });
        res.end(Buffer.from("zstd-bytes"));
        return;
      }
      if (req.method === "POST" && req.url === "/v1/sandboxes/sbx_123:fork") {
        res.writeHead(201, { "content-type": "application/json" });
        res.end(JSON.stringify({ sandboxes: [{ id: "sbx_fork", state: "running" }], failed: [] }));
        return;
      }
      if (req.method === "DELETE" && req.url === "/v1/sandboxes/sbx_123") {
        res.writeHead(204);
        res.end();
        return;
      }
      res.writeHead(404);
      res.end("not found");
    },
    async (baseUrl) => {
      const client = new SpawnboxClient({ baseUrl, apiKey: "sbx_secret" });
      const sb = await client.createSandbox({ template: "python" });
      assert.equal(sb.id, "sbx_123");

      const exec = await sb.exec({ cmd: "echo ok" });
      assert.equal(exec.exit_code, 0);
      assert.equal(exec.stdout, "ok\n");

      const summary = await sb.uploadArchive("/work", new Uint8Array([1, 2, 3, 4]));
      assert.deepEqual(summary, { path: "/work", entries: 3, bytes: 4 });

      const downloaded = await sb.downloadArchive("/work");
      assert.equal(Buffer.from(downloaded).toString("utf8"), "zstd-bytes");

      const forked = await sb.fork({ count: 1 });
      assert.equal(forked.sandboxes[0]?.id, "sbx_fork");

      assert.equal(await sb.delete(), true);
      assert.equal(seen[0]?.auth, "Bearer sbx_secret");
    },
  );
});

test("propagates SpawnboxError on non-2xx responses", async () => {
  await withMockServer(
    (_req, _body, res) => {
      res.writeHead(403, { "content-type": "application/json" });
      res.end(JSON.stringify({ error: "forbidden" }));
    },
    async (baseUrl) => {
      const client = new SpawnboxClient({ baseUrl, apiKey: "bad", maxRetries: 0 });
      await assert.rejects(
        () => client.createSandbox({ template: "python" }),
        (err: unknown) => err instanceof SpawnboxError && err.status === 403,
      );
    },
  );
});
