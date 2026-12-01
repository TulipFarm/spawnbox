# @tulipfarm/spawnbox

Official zero-dependency TypeScript/JavaScript SDK for the self-hosted [Spawnbox](https://github.com/TulipFarm/spawnbox) microVM sandbox runtime.

## Installation

```sh
npm install @tulipfarm/spawnbox
```

Requires Node.js `>= 20` (uses native `fetch` and Web Streams, zero runtime dependencies).

## Quickstart

```ts
import { SpawnboxClient } from "@tulipfarm/spawnbox";

const client = new SpawnboxClient({
  baseUrl: process.env.SPAWNBOX_URL ?? "http://127.0.0.1:8080",
  apiKey: process.env.SPAWNBOX_API_KEY,
});

const sb = await client.createSandbox({ template: "python-3.12" });
try {
  const result = await sb.exec({ cmd: "python3 -c 'print(6 * 7)'", no_new_privs: true });
  console.log(result.stdout);

  for await (const event of sb.execStream({ cmd: "for i in 1 2 3; do echo $i; done" })) {
    console.log(event.event, event.data);
  }
} finally {
  await sb.delete();
}
```

## Code Interpreter & Browser Helpers

```ts
const ci = await client.createSandbox({ template: "code-interpreter" });
const run = await ci.codeInterpreter().runCode("x = 41\nprint(x + 1)");
console.log(run.stdout);
await ci.delete();

const browserSb = await client.createSandbox({ template: "browser-computer-use" });
const browser = browserSb.browser();
const live = await browser.liveViewUrl("token");
const shot = await browser.screenshot();
await browser.click(640, 360);
await browserSb.delete();
```

## API Coverage

- **Sandboxes**: `createSandbox`, `getSandbox`, `listSandboxes`, `deleteSandbox`, `fork`, `snapshot`, `pause`, `resume`, `events`
- **Execution**: `exec` (JSON, stdin, `no_new_privs`), `execStream` (SSE async generator)
- **Files & Archives**: `readFile`, `readTextFile`, `writeFile`, `listFiles`, `deleteFile`, `uploadArchive`, `downloadArchive` (`tar.zst`)
- **Ports, Services & Git**: `publishPort`, `listPorts`, `unpublishPort`, `portReady`, `listServices`, `restartService`, `serviceLogs`, `gitClone`
- **Volumes, Templates & Secrets**: `createVolume`, `listVolumes`, `getVolume`, `deleteVolume`, `listTemplates`, `getTemplate`, `putTemplate`, `deleteTemplate`, `listSecrets`, `upsertSecret`, `deleteSecret`

## License

[Apache-2.0](https://github.com/TulipFarm/spawnbox/blob/main/LICENSE)
