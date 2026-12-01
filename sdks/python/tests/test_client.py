from __future__ import annotations

import asyncio
import http.server
import json
import threading
import unittest

from spawnbox import AsyncSpawnboxClient, SpawnboxClient, SpawnboxError


class MockHandler(http.server.BaseHTTPRequestHandler):
    requests_seen: list[tuple[str, str, str | None]] = []

    def log_message(self, format: str, *args: object) -> None:
        return

    def _dispatch(self, method: str) -> None:
        length = int(self.headers.get("Content-Length", "0"))
        body = self.rfile.read(length) if length > 0 else b""
        self.requests_seen.append((method, self.path, self.headers.get("Authorization")))

        if method == "POST" and self.path == "/v1/sandboxes":
            self._send_json(201, {"id": "sbx_py1", "state": "running"})
        elif (
            method == "POST"
            and self.path == "/v1/sandboxes/sbx_py1/exec"
            and self.headers.get("Accept") == "text/event-stream"
        ):
            payload = b'event: stdout\ndata: {"chunk":"hi"}\n\nevent: exit\ndata: {"exit_code":0}\n\n'
            self.send_response(200)
            self.send_header("Content-Type", "text/event-stream")
            self.send_header("Content-Length", str(len(payload)))
            self.end_headers()
            self.wfile.write(payload)
        elif method == "POST" and self.path == "/v1/sandboxes/sbx_py1/exec":
            parsed = json.loads(body.decode("utf-8"))
            cmd = parsed.get("cmd", "")
            if "127.0.0.1:8888/exec" in cmd:
                self._send_json(
                    200,
                    {
                        "exit_code": 0,
                        "stdout": json.dumps(
                            {
                                "context_id": "default",
                                "stdout": "42\n",
                                "stderr": "",
                                "results": [],
                                "error": None,
                            }
                        ),
                        "stderr": "",
                    },
                )
            elif "127.0.0.1:6081/screenshot" in cmd:
                self._send_json(
                    200,
                    {
                        "exit_code": 0,
                        "stdout": json.dumps({"format": "png", "base64": "AAAA"}),
                        "stderr": "",
                    },
                )
            else:
                self._send_json(200, {"exit_code": 0, "stdout": "hello\n", "stderr": ""})
        elif method == "POST" and self.path == "/v1/sandboxes/sbx_py1/ports":
            self._send_json(200, {"url": "https://preview.example/cdp"})
        elif method == "POST" and self.path == "/v1/volumes":
            self._send_json(201, {"name": "skills", "size_gib": 2})
        elif method == "PUT" and self.path == "/v1/sandboxes/sbx_py1/files:archive?path=%2Fwork":
            self._send_json(200, {"path": "/work", "entries": 2, "bytes": len(body)})
        elif method == "GET" and self.path == "/v1/sandboxes/sbx_py1/files:archive?path=%2Fwork":
            self.send_response(200)
            self.send_header("Content-Type", "application/zstd")
            self.end_headers()
            self.wfile.write(b"zstd-payload")
        elif method == "POST" and self.path == "/v1/sandboxes/sbx_py1:fork":
            self._send_json(201, {"sandboxes": [{"id": "sbx_py_fork", "state": "running"}], "failed": []})
        elif method == "DELETE" and self.path == "/v1/sandboxes/sbx_py1":
            self.send_response(204)
            self.end_headers()
        elif method == "GET" and self.path == "/v1/sandboxes/missing":
            self._send_json(404, {"error": "not found"})
        else:
            self._send_json(403, {"error": "forbidden"})

    def _send_json(self, status: int, payload: object) -> None:
        encoded = json.dumps(payload).encode("utf-8")
        self.send_response(status)
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(encoded)))
        self.end_headers()
        self.wfile.write(encoded)

    def do_GET(self) -> None:
        self._dispatch("GET")

    def do_POST(self) -> None:
        self._dispatch("POST")

    def do_PUT(self) -> None:
        self._dispatch("PUT")

    def do_DELETE(self) -> None:
        self._dispatch("DELETE")


class SpawnboxClientTests(unittest.TestCase):
    server: http.server.HTTPServer
    thread: threading.Thread
    base_url: str

    @classmethod
    def setUpClass(cls) -> None:
        MockHandler.requests_seen = []
        cls.server = http.server.HTTPServer(("127.0.0.1", 0), MockHandler)
        port = cls.server.server_address[1]
        cls.base_url = f"http://127.0.0.1:{port}"
        cls.thread = threading.Thread(target=cls.server.serve_forever, daemon=True)
        cls.thread.start()

    @classmethod
    def tearDownClass(cls) -> None:
        cls.server.shutdown()
        cls.server.server_close()

    def test_sandbox_lifecycle_and_archives(self) -> None:
        client = SpawnboxClient(self.base_url, "sbx_key")
        with client.create_sandbox("python") as sb:
            self.assertEqual(sb.id, "sbx_py1")
            res = sb.exec("echo hello")
            self.assertEqual(res["exit_code"], 0)
            self.assertEqual(res["stdout"], "hello\n")

            summary = sb.upload_archive("/work", b"12345")
            self.assertEqual(summary, {"path": "/work", "entries": 2, "bytes": 5})

            downloaded = sb.download_archive("/work")
            self.assertEqual(downloaded, b"zstd-payload")

            forked = sb.fork(count=1)
            self.assertEqual(forked["sandboxes"][0].id, "sbx_py_fork")

        self.assertIsNone(client.get_sandbox("missing"))
        self.assertEqual(MockHandler.requests_seen[0][2], "Bearer sbx_key")

    def test_raises_spawnbox_error(self) -> None:
        client = SpawnboxClient(self.base_url, "sbx_key", max_retries=0)
        with self.assertRaises(SpawnboxError) as ctx:
            client.list_templates()
        self.assertEqual(ctx.exception.status, 403)

    def test_async_client_stream_and_helpers(self) -> None:
        async def run() -> None:
            client = AsyncSpawnboxClient(self.base_url, "sbx_key")
            async with await client.create_sandbox("code-interpreter") as sb:
                events = [
                    ev
                    async for ev in sb.exec_stream("echo hi", no_new_privs=True)
                ]
                self.assertEqual(len(events), 2)
                self.assertEqual(events[0]["event"], "stdout")
                self.assertEqual(events[1]["data"], {"exit_code": 0})

                code_res = await sb.code_interpreter().run_code("print(42)")
                self.assertEqual(code_res["stdout"], "42\n")

                cdp = await sb.browser().cdp_url()
                self.assertEqual(cdp["ws_url"], "wss://preview.example/cdp")

                shot = await sb.browser().screenshot()
                self.assertEqual(shot["base64"], "AAAA")

            vol = await client.create_volume("skills", size_gib=2)
            self.assertEqual(vol["name"], "skills")

        asyncio.run(run())


if __name__ == "__main__":
    unittest.main()
