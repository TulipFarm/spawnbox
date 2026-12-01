# spawnbox-sdk

Official zero-dependency Python SDK (sync and `asyncio`) for the self-hosted [Spawnbox](https://github.com/TulipFarm/spawnbox) microVM sandbox runtime.

## Installation

```sh
pip install spawnbox-sdk
```

or with `uv`:

```sh
uv add spawnbox-sdk
```

Requires Python `>= 3.10`. Zero external runtime dependencies.

## Quickstart (Sync)

```python
import os
from spawnbox import SpawnboxClient

client = SpawnboxClient(
    os.environ.get("SPAWNBOX_URL", "http://127.0.0.1:8080"),
    os.environ.get("SPAWNBOX_API_KEY", ""),
)

with client.create_sandbox("python-3.12") as sb:
    res = sb.exec("python3 -c 'print(6 * 7)'", no_new_privs=True)
    print(res["stdout"])

    for event in sb.exec_stream("for i in 1 2 3; do echo $i; done"):
        print(event["event"], event["data"])
```

## Quickstart (Async)

```python
import asyncio
import os
from spawnbox import AsyncSpawnboxClient

async def main() -> None:
    client = AsyncSpawnboxClient(
        os.environ.get("SPAWNBOX_URL", "http://127.0.0.1:8080"),
        os.environ.get("SPAWNBOX_API_KEY", ""),
    )
    async with await client.create_sandbox("code-interpreter") as sb:
        run = await sb.code_interpreter().run_code("x = 41\nprint(x + 1)")
        print(run["stdout"])

asyncio.run(main())
```

## Browser Helper

```python
with client.create_sandbox("browser-computer-use") as sb:
    browser = sb.browser()
    live = browser.live_view_url(access="token")
    shot = browser.screenshot()
    browser.click(640, 360)
```

## API Coverage

- **Sandboxes**: `create_sandbox`, `get_sandbox`, `list_sandboxes`, `delete_sandbox`, `fork`, `snapshot`, `pause`, `resume`, `events`
- **Execution**: `exec` (JSON, stdin, `no_new_privs`), `exec_stream` (SSE iterator / async iterator)
- **Files & Archives**: `read_file`, `read_text_file`, `write_file`, `list_files`, `delete_file`, `upload_archive`, `download_archive` (`tar.zst`)
- **Ports, Services & Git**: `publish_port`, `list_ports`, `unpublish_port`, `port_ready`, `list_services`, `restart_service`, `service_logs`, `git_clone`
- **Volumes, Templates & Secrets**: `create_volume`, `list_volumes`, `get_volume`, `delete_volume`, `list_templates`, `get_template`, `put_template`, `delete_template`, `list_secrets`, `upsert_secret`, `delete_secret`

## License

[Apache-2.0](https://github.com/TulipFarm/spawnbox/blob/main/LICENSE)
