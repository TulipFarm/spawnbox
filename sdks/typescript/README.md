# @spawnbox/sdk

Zero-dependency TypeScript/JavaScript SDK for the self-hosted [Spawnbox](https://github.com/TulipFarm/spawnbox) microVM sandbox runtime.

## Usage

```ts
import { SpawnboxClient } from "@spawnbox/sdk";

const client = new SpawnboxClient({
  baseUrl: process.env.SPAWNBOX_URL ?? "http://127.0.0.1:8080",
  apiKey: process.env.SPAWNBOX_API_KEY,
});

const sandbox = await client.createSandbox({ template: "python-3.12" });
const result = await sandbox.exec({ cmd: "python3 -c 'print(6 * 7)'" });
console.log(result.stdout);
await sandbox.delete();
```
