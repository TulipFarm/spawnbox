from __future__ import annotations

import json
import time
import urllib.error
import urllib.parse
import urllib.request
from typing import Any


class SpawnboxError(Exception):
    def __init__(self, status: int, body: str, message: str | None = None) -> None:
        super().__init__(message or f"Spawnbox API error ({status}): {body}")
        self.status = status
        self.body = body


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
        return self._client.exec(self.id, payload)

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

    def pause(self) -> dict[str, Any]:
        return self._client.pause_sandbox(self.id)

    def resume(self) -> dict[str, Any]:
        return self._client.resume_sandbox(self.id)

    def publish_port(
        self, port: int, *, access: str | None = None
    ) -> dict[str, Any]:
        return self._client.publish_port(self.id, port, access=access)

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
        env: dict[str, str] | None = None,
        secrets: list[str] | None = None,
        egress: dict[str, Any] | None = None,
        volumes: list[dict[str, Any]] | None = None,
        extra: dict[str, Any] | None = None,
    ) -> Sandbox:
        payload: dict[str, Any] = {"template": template}
        if timeout_s is not None:
            payload["timeout_s"] = timeout_s
        if idle_pause_s is not None:
            payload["idle_pause_s"] = idle_pause_s
        if env is not None:
            payload["env"] = env
        if secrets is not None:
            payload["secrets"] = secrets
        if egress is not None:
            payload["egress"] = egress
        if volumes is not None:
            payload["volumes"] = volumes
        if extra:
            payload.update(extra)
        info = self._request_json("POST", "/v1/sandboxes", payload)
        return Sandbox(self, info)

    def get_sandbox(self, sandbox_id: str) -> dict[str, Any] | None:
        status, body = self._raw_request("GET", f"/v1/sandboxes/{urllib.parse.quote(sandbox_id, safe='')}")
        if status == 404:
            return None
        return self._parse_json(status, body)

    def list_sandboxes(self) -> list[dict[str, Any]]:
        data = self._request_json("GET", "/v1/sandboxes")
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

    def list_templates(self) -> Any:
        return self._request_json("GET", "/v1/templates")

    def put_template(self, spec: dict[str, Any]) -> dict[str, Any]:
        return self._request_json("POST", "/v1/templates", spec)

    def upsert_secret(self, spec: dict[str, Any]) -> dict[str, Any]:
        return self._request_json("POST", "/v1/secrets", spec)

    def _request_json(
        self, method: str, path: str, payload: dict[str, Any] | None = None
    ) -> Any:
        raw = None if payload is None else json.dumps(payload).encode("utf-8")
        content_type = None if payload is None else "application/json"
        status, body = self._raw_request(method, path, raw, content_type)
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
    ) -> tuple[int, bytes]:
        url = f"{self.base_url}{path}"
        headers: dict[str, str] = {}
        if self.api_key:
            headers["Authorization"] = f"Bearer {self.api_key}"
        if content_type is not None:
            headers["Content-Type"] = content_type

        attempt = 0
        while True:
            req = urllib.request.Request(url, data=body, headers=headers, method=method)
            try:
                with urllib.request.urlopen(req, timeout=self.timeout_s) as resp:
                    status = resp.status
                    data = resp.read()
            except urllib.error.HTTPError as err:
                status = err.code
                data = err.read()
                err.close()

            if status in (429, 502, 503, 504) and attempt < self.max_retries:
                attempt += 1
                time.sleep(0.1 * attempt)
                continue
            return status, data
