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

test("execStream, services, volumes, CodeInterpreter, and SandboxBrowser", async () => {
  await withMockServer(
    (req, body, res) => {
      if (req.method === "POST" && req.url === "/v1/sandboxes") {
        res.writeHead(201, { "content-type": "application/json" });
        res.end(JSON.stringify({ id: "sbx_ai", state: "running" }));
        return;
      }
      if (
        req.method === "POST" &&
        req.url === "/v1/sandboxes/sbx_ai/exec" &&
        req.headers.accept === "text/event-stream"
      ) {
        res.writeHead(200, { "content-type": "text/event-stream" });
        res.end(
          'event: stdout\ndata: {"chunk":"hi "}\n\nevent: exit\ndata: {"exit_code":0}\n\n',
        );
        return;
      }
      if (req.method === "POST" && req.url === "/v1/sandboxes/sbx_ai/exec") {
        const parsed = JSON.parse(body.toString("utf8")) as { cmd: string };
        if (parsed.cmd.includes("127.0.0.1:8888/exec")) {
          res.writeHead(200, { "content-type": "application/json" });
          res.end(
            JSON.stringify({
              exit_code: 0,
              stdout: JSON.stringify({
                context_id: "default",
                stdout: "42\n",
                stderr: "",
                results: [],
                error: null,
              }),
              stderr: "",
            }),
          );
          return;
        }
        if (parsed.cmd.includes("127.0.0.1:6081/screenshot")) {
          res.writeHead(200, { "content-type": "application/json" });
          res.end(
            JSON.stringify({
              exit_code: 0,
              stdout: JSON.stringify({ format: "png", base64: "AAAA" }),
              stderr: "",
            }),
          );
          return;
        }
      }
      if (req.method === "POST" && req.url === "/v1/sandboxes/sbx_ai/ports") {
        res.writeHead(200, { "content-type": "application/json" });
        res.end(JSON.stringify({ url: "https://preview.example/cdp" }));
        return;
      }
      if (req.method === "POST" && req.url === "/v1/volumes") {
        res.writeHead(201, { "content-type": "application/json" });
        res.end(JSON.stringify({ name: "skills", size_gib: 2 }));
        return;
      }
      res.writeHead(404);
      res.end("not found");
    },
    async (baseUrl) => {
      const client = new SpawnboxClient({ baseUrl });
      const sb = await client.createSandbox({ template: "code-interpreter" });

      const events = [];
      for await (const ev of sb.execStream({ cmd: "echo hi", no_new_privs: true })) {
        events.push(ev);
      }
      assert.equal(events.length, 2);
      assert.equal(events[0]?.event, "stdout");
      assert.deepEqual(events[1]?.data, { exit_code: 0 });

      const run = await sb.codeInterpreter().runCode("print(42)");
      assert.equal(run.stdout, "42\n");

      const cdp = await sb.browser().cdpUrl();
      assert.equal(cdp.ws_url, "wss://preview.example/cdp");

      const shot = await sb.browser().screenshot();
      assert.equal(shot.base64, "AAAA");

      const vol = await client.createVolume("skills", 2);
      assert.equal(vol.name, "skills");
    },
  );
});
