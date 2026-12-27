# spawnbox-sdk

Official zero-dependency Python SDK (sync and `asyncio`) for the self-hosted [Spawnbox](https://github.com/TulipFarm/spawnbox) microVM sandbox runtime.

## Requirements

- Python `>= 3.10` (zero external runtime dependencies; built on the Python standard library)
- A running [Spawnbox](https://github.com/TulipFarm/spawnbox) server

## Install

```sh
pip install spawnbox-sdk
```

```sh
uv add spawnbox-sdk
```

## Quick start

### Synchronous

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

### Asynchronous (`asyncio`)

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

        async for event in sb.exec_stream("seq 1 3"):
            print(event["event"], event["data"])


asyncio.run(main())
```

## Configuration & environment variables

Both `SpawnboxClient` and `AsyncSpawnboxClient` accept the same constructor signature:

```python
SpawnboxClient(base_url: str, api_key: str = "", *, max_retries: int = 2, timeout_s: float = 60.0)
```

| Parameter | Type | Default | Description |
| --- | --- | --- | --- |
| `base_url` | `str` | Required | Base URL of the Spawnbox API server (trailing slashes are stripped) |
| `api_key` | `str` | `""` | Bearer token sent in the `Authorization` header when non-empty |
| `max_retries` | `int` | `2` | Retries on HTTP `429`, `502`, `503`, and `504` with `0.1 * attempt` second backoff |
| `timeout_s` | `float` | `60.0` | Socket timeout in seconds for HTTP requests |

The SDK does not read environment variables automatically; pass `SPAWNBOX_URL` and `SPAWNBOX_API_KEY` from `os.environ` as shown above.

## API reference

`Sandbox` and `AsyncSandbox` act as context managers (`with` / `async with`) that automatically delete the sandbox on exit. `AsyncSpawnboxClient` exposes the top-level resource methods (`create_sandbox`, `get_sandbox`, `list_sandboxes`, `delete_sandbox`, volumes, templates, secrets, `list_events`), while per-sandbox operations are awaited on `AsyncSandbox`.

### Sandboxes

| Method | Returns | Description |
| --- | --- | --- |
| `create_sandbox(template, *, timeout_s=None, idle_pause_s=None, persistent=None, labels=None, env=None, secrets=None, egress=None, volumes=None, services=None, extra=None, idempotency_key=None)` | `Sandbox` / `AsyncSandbox` | Create a sandbox and return a handle (`sb.id`, `sb.info`). A repeat with the same `idempotency_key` and fields gives the same sandbox |
| `get_sandbox(sandbox_id)` | `dict[str, Any] \| None` | Fetch sandbox metadata, or `None` if `404` |
| `list_sandboxes(*, labels=None)` | `list[dict[str, Any]]` | List visible sandboxes, or only those that have all of `labels` |
| `delete_sandbox(sandbox_id)` / `sb.delete()` | `bool` | Delete a sandbox (`False` if `404`) |
| `fork_sandbox(sandbox_id, *, count=None)` / `sb.fork(*, count=None)` | `dict[str, Any]` | Fork a sandbox; returns `{"sandboxes": [...], "failed": [...]}` |
| `snapshot_sandbox(sandbox_id, name)` / `sb.snapshot(name)` | `dict[str, Any]` | Save a sandbox snapshot as a named template |
| `pause_sandbox(sandbox_id)` / `sb.pause()` | `dict[str, Any]` | Pause a running sandbox |
| `resume_sandbox(sandbox_id)` / `sb.resume()` | `dict[str, Any]` | Resume a paused sandbox |

```python
with client.create_sandbox("python-3.12", labels={"job": "demo"}) as sb:
    forked = sb.fork(count=2)
    sb.snapshot("checkpoint-1")
    sb.pause()
    sb.resume()
```

### Command execution & streaming

| Method | Returns | Description |
| --- | --- | --- |
| `sb.exec(cmd, *, cwd=None, env=None, user=None, timeout_s=None, stdin=None, no_new_privs=None)` | `dict[str, Any]` | Run a command and return JSON (`exit_code`, `stdout`, `stderr`, etc.) |
| `sb.exec_stream(cmd, *, cwd=None, env=None, user=None, timeout_s=None, stdin=None, no_new_privs=None)` | `Iterator` / `AsyncIterator[dict[str, Any]]` | Stream SSE events (`{"event": str, "data": Any}`) |
| `client.exec(sandbox_id, spec)` | `dict[str, Any]` | Run a command by sandbox ID with a raw spec dict (sync client) |
| `client.exec_stream(sandbox_id, spec)` | `Iterator[dict[str, Any]]` | Stream SSE events by sandbox ID (sync client) |

```python
res = sb.exec(
    "cat",
    stdin="hello from stdin\n",
    cwd="/workspace",
    env={"FOO": "bar"},
    timeout_s=30,
    no_new_privs=True,
)
for ev in sb.exec_stream("seq 1 5"):
    print(ev["event"], ev["data"])
```

### Background jobs

| Method | Returns | Description |
| --- | --- | --- |
| `sb.start_job(cmd, *, id=None, cwd=None, env=None, user=None, timeout_s=None, no_new_privs=None, tty=None)` | `dict[str, Any]` | Start a command in the background. A repeat with the same `id` and fields gives the same job. Without `id`, the SDK makes one. `tty={"cols": 120, "rows": 40}` runs it on a terminal |
| `sb.list_jobs()` | `list[dict[str, Any]]` | List the jobs, the oldest first |
| `sb.get_job(job_id)` | `dict[str, Any] \| None` | Get a job, or `None` if `404`. `state` is `running`, `finished` or `lost` |
| `sb.cancel_job(job_id)` | `dict[str, Any]` | Stop a job |
| `sb.job_output(job_id, *, stream="stdout", offset=0, wait_s=0)` | `JobOutput` | Read up to 1 MiB of output from `offset`, and wait up to `wait_s` seconds for it (`data`, `next_offset`, `end`, `truncated`) |

`SpawnboxClient` has the same methods with `sandbox_id` first; its `start_job(sandbox_id, spec)` takes a `dict`.

```python
job = sb.start_job("make test", timeout_s=7200)
offset, end = 0, False
while not end:
    out = sb.job_output(job["id"], offset=offset, wait_s=30)
    print(out.data.decode(errors="replace"), end="")
    offset, end = out.next_offset, out.end
print(sb.get_job(job["id"])["exit_code"])
```

### Files & archives

| Method | Returns | Description |
| --- | --- | --- |
| `sb.read_file(path)` / `client.read_file(sandbox_id, path)` | `bytes` | Read raw file bytes |
| `sb.read_text_file(path, encoding="utf-8")` | `str` | Read and decode a text file |
| `sb.write_file(path, content)` / `client.write_file(sandbox_id, path, content)` | `None` | Write `str` (UTF-8) or `bytes` |
| `sb.list_files(path)` / `client.list_files(sandbox_id, path)` | `Any` | List entries at `path` |
| `sb.delete_file(path)` / `client.delete_file(sandbox_id, path)` | `None` | Delete a file (`404` succeeds silently) |
| `sb.upload_archive(path, tar_zst, *, user=None)` / `client.upload_archive(...)` | `dict[str, Any]` | Extract a `.tar.zst` archive at `path` |
| `sb.download_archive(path, *, user=None)` / `client.download_archive(...)` | `bytes` | Download a `.tar.zst` archive of `path` |

```python
sb.write_file("/workspace/hello.txt", "hello world\n")
text = sb.read_text_file("/workspace/hello.txt")
entries = sb.list_files("/workspace")
archive_bytes = sb.download_archive("/workspace")
sb.delete_file("/workspace/hello.txt")
```

### Ports, services, git & events

| Method | Returns | Description |
| --- | --- | --- |
| `sb.publish_port(port, *, access=None)` | `dict[str, Any]` | Publish a port (`access`: `"public"`, `"token"`, or `"private"`) |
| `sb.list_ports()` | `dict[str, Any]` | List published ports |
| `sb.unpublish_port(port)` | `bool` | Unpublish a port (`False` if `404`) |
| `sb.port_ready(port, *, wait_s=None)` | `bool` | Check or wait for port readiness (`False` on `404`/`503`) |
| `sb.list_services()` | `dict[str, Any]` | List managed services |
| `sb.restart_service(name)` | `None` | Restart a service |
| `sb.service_logs(name)` | `str` | Read service logs |
| `sb.git_clone(url, *, path=None, branch=None, depth=None, user=None)` | `dict[str, Any]` | Clone a git repository into the sandbox |
| `sb.events(*, limit=None)` | `dict[str, Any]` | Fetch sandbox events |
| `client.list_events(*, limit=None)` | `dict[str, Any]` | Fetch workspace events |

Each per-sandbox method also exists on the sync `SpawnboxClient` with `sandbox_id` as the first argument (`publish_port`, `list_ports`, `unpublish_port`, `port_ready`, `list_services`, `restart_service`, `service_logs`, `git_clone`, `sandbox_events`).

### Volumes, templates & secrets

| Method | Returns | Description |
| --- | --- | --- |
| `create_volume(name, *, size_gib=None, from_backup=None)` | `dict[str, Any]` | Create a persistent volume, empty or from a backup |
| `list_volumes()` | `Any` | List volumes |
| `get_volume(name)` | `dict[str, Any] \| None` | Get a volume, or `None` if `404` |
| `delete_volume(name)` | `bool` | Delete a volume (`False` if `404`) |
| `create_volume_backup(name)` | `dict[str, Any]` | Start a backup. Poll `get_volume_backup` until `state` is `ready` or `failed` |
| `list_volume_backups(name)` | `dict[str, Any]` | List the backups, the newest first |
| `get_volume_backup(name, backup_id)` | `dict[str, Any] \| None` | Get a backup, or `None` if `404` |
| `delete_volume_backup(name, backup_id)` | `bool` | Delete a backup (`False` if `404`) |
| `restore_volume(name, backup_id)` | `dict[str, Any]` | Replace the content of a volume. Poll `get_volume` until `state` is `ready` |
| `list_templates()` | `Any` | List templates |
| `get_template(name)` | `dict[str, Any] \| None` | Get a template, or `None` if `404` |
| `put_template(spec)` | `dict[str, Any]` | Create or update a template |
| `delete_template(name)` | `bool` | Delete a template (`False` if `404`) |
| `list_secrets()` | `Any` | List secrets |
| `upsert_secret(spec)` | `dict[str, Any]` | Create or update a secret |
| `delete_secret(name)` | `bool` | Delete a secret (`False` if `404`) |

```python
client.create_volume("workspace-cache", size_gib=10)
client.put_template({"name": "python-custom", "base": "python-3.12"})
client.upsert_secret({"name": "API_TOKEN", "value": "secret"})
```

### CodeInterpreter & SandboxBrowser helpers

- `sb.code_interpreter(*, port=8888)` returns a `CodeInterpreter` (or `AsyncCodeInterpreter`) with `run_code(code, *, context_id="default", timeout_s=30.0)`, `interrupt(*, context_id="default")`, and `restart(*, context_id="default")`.
- `sb.browser(*, cdp_port=9222, vnc_port=6080, api_port=6081)` returns a `SandboxBrowser` (or `AsyncSandboxBrowser`) with `cdp_url(*, access="token")`, `live_view_url(*, access="token")`, `screenshot()`, `click(x, y, *, button=1)`, `double_click(x, y)`, `move(x, y)`, `type(text, *, delay_ms=12)`, `key(key)`, and `scroll(delta_y)`.

```python
with client.create_sandbox("browser-computer-use") as sb:
    browser = sb.browser()
    cdp = browser.cdp_url(access="token")
    live = browser.live_view_url(access="token")
    shot = browser.screenshot()
    browser.click(640, 360)
    browser.type("https://spawnbox.tulipfarm.ai")
    browser.key("Return")
```

## Error handling

Non-2xx API responses raise `SpawnboxError` (with `.status: int` and `.body: str`), except `404` on `get_*`/`delete_*`/`unpublish_port`/`delete_file` and `404`/`503` on `port_ready`, which return `None`, `False`, or `None`. `CodeInterpreter.run_code` raises `RuntimeError` if `exec` exits non-zero.

```python
from spawnbox import SpawnboxError

try:
    client.create_sandbox("does-not-exist")
except SpawnboxError as err:
    print(err.status, err.body)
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
