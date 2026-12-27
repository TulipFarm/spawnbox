from __future__ import annotations

import asyncio
import json
import time
import urllib.error
import urllib.parse
import urllib.request
import uuid
from collections.abc import AsyncIterator, Iterator, Mapping
from dataclasses import dataclass
from typing import Any


class SpawnboxError(Exception):
    def __init__(self, status: int, body: str, message: str | None = None) -> None:
        super().__init__(message or f"Spawnbox API error ({status}): {body}")
        self.status = status
        self.body = body


@dataclass(frozen=True)
class JobOutput:
    data: bytes
    next_offset: int
    end: bool
    truncated: bool


class CodeInterpreter:
    def __init__(self, sandbox: Sandbox, port: int = 8888) -> None:
        self._sandbox = sandbox
        self._port = port

    def run_code(
        self, code: str, *, context_id: str = "default", timeout_s: float = 30.0
    ) -> dict[str, Any]:
        payload = json.dumps(
            {"code": code, "context_id": context_id, "timeout_s": timeout_s}
        )
        res = self._sandbox.exec(
            f"curl -sfS -X POST http://127.0.0.1:{self._port}/exec -H 'Content-Type: application/json' --data-binary @-",
            stdin=payload,
            timeout_s=int(timeout_s) + 15,
        )
        if res.get("exit_code", 1) != 0:
            raise RuntimeError(
                f"code-interpreter failed (exit {res.get('exit_code')}): {res.get('stderr', '')}"
            )
        return json.loads(res.get("stdout", "{}"))

    def interrupt(self, *, context_id: str = "default") -> dict[str, Any]:
        res = self._sandbox.exec(
            f"curl -sfS -X POST http://127.0.0.1:{self._port}/interrupt -H 'Content-Type: application/json' --data-binary @-",
            stdin=json.dumps({"context_id": context_id}),
        )
        return json.loads(res.get("stdout", "{}"))

    def restart(self, *, context_id: str = "default") -> dict[str, Any]:
        res = self._sandbox.exec(
            f"curl -sfS -X POST http://127.0.0.1:{self._port}/restart -H 'Content-Type: application/json' --data-binary @-",
            stdin=json.dumps({"context_id": context_id}),
        )
        return json.loads(res.get("stdout", "{}"))


class SandboxBrowser:
    def __init__(
        self,
        sandbox: Sandbox,
        *,
        cdp_port: int = 9222,
        vnc_port: int = 6080,
        api_port: int = 6081,
    ) -> None:
        self._sandbox = sandbox
        self._cdp_port = cdp_port
        self._vnc_port = vnc_port
        self._api_port = api_port

    def cdp_url(self, *, access: str = "token") -> dict[str, Any]:
        published = self._sandbox.publish_port(self._cdp_port, access=access)
        url = str(published.get("url", ""))
        if url.startswith("https://"):
            ws_url = "wss://" + url[len("https://") :]
        elif url.startswith("http://"):
            ws_url = "ws://" + url[len("http://") :]
        else:
            ws_url = url
        return {**published, "ws_url": ws_url}

    def live_view_url(self, *, access: str = "token") -> dict[str, Any]:
        return self._sandbox.publish_port(self._vnc_port, access=access)

    def screenshot(self) -> dict[str, Any]:
        res = self._sandbox.exec(
            f"curl -sfS http://127.0.0.1:{self._api_port}/screenshot"
        )
        return json.loads(res.get("stdout", "{}"))

    def _post_action(self, path: str, body: dict[str, Any]) -> dict[str, Any]:
        res = self._sandbox.exec(
            f"curl -sfS -X POST http://127.0.0.1:{self._api_port}{path} -H 'Content-Type: application/json' --data-binary @-",
            stdin=json.dumps(body),
        )
        return json.loads(res.get("stdout", "{}"))

    def click(self, x: int, y: int, *, button: int = 1) -> dict[str, Any]:
        return self._post_action("/click", {"x": x, "y": y, "button": button})

    def double_click(self, x: int, y: int) -> dict[str, Any]:
        return self._post_action("/double_click", {"x": x, "y": y})

    def move(self, x: int, y: int) -> dict[str, Any]:
        return self._post_action("/move", {"x": x, "y": y})

    def type(self, text: str, *, delay_ms: int = 12) -> dict[str, Any]:
        return self._post_action("/type", {"text": text, "delay_ms": delay_ms})

    def key(self, key: str) -> dict[str, Any]:
        return self._post_action("/key", {"key": key})

    def scroll(self, delta_y: int) -> dict[str, Any]:
        return self._post_action("/scroll", {"delta_y": delta_y})


class Sandbox:
    def __init__(self, client: SpawnboxClient, info: dict[str, Any]) -> None:
        self._client = client
        self.info = info
        self.id: str = str(info["id"])

    def __enter__(self) -> Sandbox:
        return self

    def __exit__(self, exc_type: Any, exc: Any, tb: Any) -> None:
        self.delete()

    def exec(
        self,
        cmd: str,
        *,
        cwd: str | None = None,
        env: dict[str, str] | None = None,
        user: str | None = None,
        timeout_s: int | None = None,
        stdin: str | None = None,
        no_new_privs: bool | None = None,
    ) -> dict[str, Any]:
        payload: dict[str, Any] = {"cmd": cmd}
        if cwd is not None:
            payload["cwd"] = cwd
        if env is not None:
            payload["env"] = env
        if user is not None:
            payload["user"] = user
        if timeout_s is not None:
            payload["timeout_s"] = timeout_s
        if stdin is not None:
            payload["stdin"] = stdin
        if no_new_privs is not None:
            payload["no_new_privs"] = no_new_privs
        return self._client.exec(self.id, payload)

    def exec_stream(
        self,
        cmd: str,
        *,
        cwd: str | None = None,
        env: dict[str, str] | None = None,
        user: str | None = None,
        timeout_s: int | None = None,
        stdin: str | None = None,
        no_new_privs: bool | None = None,
    ) -> Iterator[dict[str, Any]]:
        payload: dict[str, Any] = {"cmd": cmd}
        if cwd is not None:
            payload["cwd"] = cwd
        if env is not None:
            payload["env"] = env
        if user is not None:
            payload["user"] = user
        if timeout_s is not None:
            payload["timeout_s"] = timeout_s
        if stdin is not None:
            payload["stdin"] = stdin
        if no_new_privs is not None:
            payload["no_new_privs"] = no_new_privs
        return self._client.exec_stream(self.id, payload)

    def start_job(
        self,
        cmd: str,
        *,
        id: str | None = None,
        cwd: str | None = None,
        env: dict[str, str] | None = None,
        user: str | None = None,
        timeout_s: int | None = None,
        no_new_privs: bool | None = None,
        tty: dict[str, int] | None = None,
    ) -> dict[str, Any]:
        payload: dict[str, Any] = {"cmd": cmd}
        if id is not None:
            payload["id"] = id
        if cwd is not None:
            payload["cwd"] = cwd
        if env is not None:
            payload["env"] = env
        if user is not None:
            payload["user"] = user
        if timeout_s is not None:
            payload["timeout_s"] = timeout_s
        if no_new_privs is not None:
            payload["no_new_privs"] = no_new_privs
        if tty is not None:
            payload["tty"] = tty
        return self._client.start_job(self.id, payload)

    def list_jobs(self) -> list[dict[str, Any]]:
        return self._client.list_jobs(self.id)

    def get_job(self, job_id: str) -> dict[str, Any] | None:
        return self._client.get_job(self.id, job_id)

    def cancel_job(self, job_id: str) -> dict[str, Any]:
        return self._client.cancel_job(self.id, job_id)

    def job_output(
        self,
        job_id: str,
        *,
        stream: str = "stdout",
        offset: int = 0,
        wait_s: int = 0,
    ) -> JobOutput:
        return self._client.job_output(
            self.id, job_id, stream=stream, offset=offset, wait_s=wait_s
        )

    def code_interpreter(self, *, port: int = 8888) -> CodeInterpreter:
        return CodeInterpreter(self, port=port)

    def browser(
        self,
        *,
        cdp_port: int = 9222,
        vnc_port: int = 6080,
        api_port: int = 6081,
    ) -> SandboxBrowser:
        return SandboxBrowser(
            self, cdp_port=cdp_port, vnc_port=vnc_port, api_port=api_port
        )

    def read_file(self, path: str) -> bytes:
        return self._client.read_file(self.id, path)

    def read_text_file(self, path: str, encoding: str = "utf-8") -> str:
        return self.read_file(path).decode(encoding)

    def write_file(self, path: str, content: str | bytes) -> None:
        self._client.write_file(self.id, path, content)

    def list_files(self, path: str) -> Any:
        return self._client.list_files(self.id, path)

    def delete_file(self, path: str) -> None:
        self._client.delete_file(self.id, path)

    def upload_archive(
        self, path: str, tar_zst: bytes, *, user: str | None = None
    ) -> dict[str, Any]:
        return self._client.upload_archive(self.id, path, tar_zst, user=user)

    def download_archive(self, path: str, *, user: str | None = None) -> bytes:
        return self._client.download_archive(self.id, path, user=user)

    def fork(self, *, count: int | None = None) -> dict[str, Any]:
        return self._client.fork_sandbox(self.id, count=count)

    def snapshot(self, name: str) -> dict[str, Any]:
        return self._client.snapshot_sandbox(self.id, name)

    def pause(self) -> dict[str, Any]:
        return self._client.pause_sandbox(self.id)

    def resume(self) -> dict[str, Any]:
        return self._client.resume_sandbox(self.id)

    def publish_port(
        self, port: int, *, access: str | None = None
    ) -> dict[str, Any]:
        return self._client.publish_port(self.id, port, access=access)

    def list_ports(self) -> dict[str, Any]:
        return self._client.list_ports(self.id)

    def unpublish_port(self, port: int) -> bool:
        return self._client.unpublish_port(self.id, port)

    def port_ready(self, port: int, *, wait_s: int | None = None) -> bool:
        return self._client.port_ready(self.id, port, wait_s=wait_s)

    def list_services(self) -> dict[str, Any]:
        return self._client.list_services(self.id)

    def restart_service(self, name: str) -> None:
        self._client.restart_service(self.id, name)

    def service_logs(self, name: str) -> str:
        return self._client.service_logs(self.id, name)

    def git_clone(
        self,
        url: str,
        *,
        path: str | None = None,
        branch: str | None = None,
        depth: int | None = None,
        user: str | None = None,
    ) -> dict[str, Any]:
        return self._client.git_clone(
            self.id, url, path=path, branch=branch, depth=depth, user=user
        )

    def events(self, *, limit: int | None = None) -> dict[str, Any]:
        return self._client.sandbox_events(self.id, limit=limit)

    def delete(self) -> bool:
        return self._client.delete_sandbox(self.id)


class SpawnboxClient:
    def __init__(
        self,
        base_url: str,
        api_key: str = "",
        *,
        max_retries: int = 2,
        timeout_s: float = 60.0,
    ) -> None:
        self.base_url = base_url.rstrip("/")
        self.api_key = api_key
        self.max_retries = max_retries
        self.timeout_s = timeout_s

    def create_sandbox(
        self,
        template: str,
        *,
        timeout_s: int | None = None,
        idle_pause_s: int | None = None,
        persistent: bool | None = None,
        labels: dict[str, str] | None = None,
        env: dict[str, str] | None = None,
        secrets: list[str] | None = None,
        egress: dict[str, Any] | None = None,
        volumes: list[dict[str, Any]] | None = None,
        services: list[dict[str, Any]] | None = None,
        extra: dict[str, Any] | None = None,
        idempotency_key: str | None = None,
    ) -> Sandbox:
        payload: dict[str, Any] = {"template": template}
        if timeout_s is not None:
            payload["timeout_s"] = timeout_s
        if idle_pause_s is not None:
            payload["idle_pause_s"] = idle_pause_s
        if persistent is not None:
            payload["persistent"] = persistent
        if labels is not None:
            payload["labels"] = labels
        if env is not None:
            payload["env"] = env
        if secrets is not None:
            payload["secrets"] = secrets
        if egress is not None:
            payload["egress"] = egress
        if volumes is not None:
            payload["volumes"] = volumes
        if services is not None:
            payload["services"] = services
        if extra:
            payload.update(extra)
        headers = None if idempotency_key is None else {"Idempotency-Key": idempotency_key}
        info = self._request_json("POST", "/v1/sandboxes", payload, headers)
        return Sandbox(self, info)

    def get_sandbox(self, sandbox_id: str) -> dict[str, Any] | None:
        status, body = self._raw_request("GET", f"/v1/sandboxes/{urllib.parse.quote(sandbox_id, safe='')}")
        if status == 404:
            return None
        return self._parse_json(status, body)

    def list_sandboxes(
        self, *, labels: dict[str, str] | None = None
    ) -> list[dict[str, Any]]:
        query = urllib.parse.urlencode(
            [("label", f"{key}={value}") for key, value in (labels or {}).items()]
        )
        data = self._request_json("GET", f"/v1/sandboxes?{query}" if query else "/v1/sandboxes")
        if isinstance(data, list):
            return data
        return list(data.get("sandboxes", []))

    def delete_sandbox(self, sandbox_id: str) -> bool:
        status, body = self._raw_request("DELETE", f"/v1/sandboxes/{urllib.parse.quote(sandbox_id, safe='')}")
        if status == 404:
            return False
        if not (200 <= status < 300):
            raise SpawnboxError(status, body.decode("utf-8", errors="replace"))
        return True

    def exec(self, sandbox_id: str, spec: dict[str, Any]) -> dict[str, Any]:
        return self._request_json(
            "POST",
            f"/v1/sandboxes/{urllib.parse.quote(sandbox_id, safe='')}/exec",
            spec,
        )

    def exec_stream(
        self, sandbox_id: str, spec: dict[str, Any]
    ) -> Iterator[dict[str, Any]]:
        url = f"{self.base_url}/v1/sandboxes/{urllib.parse.quote(sandbox_id, safe='')}/exec"
        headers = {
            "Content-Type": "application/json",
            "Accept": "text/event-stream",
        }
        if self.api_key:
            headers["Authorization"] = f"Bearer {self.api_key}"
        req = urllib.request.Request(
            url,
            data=json.dumps(spec).encode("utf-8"),
            headers=headers,
            method="POST",
        )
        try:
            resp = urllib.request.urlopen(req, timeout=self.timeout_s)
        except urllib.error.HTTPError as err:
            body = err.read().decode("utf-8", errors="replace")
            err.close()
            raise SpawnboxError(err.code, body) from err
        with resp:
            event_name = "message"
            data_lines: list[str] = []
            for raw_line in resp:
                line = raw_line.decode("utf-8", errors="replace").rstrip("\r\n")
                if line == "":
                    if data_lines:
                        raw_data = "\n".join(data_lines)
                        try:
                            parsed: Any = json.loads(raw_data)
                        except json.JSONDecodeError:
                            parsed = raw_data
                        yield {"event": event_name, "data": parsed}
                        data_lines.clear()
                        event_name = "message"
                    continue
                if line.startswith("event:"):
                    event_name = line[6:].strip()
                elif line.startswith("data:"):
                    data_lines.append(line[5:].lstrip(" "))
            if data_lines:
                raw_data = "\n".join(data_lines)
                try:
                    parsed = json.loads(raw_data)
                except json.JSONDecodeError:
                    parsed = raw_data
                yield {"event": event_name, "data": parsed}

    def start_job(self, sandbox_id: str, spec: dict[str, Any]) -> dict[str, Any]:
        spec = {"id": f"job_{uuid.uuid4().hex}", **spec}
        return self._request_json("POST", self._jobs_path(sandbox_id), spec)

    def list_jobs(self, sandbox_id: str) -> list[dict[str, Any]]:
        return list(self._request_json("GET", self._jobs_path(sandbox_id)).get("jobs", []))

    def get_job(self, sandbox_id: str, job_id: str) -> dict[str, Any] | None:
        status, body = self._raw_request("GET", self._job_path(sandbox_id, job_id))
        if status == 404:
            return None
        return self._parse_json(status, body)

    def cancel_job(self, sandbox_id: str, job_id: str) -> dict[str, Any]:
        return self._request_json("POST", f"{self._job_path(sandbox_id, job_id)}:cancel")

    def job_output(
        self,
        sandbox_id: str,
        job_id: str,
        *,
        stream: str = "stdout",
        offset: int = 0,
        wait_s: int = 0,
    ) -> JobOutput:
        query = urllib.parse.urlencode(
            {"stream": stream, "offset": offset, "wait_s": wait_s}
        )
        status, headers, body = self._send(
            "GET",
            f"{self._job_path(sandbox_id, job_id)}/output?{query}",
            timeout_s=self.timeout_s + wait_s,
        )
        if not (200 <= status < 300):
            raise SpawnboxError(status, body.decode("utf-8", errors="replace"))
        return JobOutput(
            data=body,
            next_offset=int(headers["X-Spawnbox-Next-Offset"]),
            end=headers["X-Spawnbox-Output-End"] == "true",
            truncated=headers["X-Spawnbox-Output-Truncated"] == "true",
        )

    def _jobs_path(self, sandbox_id: str) -> str:
        return f"/v1/sandboxes/{urllib.parse.quote(sandbox_id, safe='')}/jobs"

    def _job_path(self, sandbox_id: str, job_id: str) -> str:
        return f"{self._jobs_path(sandbox_id)}/{urllib.parse.quote(job_id, safe='')}"

    def read_file(self, sandbox_id: str, path: str) -> bytes:
        query = urllib.parse.urlencode({"path": path})
        status, body = self._raw_request(
            "GET",
            f"/v1/sandboxes/{urllib.parse.quote(sandbox_id, safe='')}/files?{query}",
        )
        if not (200 <= status < 300):
            raise SpawnboxError(status, body.decode("utf-8", errors="replace"))
        return body

    def write_file(self, sandbox_id: str, path: str, content: str | bytes) -> None:
        query = urllib.parse.urlencode({"path": path})
        raw = content.encode("utf-8") if isinstance(content, str) else content
        status, body = self._raw_request(
            "PUT",
            f"/v1/sandboxes/{urllib.parse.quote(sandbox_id, safe='')}/files?{query}",
            raw,
            "application/octet-stream",
        )
        if not (200 <= status < 300):
            raise SpawnboxError(status, body.decode("utf-8", errors="replace"))

    def list_files(self, sandbox_id: str, path: str) -> Any:
        query = urllib.parse.urlencode({"path": path})
        return self._request_json(
            "GET",
            f"/v1/sandboxes/{urllib.parse.quote(sandbox_id, safe='')}/files?{query}",
        )

    def delete_file(self, sandbox_id: str, path: str) -> None:
        query = urllib.parse.urlencode({"path": path})
        status, body = self._raw_request(
            "DELETE",
            f"/v1/sandboxes/{urllib.parse.quote(sandbox_id, safe='')}/files?{query}",
        )
        if status != 404 and not (200 <= status < 300):
            raise SpawnboxError(status, body.decode("utf-8", errors="replace"))

    def upload_archive(
        self,
        sandbox_id: str,
        path: str,
        tar_zst: bytes,
        *,
        user: str | None = None,
    ) -> dict[str, Any]:
        params: dict[str, str] = {"path": path}
        if user is not None:
            params["user"] = user
        query = urllib.parse.urlencode(params)
        status, body = self._raw_request(
            "PUT",
            f"/v1/sandboxes/{urllib.parse.quote(sandbox_id, safe='')}/files:archive?{query}",
            tar_zst,
            "application/zstd",
        )
        return self._parse_json(status, body)

    def download_archive(
        self, sandbox_id: str, path: str, *, user: str | None = None
    ) -> bytes:
        params: dict[str, str] = {"path": path}
        if user is not None:
            params["user"] = user
        query = urllib.parse.urlencode(params)
        status, body = self._raw_request(
            "GET",
            f"/v1/sandboxes/{urllib.parse.quote(sandbox_id, safe='')}/files:archive?{query}",
        )
        if not (200 <= status < 300):
            raise SpawnboxError(status, body.decode("utf-8", errors="replace"))
        return body

    def fork_sandbox(
        self, sandbox_id: str, *, count: int | None = None
    ) -> dict[str, Any]:
        payload: dict[str, Any] = {}
        if count is not None:
            payload["count"] = count
        raw = self._request_json(
            "POST",
            f"/v1/sandboxes/{urllib.parse.quote(sandbox_id, safe='')}:fork",
            payload,
        )
        return {
            "sandboxes": [Sandbox(self, info) for info in raw.get("sandboxes", [])],
            "failed": raw.get("failed", []),
        }

    def pause_sandbox(self, sandbox_id: str) -> dict[str, Any]:
        return self._request_json(
            "POST",
            f"/v1/sandboxes/{urllib.parse.quote(sandbox_id, safe='')}:pause",
            {},
        )

    def resume_sandbox(self, sandbox_id: str) -> dict[str, Any]:
        return self._request_json(
            "POST",
            f"/v1/sandboxes/{urllib.parse.quote(sandbox_id, safe='')}:resume",
            {},
        )

    def publish_port(
        self, sandbox_id: str, port: int, *, access: str | None = None
    ) -> dict[str, Any]:
        payload: dict[str, Any] = {"port": port}
        if access is not None:
            payload["access"] = access
        return self._request_json(
            "POST",
            f"/v1/sandboxes/{urllib.parse.quote(sandbox_id, safe='')}/ports",
            payload,
        )

    def list_ports(self, sandbox_id: str) -> dict[str, Any]:
        return self._request_json(
            "GET",
            f"/v1/sandboxes/{urllib.parse.quote(sandbox_id, safe='')}/ports",
        )

    def unpublish_port(self, sandbox_id: str, port: int) -> bool:
        status, body = self._raw_request(
            "DELETE",
            f"/v1/sandboxes/{urllib.parse.quote(sandbox_id, safe='')}/ports/{port}",
        )
        if status == 404:
            return False
        if not (200 <= status < 300):
            raise SpawnboxError(status, body.decode("utf-8", errors="replace"))
        return True

    def port_ready(
        self, sandbox_id: str, port: int, *, wait_s: int | None = None
    ) -> bool:
        query = "" if wait_s is None else f"?wait_s={wait_s}"
        status, body = self._raw_request(
            "GET",
            f"/v1/sandboxes/{urllib.parse.quote(sandbox_id, safe='')}/ports/{port}/ready{query}",
        )
        if status in (404, 503):
            return False
        if not (200 <= status < 300):
            raise SpawnboxError(status, body.decode("utf-8", errors="replace"))
        return True

    def snapshot_sandbox(self, sandbox_id: str, name: str) -> dict[str, Any]:
        return self._request_json(
            "POST",
            f"/v1/sandboxes/{urllib.parse.quote(sandbox_id, safe='')}:snapshot",
            {"name": name},
        )

    def list_services(self, sandbox_id: str) -> dict[str, Any]:
        return self._request_json(
            "GET",
            f"/v1/sandboxes/{urllib.parse.quote(sandbox_id, safe='')}/services",
        )

    def restart_service(self, sandbox_id: str, name: str) -> None:
        status, body = self._raw_request(
            "POST",
            f"/v1/sandboxes/{urllib.parse.quote(sandbox_id, safe='')}/services/{urllib.parse.quote(name, safe='')}:restart",
        )
        if not (200 <= status < 300):
            raise SpawnboxError(status, body.decode("utf-8", errors="replace"))

    def service_logs(self, sandbox_id: str, name: str) -> str:
        status, body = self._raw_request(
            "GET",
            f"/v1/sandboxes/{urllib.parse.quote(sandbox_id, safe='')}/services/{urllib.parse.quote(name, safe='')}/logs",
        )
        if not (200 <= status < 300):
            raise SpawnboxError(status, body.decode("utf-8", errors="replace"))
        return body.decode("utf-8", errors="replace")

    def git_clone(
        self,
        sandbox_id: str,
        url: str,
        *,
        path: str | None = None,
        branch: str | None = None,
        depth: int | None = None,
        user: str | None = None,
    ) -> dict[str, Any]:
        payload: dict[str, Any] = {"url": url}
        if path is not None:
            payload["path"] = path
        if branch is not None:
            payload["branch"] = branch
        if depth is not None:
            payload["depth"] = depth
        if user is not None:
            payload["user"] = user
        return self._request_json(
            "POST",
            f"/v1/sandboxes/{urllib.parse.quote(sandbox_id, safe='')}/git:clone",
            payload,
        )

    def sandbox_events(
        self, sandbox_id: str, *, limit: int | None = None
    ) -> dict[str, Any]:
        query = "" if limit is None else f"?limit={limit}"
        return self._request_json(
            "GET",
            f"/v1/sandboxes/{urllib.parse.quote(sandbox_id, safe='')}/events{query}",
        )

    def list_events(self, *, limit: int | None = None) -> dict[str, Any]:
        query = "" if limit is None else f"?limit={limit}"
        return self._request_json("GET", f"/v1/events{query}")

    def create_volume(
        self,
        name: str,
        *,
        size_gib: int | None = None,
        from_backup: str | None = None,
    ) -> dict[str, Any]:
        payload: dict[str, Any] = {"name": name}
        if size_gib is not None:
            payload["size_gib"] = size_gib
        if from_backup is not None:
            payload["from_backup"] = from_backup
        return self._request_json("POST", "/v1/volumes", payload)

    def create_volume_backup(self, name: str) -> dict[str, Any]:
        return self._request_json(
            "POST", f"/v1/volumes/{urllib.parse.quote(name, safe='')}/backups"
        )

    def list_volume_backups(self, name: str) -> dict[str, Any]:
        return self._request_json(
            "GET", f"/v1/volumes/{urllib.parse.quote(name, safe='')}/backups"
        )

    def get_volume_backup(self, name: str, backup_id: str) -> dict[str, Any] | None:
        status, body = self._raw_request(
            "GET",
            f"/v1/volumes/{urllib.parse.quote(name, safe='')}"
            f"/backups/{urllib.parse.quote(backup_id, safe='')}",
        )
        if status == 404:
            return None
        return self._parse_json(status, body)

    def delete_volume_backup(self, name: str, backup_id: str) -> bool:
        status, body = self._raw_request(
            "DELETE",
            f"/v1/volumes/{urllib.parse.quote(name, safe='')}"
            f"/backups/{urllib.parse.quote(backup_id, safe='')}",
        )
        if status == 404:
            return False
        if not (200 <= status < 300):
            raise SpawnboxError(status, body.decode("utf-8", errors="replace"))
        return True

    def restore_volume(self, name: str, backup_id: str) -> dict[str, Any]:
        return self._request_json(
            "POST",
            f"/v1/volumes/{urllib.parse.quote(name, safe='')}:restore",
            {"backup": backup_id},
        )

    def list_volumes(self) -> Any:
        return self._request_json("GET", "/v1/volumes")

    def get_volume(self, name: str) -> dict[str, Any] | None:
        status, body = self._raw_request(
            "GET", f"/v1/volumes/{urllib.parse.quote(name, safe='')}"
        )
        if status == 404:
            return None
        return self._parse_json(status, body)

    def delete_volume(self, name: str) -> bool:
        status, body = self._raw_request(
            "DELETE", f"/v1/volumes/{urllib.parse.quote(name, safe='')}"
        )
        if status == 404:
            return False
        if not (200 <= status < 300):
            raise SpawnboxError(status, body.decode("utf-8", errors="replace"))
        return True

    def list_templates(self) -> Any:
        return self._request_json("GET", "/v1/templates")

    def get_template(self, name: str) -> dict[str, Any] | None:
        status, body = self._raw_request(
            "GET", f"/v1/templates/{urllib.parse.quote(name, safe='')}"
        )
        if status == 404:
            return None
        return self._parse_json(status, body)

    def put_template(self, spec: dict[str, Any]) -> dict[str, Any]:
        return self._request_json("POST", "/v1/templates", spec)

    def delete_template(self, name: str) -> bool:
        status, body = self._raw_request(
            "DELETE", f"/v1/templates/{urllib.parse.quote(name, safe='')}"
        )
        if status == 404:
            return False
        if not (200 <= status < 300):
            raise SpawnboxError(status, body.decode("utf-8", errors="replace"))
        return True

    def list_secrets(self) -> Any:
        return self._request_json("GET", "/v1/secrets")

    def upsert_secret(self, spec: dict[str, Any]) -> dict[str, Any]:
        return self._request_json("POST", "/v1/secrets", spec)

    def delete_secret(self, name: str) -> bool:
        status, body = self._raw_request(
            "DELETE", f"/v1/secrets/{urllib.parse.quote(name, safe='')}"
        )
        if status == 404:
            return False
        if not (200 <= status < 300):
            raise SpawnboxError(status, body.decode("utf-8", errors="replace"))
        return True

    def _request_json(
        self,
        method: str,
        path: str,
        payload: dict[str, Any] | None = None,
        extra_headers: dict[str, str] | None = None,
    ) -> Any:
        raw = None if payload is None else json.dumps(payload).encode("utf-8")
        content_type = None if payload is None else "application/json"
        status, body = self._raw_request(method, path, raw, content_type, extra_headers)
        return self._parse_json(status, body)

    def _parse_json(self, status: int, body: bytes) -> Any:
        text = body.decode("utf-8", errors="replace")
        if not (200 <= status < 300):
            raise SpawnboxError(status, text)
        return {} if not text else json.loads(text)

    def _raw_request(
        self,
        method: str,
        path: str,
        body: bytes | None = None,
        content_type: str | None = None,
        extra_headers: dict[str, str] | None = None,
    ) -> tuple[int, bytes]:
        status, _, data = self._send(method, path, body, content_type, extra_headers)
        return status, data

    def _send(
        self,
        method: str,
        path: str,
        body: bytes | None = None,
        content_type: str | None = None,
        extra_headers: dict[str, str] | None = None,
        timeout_s: float | None = None,
    ) -> tuple[int, Mapping[str, str], bytes]:
        url = f"{self.base_url}{path}"
        headers: dict[str, str] = dict(extra_headers or {})
        if self.api_key:
            headers["Authorization"] = f"Bearer {self.api_key}"
        if content_type is not None:
            headers["Content-Type"] = content_type

        attempt = 0
        while True:
            req = urllib.request.Request(url, data=body, headers=headers, method=method)
            try:
                with urllib.request.urlopen(
                    req, timeout=self.timeout_s if timeout_s is None else timeout_s
                ) as resp:
                    status = resp.status
                    reply_headers = resp.headers
                    data = resp.read()
            except urllib.error.HTTPError as err:
                status = err.code
                reply_headers = err.headers
                data = err.read()
                err.close()

            if status in (429, 502, 503, 504) and attempt < self.max_retries:
                attempt += 1
                time.sleep(0.1 * attempt)
                continue
            return status, reply_headers, data


class AsyncCodeInterpreter:
    def __init__(self, inner: CodeInterpreter) -> None:
        self._inner = inner

    async def run_code(
        self, code: str, *, context_id: str = "default", timeout_s: float = 30.0
    ) -> dict[str, Any]:
        return await asyncio.to_thread(
            self._inner.run_code, code, context_id=context_id, timeout_s=timeout_s
        )

    async def interrupt(self, *, context_id: str = "default") -> dict[str, Any]:
        return await asyncio.to_thread(self._inner.interrupt, context_id=context_id)

    async def restart(self, *, context_id: str = "default") -> dict[str, Any]:
        return await asyncio.to_thread(self._inner.restart, context_id=context_id)


class AsyncSandboxBrowser:
    def __init__(self, inner: SandboxBrowser) -> None:
        self._inner = inner

    async def cdp_url(self, *, access: str = "token") -> dict[str, Any]:
        return await asyncio.to_thread(self._inner.cdp_url, access=access)

    async def live_view_url(self, *, access: str = "token") -> dict[str, Any]:
        return await asyncio.to_thread(self._inner.live_view_url, access=access)

    async def screenshot(self) -> dict[str, Any]:
        return await asyncio.to_thread(self._inner.screenshot)

    async def click(self, x: int, y: int, *, button: int = 1) -> dict[str, Any]:
        return await asyncio.to_thread(self._inner.click, x, y, button=button)

    async def double_click(self, x: int, y: int) -> dict[str, Any]:
        return await asyncio.to_thread(self._inner.double_click, x, y)

    async def move(self, x: int, y: int) -> dict[str, Any]:
        return await asyncio.to_thread(self._inner.move, x, y)

    async def type(self, text: str, *, delay_ms: int = 12) -> dict[str, Any]:
        return await asyncio.to_thread(self._inner.type, text, delay_ms=delay_ms)

    async def key(self, key: str) -> dict[str, Any]:
        return await asyncio.to_thread(self._inner.key, key)

    async def scroll(self, delta_y: int) -> dict[str, Any]:
        return await asyncio.to_thread(self._inner.scroll, delta_y)


class AsyncSandbox:
    def __init__(self, client: AsyncSpawnboxClient, inner: Sandbox) -> None:
        self._client = client
        self._inner = inner
        self.info = inner.info
        self.id = inner.id

    async def __aenter__(self) -> AsyncSandbox:
        return self

    async def __aexit__(self, exc_type: Any, exc: Any, tb: Any) -> None:
        await self.delete()

    async def exec(self, cmd: str, **kwargs: Any) -> dict[str, Any]:
        return await asyncio.to_thread(self._inner.exec, cmd, **kwargs)

    async def exec_stream(
        self, cmd: str, **kwargs: Any
    ) -> AsyncIterator[dict[str, Any]]:
        iterator = await asyncio.to_thread(self._inner.exec_stream, cmd, **kwargs)
        sentinel = object()
        while True:
            item = await asyncio.to_thread(next, iterator, sentinel)
            if item is sentinel:
                break
            yield item  # type: ignore[misc]

    async def start_job(self, cmd: str, **kwargs: Any) -> dict[str, Any]:
        return await asyncio.to_thread(self._inner.start_job, cmd, **kwargs)

    async def list_jobs(self) -> list[dict[str, Any]]:
        return await asyncio.to_thread(self._inner.list_jobs)

    async def get_job(self, job_id: str) -> dict[str, Any] | None:
        return await asyncio.to_thread(self._inner.get_job, job_id)

    async def cancel_job(self, job_id: str) -> dict[str, Any]:
        return await asyncio.to_thread(self._inner.cancel_job, job_id)

    async def job_output(self, job_id: str, **kwargs: Any) -> JobOutput:
        return await asyncio.to_thread(self._inner.job_output, job_id, **kwargs)

    def code_interpreter(self, *, port: int = 8888) -> AsyncCodeInterpreter:
        return AsyncCodeInterpreter(self._inner.code_interpreter(port=port))

    def browser(
        self,
        *,
        cdp_port: int = 9222,
        vnc_port: int = 6080,
        api_port: int = 6081,
    ) -> AsyncSandboxBrowser:
        return AsyncSandboxBrowser(
            self._inner.browser(
                cdp_port=cdp_port, vnc_port=vnc_port, api_port=api_port
            )
        )

    async def read_file(self, path: str) -> bytes:
        return await asyncio.to_thread(self._inner.read_file, path)

    async def read_text_file(self, path: str, encoding: str = "utf-8") -> str:
        return await asyncio.to_thread(self._inner.read_text_file, path, encoding)

    async def write_file(self, path: str, content: str | bytes) -> None:
        await asyncio.to_thread(self._inner.write_file, path, content)

    async def list_files(self, path: str) -> Any:
        return await asyncio.to_thread(self._inner.list_files, path)

    async def delete_file(self, path: str) -> None:
        await asyncio.to_thread(self._inner.delete_file, path)

    async def upload_archive(
        self, path: str, tar_zst: bytes, *, user: str | None = None
    ) -> dict[str, Any]:
        return await asyncio.to_thread(
            self._inner.upload_archive, path, tar_zst, user=user
        )

    async def download_archive(
        self, path: str, *, user: str | None = None
    ) -> bytes:
        return await asyncio.to_thread(
            self._inner.download_archive, path, user=user
        )

    async def fork(self, *, count: int | None = None) -> dict[str, Any]:
        raw = await asyncio.to_thread(self._inner.fork, count=count)
        return {
            "sandboxes": [
                AsyncSandbox(self._client, sb) for sb in raw.get("sandboxes", [])
            ],
            "failed": raw.get("failed", []),
        }

    async def snapshot(self, name: str) -> dict[str, Any]:
        return await asyncio.to_thread(self._inner.snapshot, name)

    async def pause(self) -> dict[str, Any]:
        return await asyncio.to_thread(self._inner.pause)

    async def resume(self) -> dict[str, Any]:
        return await asyncio.to_thread(self._inner.resume)

    async def publish_port(
        self, port: int, *, access: str | None = None
    ) -> dict[str, Any]:
        return await asyncio.to_thread(
            self._inner.publish_port, port, access=access
        )

    async def list_ports(self) -> dict[str, Any]:
        return await asyncio.to_thread(self._inner.list_ports)

    async def unpublish_port(self, port: int) -> bool:
        return await asyncio.to_thread(self._inner.unpublish_port, port)

    async def port_ready(
        self, port: int, *, wait_s: int | None = None
    ) -> bool:
        return await asyncio.to_thread(
            self._inner.port_ready, port, wait_s=wait_s
        )

    async def list_services(self) -> dict[str, Any]:
        return await asyncio.to_thread(self._inner.list_services)

    async def restart_service(self, name: str) -> None:
        await asyncio.to_thread(self._inner.restart_service, name)

    async def service_logs(self, name: str) -> str:
        return await asyncio.to_thread(self._inner.service_logs, name)

    async def git_clone(self, url: str, **kwargs: Any) -> dict[str, Any]:
        return await asyncio.to_thread(self._inner.git_clone, url, **kwargs)

    async def events(self, *, limit: int | None = None) -> dict[str, Any]:
        return await asyncio.to_thread(self._inner.events, limit=limit)

    async def delete(self) -> bool:
        return await asyncio.to_thread(self._inner.delete)


class AsyncSpawnboxClient:
    def __init__(
        self,
        base_url: str,
        api_key: str = "",
        *,
        max_retries: int = 2,
        timeout_s: float = 60.0,
    ) -> None:
        self._sync = SpawnboxClient(
            base_url, api_key, max_retries=max_retries, timeout_s=timeout_s
        )

    async def create_sandbox(
        self, template: str, **kwargs: Any
    ) -> AsyncSandbox:
        sb = await asyncio.to_thread(
            self._sync.create_sandbox, template, **kwargs
        )
        return AsyncSandbox(self, sb)

    async def get_sandbox(self, sandbox_id: str) -> dict[str, Any] | None:
        return await asyncio.to_thread(self._sync.get_sandbox, sandbox_id)

    async def list_sandboxes(
        self, *, labels: dict[str, str] | None = None
    ) -> list[dict[str, Any]]:
        return await asyncio.to_thread(self._sync.list_sandboxes, labels=labels)

    async def delete_sandbox(self, sandbox_id: str) -> bool:
        return await asyncio.to_thread(self._sync.delete_sandbox, sandbox_id)

    async def create_volume(
        self,
        name: str,
        *,
        size_gib: int | None = None,
        from_backup: str | None = None,
    ) -> dict[str, Any]:
        return await asyncio.to_thread(
            self._sync.create_volume, name, size_gib=size_gib, from_backup=from_backup
        )

    async def create_volume_backup(self, name: str) -> dict[str, Any]:
        return await asyncio.to_thread(self._sync.create_volume_backup, name)

    async def list_volume_backups(self, name: str) -> dict[str, Any]:
        return await asyncio.to_thread(self._sync.list_volume_backups, name)

    async def get_volume_backup(
        self, name: str, backup_id: str
    ) -> dict[str, Any] | None:
        return await asyncio.to_thread(self._sync.get_volume_backup, name, backup_id)

    async def delete_volume_backup(self, name: str, backup_id: str) -> bool:
        return await asyncio.to_thread(self._sync.delete_volume_backup, name, backup_id)

    async def restore_volume(self, name: str, backup_id: str) -> dict[str, Any]:
        return await asyncio.to_thread(self._sync.restore_volume, name, backup_id)

    async def list_volumes(self) -> Any:
        return await asyncio.to_thread(self._sync.list_volumes)

    async def get_volume(self, name: str) -> dict[str, Any] | None:
        return await asyncio.to_thread(self._sync.get_volume, name)

    async def delete_volume(self, name: str) -> bool:
        return await asyncio.to_thread(self._sync.delete_volume, name)

    async def list_templates(self) -> Any:
        return await asyncio.to_thread(self._sync.list_templates)

    async def get_template(self, name: str) -> dict[str, Any] | None:
        return await asyncio.to_thread(self._sync.get_template, name)

    async def put_template(self, spec: dict[str, Any]) -> dict[str, Any]:
        return await asyncio.to_thread(self._sync.put_template, spec)

    async def delete_template(self, name: str) -> bool:
        return await asyncio.to_thread(self._sync.delete_template, name)

    async def list_secrets(self) -> Any:
        return await asyncio.to_thread(self._sync.list_secrets)

    async def upsert_secret(self, spec: dict[str, Any]) -> dict[str, Any]:
        return await asyncio.to_thread(self._sync.upsert_secret, spec)

    async def delete_secret(self, name: str) -> bool:
        return await asyncio.to_thread(self._sync.delete_secret, name)

    async def list_events(self, *, limit: int | None = None) -> dict[str, Any]:
        return await asyncio.to_thread(self._sync.list_events, limit=limit)
