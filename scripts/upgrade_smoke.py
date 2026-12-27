#!/usr/bin/env python3
"""Upgrades a server between two releases while sandboxes are created all the
time. Uses only the standard library. Prints a JSON report with every create
and exits non-zero if a check failed.

Usage: upgrade_smoke.py --old <release dir> --new <release dir>
         [--backend firecracker|gvisor] [--data-dir <dir>] [--port <port>]

A release dir has bin/spawn-api, bin/firecracker, bin/jailer, bin/runsc,
vmlinux and rootfs.ext4, as in a release archive. Needs root through sudo and
internet access. The data directory is deleted first."""

import argparse
import http.client
import json
import os
import subprocess
import sys
import threading
import time

parser = argparse.ArgumentParser()
parser.add_argument("--old", required=True)
parser.add_argument("--new", required=True)
parser.add_argument("--backend", default="firecracker", choices=["firecracker", "gvisor"])
parser.add_argument("--data-dir", default=os.path.expanduser("~/.cache/spawnbox/upgrade"))
parser.add_argument("--port", type=int, default=18090)
args = parser.parse_args()

TEMPLATES = ("up-app", "up-image", "up-snapshot", "base")
MARKERS = {"up-app": "from-setup", "up-image": "from-image", "up-snapshot": "from-snapshot"}
report = {"backend": args.backend, "failed": [], "checks": []}
log = open(args.data_dir.rstrip("/") + ".log", "wb")
began = time.monotonic()
key = ""


def request(method, path, body=None, timeout=120):
    conn = http.client.HTTPConnection("127.0.0.1", args.port, timeout=timeout)
    try:
        conn.request(
            method,
            path,
            body=None if body is None else json.dumps(body),
            headers={"Authorization": "Bearer " + key, "Content-Type": "application/json"},
        )
        response = conn.getresponse()
        raw = response.read()
    finally:
        conn.close()
    try:
        return response.status, json.loads(raw) if raw else None
    except json.JSONDecodeError:
        return response.status, raw.decode(errors="replace")


def check(name, ok, detail=None):
    report["checks" if ok else "failed"].append(name if ok else {"check": name, "detail": detail})
    print(("ok      " if ok else "FAILED  ") + name, file=sys.stderr)


def need(name, ok, detail=None, quiet=False):
    if not (ok and quiet):
        check(name, ok, detail)
    if not ok:
        raise SystemExit(f"cannot go on: {name}: {detail!r}")


class Server:
    def __init__(self, release):
        self.api = os.path.join(release, "bin/spawn-api")
        self.pidfile = args.data_dir + "/server.pid"
        command = [
            self.api, "serve", "--backend", args.backend,
            "--runsc", f"{release}/bin/runsc",
            "--firecracker", f"{release}/bin/firecracker",
            "--jailer", f"{release}/bin/jailer",
            "--kernel", f"{release}/vmlinux",
            "--rootfs", f"{release}/rootfs.ext4",
            "--data-dir", args.data_dir,
            "--listen", f"127.0.0.1:{args.port}",
            "--preview-listen", f"127.0.0.1:{args.port + 1}",
            "--preview-url", f"http://{{label}}.localhost:{args.port + 1}",
        ]
        shell = 'echo $$ > "$1" && shift && exec "$@"'
        self.process = subprocess.Popen(
            ["sudo", "bash", "-c", shell, "_", self.pidfile, *command], stdout=log, stderr=log
        )
        for _ in range(1800):
            try:
                if request("GET", "/healthz", timeout=2)[0] == 200:
                    return
            except OSError:
                pass
            if self.process.poll() is not None:
                break
            time.sleep(0.1)
        raise SystemExit(f"the server did not start; see {log.name}")

    def stop(self):
        pid = subprocess.run(["sudo", "cat", self.pidfile], capture_output=True, text=True).stdout.strip()
        if pid:
            subprocess.run(["sudo", "kill", "-TERM", pid], check=False)
        self.process.wait(timeout=180)


def run(sandbox, cmd):
    status, body = request("POST", f"/v1/sandboxes/{sandbox}/exec", {"cmd": cmd})
    return body.get("stdout", body) if status == 200 else (status, body)


def template(name):
    query = "?tenant=default" if name == "up-snapshot" else ""
    status, body = request("GET", f"/v1/templates/{name}{query}")
    need(f"get template {name}", status == 200, (status, body), quiet=True)
    return body


def builds():
    return {name: template(name)["current_build"] for name in TEMPLATES}


def wait_ready(name, build):
    while True:
        state = request("GET", f"/v1/templates/{name}/builds/{build}")[1]
        if state["state"] not in ("queued", "building"):
            return state
        time.sleep(1)


def put(spec):
    status, body = request("POST", "/v1/templates", spec)
    need(f"save {spec['name']}", status == 202, (status, body))
    state = wait_ready(spec["name"], body["build"]["id"])
    need(f"build {spec['name']}", state["state"] == "ready", state)


def create(body):
    status, sandbox = request("POST", "/v1/sandboxes", body)
    need(f"create {body}", status == 201, (status, sandbox))
    return sandbox


class Creates(threading.Thread):
    def __init__(self):
        super().__init__(daemon=True)
        self.stopping = threading.Event()
        self.rows = []

    def one(self, name):
        started = time.monotonic()
        row = {"at_s": round(started - began, 1), "template": name}
        try:
            status, body = request("POST", "/v1/sandboxes", {"template": name})
            row["status"] = status
            row["create_ms"] = round((time.monotonic() - started) * 1000)
            if status == 201:
                row["build"] = body["build"]
                row["marker"] = str(run(body["id"], "cat /opt/marker 2>/dev/null || echo base")).strip()
                request("DELETE", f"/v1/sandboxes/{body['id']}")
            else:
                row["error"] = body.get("error", {}).get("code") if isinstance(body, dict) else body
        except (OSError, http.client.HTTPException) as error:
            row["status"] = 0
            row["error"] = type(error).__name__
        self.rows.append(row)

    def run(self):
        turn = 0
        while not self.stopping.is_set():
            self.one(TEMPLATES[turn % len(TEMPLATES)])
            turn += 1
            self.stopping.wait(0.5)


def main():
    global key
    subprocess.run(["sudo", "rm", "-rf", args.data_dir], check=True)
    os.makedirs(args.data_dir)
    old_api = os.path.join(args.old, "bin/spawn-api")
    key = subprocess.run(
        ["sudo", old_api, "create-key", "--data-dir", args.data_dir],
        check=True, capture_output=True, text=True,
    ).stdout.strip().splitlines()[-1]
    for name, release in (("old_version", args.old), ("new_version", args.new)):
        report[name] = subprocess.run(
            [os.path.join(release, "bin/spawn-api"), "--version"], capture_output=True, text=True
        ).stdout.strip()

    server = Server(args.old)
    creates = Creates()
    try:
        put({"name": "up-app", "setup": ["sleep 20; echo from-setup > /opt/marker"]})
        put({"name": "up-image", "base": "docker.io/library/debian:13-slim", "setup": ["echo from-image > /opt/marker"]})
        source = create({"template": "base"})["id"]
        run(source, "true")
        status, body = request(
            "POST", f"/v1/sandboxes/{source}/exec",
            {"cmd": "mkdir -p /opt; echo from-snapshot > /opt/marker", "user": "root"},
        )
        need("write the snapshot marker", status == 200 and body["exit_code"] == 0, body)
        status, body = request("POST", f"/v1/sandboxes/{source}:snapshot", {"name": "up-snapshot"})
        need("save the snapshot template", status in (200, 201, 202), (status, body))
        request("DELETE", f"/v1/sandboxes/{source}")

        paused = create({"template": "up-app"})["id"]
        run(paused, "echo kept > /tmp/kept")
        status, body = request("POST", f"/v1/sandboxes/{paused}:pause", {})
        need("pause a sandbox", status == 200, (status, body))

        before = builds()
        report["builds_before"] = before
        creates.start()
        time.sleep(8)
        report["stopped_at_s"] = round(time.monotonic() - began, 1)
        server.stop()
        server = Server(args.new)
        up = time.monotonic() - began
        report["serving_again_at_s"] = round(up, 1)

        replaced = {}
        rebuilt = [name for name in TEMPLATES if name != "up-snapshot"]
        while len(replaced) < len(rebuilt) and time.monotonic() - began < up + 1200:
            for name in rebuilt:
                if name not in replaced and template(name)["current_build"] not in (before[name], None):
                    replaced[name] = round(time.monotonic() - began, 1)
            time.sleep(0.5)
        report["replaced_at_s"] = replaced
        time.sleep(8)
        creates.stopping.set()
        creates.join()

        after = builds()
        report["builds_after"] = after
        for name in rebuilt:
            check(f"{name} has a new build", after[name] not in (before[name], None), after)
        check("the snapshot template keeps its build", after["up-snapshot"] == before["up-snapshot"], after)

        served = [row for row in creates.rows if row["at_s"] > up]
        for name in TEMPLATES:
            mine = [row for row in served if row["template"] == name]
            bad = [row for row in mine if row["status"] != 201]
            check(f"every create of {name} worked after the restart", mine and not bad, bad[:5])
            wrong = [row for row in mine if row.get("marker") != MARKERS.get(name, "base")]
            check(f"every sandbox of {name} has its files", mine and not wrong, wrong[:5])
        for name in rebuilt:
            early = {row.get("build") for row in served if row["template"] == name and row["at_s"] < replaced.get(name, 0) - 3}
            check(f"{name} used the old build until the new one was ready", early == {before[name]}, sorted(map(str, early)))

        kept = run(paused, "cat /tmp/kept")
        check("a sandbox paused before the upgrade resumes", kept == "kept\n", kept)
        request("DELETE", f"/v1/sandboxes/{paused}")

        server.stop()
        server = Server(args.new)
        time.sleep(3)
        check("another restart builds nothing again", builds() == after, builds())
        for name in TEMPLATES:
            creates.one(name)
            check(f"{name} starts after another restart", creates.rows[-1]["status"] == 201, creates.rows[-1])
    finally:
        creates.stopping.set()
        report["creates"] = creates.rows
        server.stop()
        print(json.dumps(report, indent=2))
    if report["failed"]:
        raise SystemExit(f"{len(report['failed'])} checks failed; server log: {log.name}")
    print("upgrade: ok", file=sys.stderr)


main()
