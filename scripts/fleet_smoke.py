#!/usr/bin/env python3
"""End-to-end checks for repeated creates, background jobs, terminal jobs,
volume backups and tenant limits on a fleet of two real hosts. Uses only the
standard library. Prints a JSON report and exits non-zero on the first failed
check.

It starts a gVisor primary on one host and a Firecracker worker on the other
over ssh, so a `microvm-only` tenant always lands on the worker. A small TCP
proxy in front of the worker drops replies on demand, after the worker got the
request. Do not run it while the installed service runs on these hosts.

Each host needs the artifacts of `scripts/build-artifacts.sh` and a built
`spawn-api`; the ssh user needs passwordless sudo.

With --old-worker-bin, the worker first runs that older release against the
new primary, and is then upgraded in place."""

import argparse
import concurrent.futures
import http.client
import json
import shlex
import subprocess
import sys
import threading
import time
import urllib.parse

from smoke_websocket import WebSocket

PROXY = r'''
import os, socket, sys, threading, time
listen, target, mode_file = int(sys.argv[1]), int(sys.argv[2]), sys.argv[3]
lock = threading.Lock()

def mode():
    with lock:
        with open(mode_file) as f:
            found = f.read().strip()
        if found.endswith("-once"):
            with open(mode_file, "w") as f:
                f.write("pass")
        return found.removesuffix("-once")

def close(*socks):
    for s in socks:
        try:
            s.shutdown(socket.SHUT_RDWR)
        except OSError:
            pass
        s.close()

def serve(client):
    chosen = mode()
    server = socket.create_connection((sys.argv[4], target))
    mute = threading.Event()
    chunks = 0

    def down():
        try:
            while data := server.recv(65536):
                if chosen == "late" and chunks > 1:
                    time.sleep(8)
                if not mute.is_set():
                    client.sendall(data)
        except OSError:
            pass
        if chosen != "hold":
            close(client, server)

    threading.Thread(target=down, daemon=True).start()
    try:
        while data := client.recv(65536):
            chunks += 1
            if chunks == 2 and chosen in ("lose", "cut", "hold"):
                mute.set()
                wait = {"lose": 4, "cut": 0.05}.get(chosen)
                if wait is not None:
                    threading.Timer(wait, close, [client]).start()
            server.sendall(data)
    except OSError:
        pass
    if chosen in ("lose", "cut"):
        time.sleep(5)
    close(client, server)

s = socket.create_server(("0.0.0.0", listen), backlog=64)
while True:
    conn, _ = s.accept()
    threading.Thread(target=serve, args=(conn,), daemon=True).start()
'''

COUNT = r'''
import json, sqlite3, sys
db = sqlite3.connect(f"file:{sys.argv[1]}/spawnbox.db?mode=ro", uri=True)
rows = db.execute("SELECT id, state, labels FROM sandboxes").fetchall()
print(json.dumps([[i, s] for i, s, l in rows if json.loads(l or "{}").get("job") == sys.argv[2]]))
'''

KILL = r'''
import json, sqlite3, subprocess, sys, time
pid = subprocess.check_output(["systemctl", "show", "-p", "MainPID", "--value", "sbx-fleet"], text=True).strip()
db = sqlite3.connect(f"file:{sys.argv[1]}/spawnbox.db?mode=ro", uri=True, isolation_level=None)
print("watching", flush=True)
end = time.monotonic() + 60
while time.monotonic() < end:
    rows = db.execute("SELECT labels FROM sandboxes WHERE state = 'starting'").fetchall()
    if any(json.loads(l or "{}").get("job") == sys.argv[2] for l, in rows):
        subprocess.run(["kill", "-KILL", pid], check=True)
        break
'''

FORWARD = r'''
import http.client, json, sys, threading
asks = json.load(sys.stdin)
gate = threading.Barrier(len(asks["targets"]))
answers = [None] * len(asks["targets"])

def ask(i, target):
    conn = http.client.HTTPConnection("127.0.0.1", 18082, timeout=90)
    conn.connect()
    gate.wait()
    conn.request("GET", "/", headers={"X-Spawnbox-Key": asks["key"], "X-Spawnbox-Target": target})
    resp = conn.getresponse()
    answers[i] = [resp.status, resp.getheader("X-Spawnbox-Error"), resp.read().decode()]

threads = [threading.Thread(target=ask, args=at) for at in enumerate(asks["targets"])]
for t in threads:
    t.start()
for t in threads:
    t.join()
print(json.dumps(answers))
'''

HOOK = r'''#!/bin/sh
echo "$SPAWNBOX_ACTION $SPAWNBOX_REQUEST_ID $SPAWNBOX_JOIN_TOKEN $SPAWNBOX_PRIMARY_CA_SHA256" >> /var/tmp/spawnbox-fleet-scale.log
cat >/dev/null
'''

report = {"checks": []}


def check(name, ok, detail=None):
    report["checks"].append(name)
    print(f"{'ok  ' if ok else 'FAIL'} {name}", file=sys.stderr, flush=True)
    if not ok:
        print(json.dumps(report, indent=2))
        sys.exit(f"FAILED: {name}: {detail!r}")


def until(name, limit_s, probe):
    end = time.monotonic() + limit_s
    while True:
        got = probe()
        if got:
            return got
        if time.monotonic() > end:
            check(name, False, got)
        time.sleep(0.5)


class Host:
    def __init__(self, args, target, address):
        self.ssh = ["ssh", *(["-F", args.ssh_config] if args.ssh_config else []), target]
        self.address = address

    def run(self, command, stdin=None, ok=True):
        done = subprocess.run([*self.ssh, command], input=stdin, text=True, capture_output=True, timeout=300)
        if ok and done.returncode != 0:
            sys.exit(f"{command}: {done.stderr.strip()}")
        return done.stdout.strip()

    def start(self, unit, argv, env=None):
        props = ["KillMode=mixed", "TimeoutStopSec=120", "LimitNOFILE=1048576"]
        props += [f"Environment={k}={v}" for k, v in (env or {}).items()]
        flags = [part for p in props for part in ("-p", p)]
        self.run(shlex.join(["sudo", "systemd-run", "-q", f"--unit={unit}", "--collect", *flags, *argv]))

    def stop(self, unit, signal=None):
        if signal:
            self.run(f"sudo systemctl kill --kill-whom=main -s {signal} {unit}", ok=False)
        else:
            self.run(f"sudo systemctl stop {unit}", ok=False)
        self.stopped(unit)

    def stopped(self, unit):
        gone = f"systemctl is-active {unit}"
        until(f"{unit} stops", 120, lambda: self.run(gone, ok=False) not in ("active", "deactivating"))

    def crash_during(self, unit, start):
        crash = subprocess.Popen(
            [*self.ssh, f"read _; sudo systemctl kill --kill-whom=main -s KILL {unit}"],
            stdin=subprocess.PIPE, text=True)
        time.sleep(1.5)
        got = start()
        crash.communicate("\n")
        self.stopped(unit)
        return got


class Fleet:
    def __init__(self, args):
        self.args = args
        self.primary = Host(args, args.primary, args.primary_address)
        self.worker = Host(args, args.worker, args.worker_address)
        self.data = "/var/tmp/spawnbox-fleet-smoke"
        self.store = "/var/tmp/spawnbox-fleet-store"
        self.tunnel = None
        self.key = None
        self.worker_bin = args.bin
        self.join = {}

    def argv(self, binary, backend):
        a = self.args.artifacts
        return [
            binary, "serve", "--backend", backend, "--runsc", f"{a}/bin/runsc",
            "--firecracker", f"{a}/bin/firecracker", "--jailer", f"{a}/bin/jailer",
            "--kernel", f"{a}/vmlinux", "--rootfs", f"{a}/rootfs.ext4", "--data-dir", self.data,
            "--forward-max-wakes", "2", "--forward-wake-queue-s", "0",
        ]

    def start_primary(self, *extra):
        self.primary.start("sbx-fleet", [
            *self.argv(self.args.bin, "gvisor"), "--listen", "127.0.0.1:18080",
            "--preview-listen", "127.0.0.1:18081", "--forward-listen", "127.0.0.1:18082", "--warm-pool-memory-pct", "0",
            "--fleet-listen", f"{self.primary.address}:7443", "--persistent-placement", "any",
            "--build-store", f"file://{self.store}", *extra,
        ])
        until("primary answers", 180, self.healthy)

    def start_worker(self):
        at = self.worker.address
        self.worker.start("sbx-fleet", [
            *self.argv(self.worker_bin, "firecracker"), "--primary", f"https://{self.primary.address}:7443",
            "--node-listen", f"{at}:7444", "--advertise", f"https://{at}:7545",
            "--primary-ca-sha256", self.join["ca_sha256"],
        ], {"SPAWNBOX_JOIN_TOKEN": self.join["token"]})

    def healthy(self):
        try:
            return self.call("GET", "/healthz", key=None)[0] == 200
        except OSError:
            return False

    def clean(self):
        for host in (self.worker, self.primary):
            host.stop("sbx-fleet")
            host.run(f"sudo rm -rf {self.data} {self.store} && sudo mkdir -p {self.store}")
        self.worker.stop("sbx-proxy")

    def up(self, worker_bin):
        self.up_primary(worker_bin)
        status, self.join = self.call("POST", "/v1/nodes/tokens")
        check("make a join token", status == 201 or status == 200, (status, self.join))
        self.start_worker()
        self.ready()

    def up_primary(self, worker_bin, *extra):
        self.worker_bin = worker_bin
        self.clean()
        self.key = self.primary.run(f"sudo {self.args.bin} create-key --data-dir {self.data} 2>/dev/null")
        if not self.tunnel:
            self.tunnel = subprocess.Popen(
                [*self.primary.ssh[:-1], "-N", "-o", "ControlPath=none", "-o", "ExitOnForwardFailure=yes", "-L",
                 f"127.0.0.1:{self.args.port}:127.0.0.1:18080", self.primary.ssh[-1]])
        self.worker.run("cat > /tmp/sbx-proxy.py", stdin=PROXY)
        self.worker.run("cat > /tmp/sbx-count.py", stdin=COUNT)
        self.primary.run("cat > /tmp/sbx-count.py", stdin=COUNT)
        self.primary.run("cat > /tmp/sbx-forward.py", stdin=FORWARD)
        self.proxy("pass")
        self.worker.start("sbx-proxy", [
            "python3", "/tmp/sbx-proxy.py", "7545", "7444", "/tmp/sbx-proxy.mode", self.worker.address])
        self.start_primary(*extra)

    def proxy(self, mode):
        self.worker.run(f"echo {mode} | sudo tee /tmp/sbx-proxy.mode >/dev/null")

    def node(self):
        status, got = self.call("GET", "/v1/nodes")
        return got["nodes"][0] if status == 200 and got["nodes"] else None

    def ready(self):
        def probe():
            n = self.node()
            fit = n and n["state"] == "ready" and n["config_current"]
            return n if fit and n["capacity"] and n["capacity"]["templates"] else None
        return until("worker is ready", 600, probe)

    def call(self, method, path, body=None, key="org", idem=None, timeout=180):
        conn = http.client.HTTPConnection("127.0.0.1", self.args.port, timeout=timeout)
        headers = {"Content-Type": "application/json"}
        if key:
            headers["Authorization"] = "Bearer " + (self.key if key == "org" else key)
        if idem:
            headers["Idempotency-Key"] = idem
        try:
            conn.request(method, path, body=None if body is None else json.dumps(body), headers=headers)
            resp = conn.getresponse()
            raw = resp.read()
        except http.client.HTTPException as error:
            raise ConnectionError(str(error)) from error
        finally:
            conn.close()
        return resp.status, json.loads(raw) if raw[:1] in (b"{", b"[") else raw.decode()

    def listed(self, job):
        query = urllib.parse.urlencode({"label": f"job={job}"})
        status, got = self.call("GET", f"/v1/sandboxes?{query}")
        check("list by label", status == 200, (status, got))
        return [s["id"] for s in got["sandboxes"]]

    def rows(self, host, job):
        return json.loads(host.run(f"sudo python3 /tmp/sbx-count.py {self.data} {job}"))

    def alive(self, host, job):
        return [i for i, state in self.rows(host, job) if state not in ("deleted", "failed")]

    def works(self, sid):
        def probe():
            status, got = self.call("POST", f"/v1/sandboxes/{sid}/exec", {"cmd": "echo ok"})
            return status == 200 and got["stdout"] == "ok\n"
        until(f"sandbox {sid} runs commands", 60, probe)


def code(got):
    return got["error"]["code"] if isinstance(got, dict) and "error" in got else None


class Case:
    def __init__(self, fleet, name, tenant, **fields):
        self.f = fleet
        self.job = f"{name}-{time.time_ns()}"
        self.body = {"tenant": tenant, "labels": {"job": self.job}, "timeout_s": 1800, **fields}

    def create(self, **changes):
        started = time.monotonic()
        status, got = self.f.call("POST", "/v1/sandboxes", {**self.body, **changes}, idem=self.job)
        report.setdefault("creates", []).append(
            [self.job, status, code(got) or got["id"], round(time.monotonic() - started, 2)])
        return status, got

    def one(self, name, sid, host):
        check(f"{name}: one sandbox by label", self.f.listed(self.job) == [sid], self.f.listed(self.job))
        check(f"{name}: one sandbox on the host", self.f.alive(host, self.job) == [sid], self.f.rows(host, self.job))

    def done(self, sid):
        status, got = self.f.call("DELETE", f"/v1/sandboxes/{sid}")
        check("delete", status == 204, (status, got))


def on_worker(f, node):
    c = Case(f, "plain", "fc")
    with concurrent.futures.ThreadPoolExecutor(4) as pool:
        replies = list(pool.map(lambda _: c.create(), range(4)))
    check("worker: one of four equal creates is new", sorted(s for s, _ in replies) == [200, 200, 200, 201], replies)
    sid = replies[0][1]["id"]
    check("worker: all give one sandbox", {g["id"] for _, g in replies} == {sid}, replies)
    check("worker: it runs on the worker", all(g["node"] == node for _, g in replies), replies)
    status, got = c.create(timeout_s=1801)
    check("worker: other body is refused", status == 409 and code(got) == "idempotency_mismatch", (status, got))
    c.one("worker", sid, f.worker)
    c.done(sid)
    status, got = c.create()
    check("worker: a repeat shows the deleted sandbox", status == 200 and got["state"] == "deleted", (status, got))


def lost_reply(f, node, name, **fields):
    c = Case(f, name, "fc", **fields)
    f.proxy("lose")
    status, got = c.create()
    check(f"{name}: a lost reply is an error", status in (502, 503), (status, got))
    if not fields:
        status, got = c.create()
        check(f"{name}: no new sandbox while the worker is silent",
              status == 503 and code(got) == "node_unreachable", (status, got))
    f.proxy("pass")
    status, got = c.create()
    check(f"{name}: a retry finds the sandbox", status == 200 and got["node"] == node, (status, got))
    c.one(name, got["id"], f.worker)
    f.works(got["id"])
    c.done(got["id"])


def late_reply(f, node):
    c = Case(f, "late-persistent", "fc", persistent=True, timeout_s=None)
    f.proxy("late")
    status, got = c.create()
    f.proxy("pass")
    check("late: a report before the reply does not fail the create",
          status == 201 and got["state"] == "running" and got["node"] == node, (status, got))
    c.one("late", got["id"], f.worker)
    c.done(got["id"])


def cut_reply(f, node):
    c = Case(f, "cut", "fc")
    f.proxy("cut-once")
    status, got = c.create()
    check("cut: a cut reply is an error", status == 502, (status, got))
    status, got = c.create()
    check("cut: a retry during the create finds the sandbox", status == 200 and got["node"] == node, (status, got))
    c.one("cut", got["id"], f.worker)
    c.done(got["id"])


def primary_crash(f, name, **fields):
    c = Case(f, name, "fc", **fields)
    f.proxy("hold-once")
    first = []

    def send():
        try:
            first.append(c.create())
        except OSError as error:
            first.append(str(error))

    sender = threading.Thread(target=send)
    sender.start()
    until(f"{name}: the worker has the sandbox", 60, lambda: f.alive(f.worker, c.job))
    f.primary.stop("sbx-fleet", "KILL")
    sender.join()
    check(f"{name}: the caller got no reply", isinstance(first[0], str), first)
    f.start_primary()
    f.ready()
    status, got = c.create()
    check(f"{name}: a retry finds the sandbox", status == 200, (status, got))
    c.one(name, got["id"], f.worker)
    f.works(got["id"])
    c.done(got["id"])


def worker_restart(f):
    def again(name, c):
        f.worker.stop("sbx-fleet", "KILL")
        left = f.rows(f.worker, c.job)
        f.start_worker()
        f.ready()
        status, got = until(f"{name}: a retry gets an answer", 60, lambda: (
            lambda r: r if r[0] != 503 else None)(c.create()))
        report.setdefault("worker_restart", []).append([name, left, status, got.get("state")])
        return left, status, got

    c = Case(f, "worker-restart", "fc")
    f.proxy("lose-once")
    status, got = c.create()
    check("worker restart: a lost reply is an error", status == 502, (status, got))
    left, status, got = again("worker restart", c)
    check("worker restart: a finished create stays deleted",
          status == 200 and got["state"] == "deleted" and [got["id"]] == [i for i, _ in left], (left, status, got))
    check("worker restart: nothing runs", f.alive(f.worker, c.job) == [], f.rows(f.worker, c.job))

    f.worker.run("cat > /tmp/sbx-kill.py", stdin=KILL)
    c = Case(f, "worker-killed", "fc")
    f.proxy("pass")
    killer = subprocess.Popen(
        [*f.worker.ssh, f"sudo python3 /tmp/sbx-kill.py {f.data} {c.job}"], stdout=subprocess.PIPE, text=True)
    check("worker killed: the watcher runs", killer.stdout.readline() == "watching\n")
    status, got = c.create()
    killer.wait(30)
    check("worker killed: the create fails", status == 502, (status, got))
    left, status, got = again("worker killed", c)
    check("worker killed: it died during the create", [s for _, s in left] == ["starting"], left)
    check("worker killed: a retry makes a new sandbox",
          status == 201 and got["id"] not in [i for i, _ in left], (left, status, got))
    c.one("worker killed", got["id"], f.worker)
    f.works(got["id"])
    c.done(got["id"])


def failed_delete(f, node):
    def fail(name):
        c = Case(f, name, "fc")
        status, got = c.create()
        check(f"{name}: create", status == 201 and got["node"] == node, (status, got))
        sid = got["id"]
        vm = sid.replace("_", "-")
        f.worker.run(f"sudo pkill -9 -f -- '--id {vm}( |$)'")
        until(f"{name}: the primary knows it failed", 60,
              lambda: f.rows(f.primary, c.job) == [[sid, "failed"]])
        return sid

    def gone(name, sid):
        for attempt in ("a delete", "a second delete"):
            status, got = f.call("DELETE", f"/v1/sandboxes/{sid}")
            check(f"{name}: {attempt} works", status == 204, (status, got))
            status, got = f.call("GET", f"/v1/sandboxes/{sid}")
            check(f"{name}: the sandbox is deleted after {attempt}", got.get("state") == "deleted", (status, got))
        status, got = f.call("GET", f"/v1/sandboxes/{sid}/events?type=sandbox.killed")
        check(f"{name}: one delete is recorded", status == 200 and len(got["events"]) == 1, (status, got))

    def reports_again(name):
        seen = f.node()["last_seen"]
        until(f"{name}: the worker reports again", 60, lambda: f.node()["last_seen"] != seen)

    near = fail("failed-worker-up")
    gone("failed, worker up", near)
    reports_again("failed, worker up")
    status, got = f.call("GET", f"/v1/sandboxes/{near}")
    check("failed, worker up: a later report does not undo it", got.get("state") == "deleted", (status, got))

    far = fail("failed-worker-down")
    f.worker.stop("sbx-fleet", "KILL")
    gone("failed, worker down", far)
    f.start_worker()
    reports_again("failed, worker down")
    f.ready()
    status, got = f.call("GET", f"/v1/sandboxes/{far}")
    check("failed, worker down: its return does not undo it", got.get("state") == "deleted", (status, got))


def worker_down(f):
    c = Case(f, "worker-down", "fc")
    f.proxy("lose-once")
    status, got = c.create()
    check("worker down: a lost reply is an error", status == 502, (status, got))
    f.worker.stop("sbx-fleet", "KILL")
    status, got = f.call("PATCH", "/v1/tenants/fc", {"isolation": "any"})
    check("worker down: let the tenant use the primary", status == 200, (status, got))
    status, got = c.create()
    check("worker down: no new sandbox before the worker is down",
          status == 503 and code(got) == "node_unreachable", (status, got))
    until("worker down: the worker is down", 90, lambda: f.node()["state"] == "down")
    status, got = c.create()
    check("worker down: a retry uses another host", status == 201 and got["node"] is None, (status, got))
    f.start_worker()
    f.ready()
    check("worker down: a repeat gives the new sandbox", c.create()[1]["id"] == got["id"])
    c.one("worker down", got["id"], f.primary)
    check("worker down: nothing is left on the worker", f.alive(f.worker, c.job) == [], f.rows(f.worker, c.job))
    c.done(got["id"])
    status, got = f.call("PATCH", "/v1/tenants/fc", {"isolation": "microvm-only"})
    check("worker down: put the tenant back", status == 200, (status, got))


def local_crash(f, node):
    status, got = f.call("POST", f"/v1/nodes/{node}:drain")
    check("drain the worker", status in (200, 202), (status, got))
    for persistent in (False, True):
        for delay in (0.3, 0.4, 0.55, 0.9):
            name = f"local-crash-{'keep' if persistent else 'plain'}-{int(delay * 1000)}"
            c = Case(f, name, "default", **({"persistent": True} if persistent else {}))
            if persistent:
                del c.body["timeout_s"]

            def send():
                try:
                    c.create()
                except OSError:
                    pass

            crash = subprocess.Popen(
                [*f.primary.ssh, "read _; sudo systemctl kill --kill-whom=main -s KILL sbx-fleet"],
                stdin=subprocess.PIPE, text=True)
            time.sleep(1.5)
            sender = threading.Thread(target=send)
            sender.start()
            time.sleep(delay)
            crash.communicate("\n")
            sender.join()
            f.primary.stop("sbx-fleet")
            left = f.rows(f.primary, c.job)
            f.start_primary()
            status, got = c.create()
            check(f"{name}: a retry works", status in (200, 201), (status, got, left))
            report.setdefault("local_crash", []).append([name, left, status])
            if got["state"] == "deleted":
                check(f"{name}: only a finished create stays deleted", status == 200 and not persistent, (got, left))
                continue
            c.one(name, got["id"], f.primary)
            f.works(got["id"])
            c.done(got["id"])
    f.ready()
    status, got = f.call("POST", f"/v1/nodes/{node}:undrain")
    check("undrain the worker", status == 200, (status, got))


def make_tenant(f):
    status, got = f.call("POST", "/v1/tenants", {
        "id": "fc", "isolation": "microvm-only", "quotas": {"persistent_sandboxes": 20}})
    check("make the microvm-only tenant", status == 201, (status, got))
    status, got = f.call("PATCH", "/v1/tenants/default", {"quotas": {"persistent_sandboxes": 20}})
    check("allow persistent sandboxes", status == 200, (status, got))
    f.ready()


def old_worker(f, new_bin):
    node = f.ready()
    report["old_worker_version"] = node["version"]
    c = Case(f, "old", "fc")
    status, got = c.create()
    check("old worker: create", status == 201 and got["node"] == node["id"], (status, got))
    check("old worker: a repeat gives it again", c.create()[0] == 200)
    c.one("old worker", got["id"], f.worker)
    f.works(got["id"])
    c.done(got["id"])
    kept, backup, was = copies(f, node["id"], "old-vol")
    lost_reply(f, node["id"], "old-lost")
    jobs(f, node["id"])
    f.worker.stop("sbx-fleet")
    f.worker_bin = new_bin
    until("old worker: the primary sees it stop", 60, lambda: f.node()["state"] != "ready")
    f.start_worker()
    f.ready()
    on_worker(f, node["id"])
    lost_reply(f, node["id"], "upgraded")
    jobs(f, node["id"])
    kept.restore(backup)
    kept.restored()
    check("old worker: a backup from before the upgrade restores", kept.digest() == was)


class Job:
    def __init__(self, fleet, sid, name):
        self.f = fleet
        self.sid = sid
        self.id = name
        self.path = f"/v1/sandboxes/{sid}/jobs"

    def start(self, cmd, **fields):
        return self.f.call("POST", self.path, {"id": self.id, "cmd": cmd, **fields})

    def get(self):
        status, got = self.f.call("GET", f"{self.path}/{self.id}")
        check(f"{self.id}: get the job", status == 200, (status, got))
        return got

    def read(self, offset=0, wait_s=0):
        return self.f.call("GET", f"{self.path}/{self.id}/output?offset={offset}&wait_s={wait_s}")

    def finished(self, limit_s=60):
        return until(f"{self.id}: the job ends", limit_s, lambda: (
            lambda job: job if job["state"] != "running" else None)(self.get()))

    def runs(self):
        status, got = self.f.call("POST", f"/v1/sandboxes/{self.sid}/exec", {"cmd": f"cat /workspace/{self.id}"})
        check(f"{self.id}: count its runs", status == 200, (status, got))
        return got["stdout"].count("ran")

    def line(self, rest):
        return f"echo ran >> /workspace/{self.id}; {rest}"


def sandbox(f, node, name, **fields):
    c = Case(f, name, "fc", **fields)
    status, got = c.create()
    check(f"{name}: create", status == 201 and got["node"] == node, (status, got))
    return c, got["id"]


def lost_start(f, sid, name):
    job = Job(f, sid, name)
    line = job.line("sleep 3; echo built")
    f.proxy("lose-once")
    status, got = job.start(line)
    check(f"{name}: a lost reply is an error", status in (502, 503), (status, got))
    status, got = job.start(line)
    check(f"{name}: a retry finds the job", status == 200 and got["id"] == name, (status, got))
    done = job.finished()
    check(f"{name}: it ended", done["state"] == "finished" and done["exit_code"] == 0, done)
    check(f"{name}: its output", job.read() == (200, "built\n"), job.read())
    check(f"{name}: it ran once", job.runs() == 1)


def jobs(f, node):
    c, sid = sandbox(f, node, "jobs-plain")
    lost_start(f, sid, "lost-start-plain")
    c.done(sid)

    c, sid = sandbox(f, node, "jobs-kept", persistent=True, timeout_s=None)
    lost_start(f, sid, "lost-start-kept")
    job = Job(f, sid, "quiet")
    status, got = job.start("sleep 45; echo woke; sleep 1")
    check("quiet: start", status == 201 and got["state"] == "running", (status, got))
    started = time.monotonic()
    status, got = job.read(wait_s=60)
    waited = round(time.monotonic() - started, 1)
    check("quiet: a long wait goes through the primary", (status, got) == (200, "woke\n") and 40 < waited < 50,
          (status, got, waited))
    check("quiet: other fields are refused", job.start("echo other")[0] == 409)

    job = Job(f, sid, "over-crash")
    status, got = job.start(job.line("i=0; while [ $i -lt 100 ]; do i=$((i+1)); echo $i; sleep 0.3; done"))
    check("over-crash: start", status == 201, (status, got))
    f.primary.stop("sbx-fleet", "KILL")
    f.start_primary()
    f.ready()
    status, got = f.call("GET", f"/v1/sandboxes/{sid}")
    check("over-crash: the sandbox did not start again", status == 200 and got["generation"] == 1, (status, got))
    done = job.finished(90)
    check("over-crash: the job ended", done["state"] == "finished" and done["exit_code"] == 0, done)
    want = "".join(f"{i}\n" for i in range(1, 101))
    check("over-crash: no output is missing", job.read() == (200, want), job.read())
    check("over-crash: it ran once", job.runs() == 1)

    def ended():
        status, got = f.call("GET", f"/v1/sandboxes/{sid}/events?type=job.finished&limit=1000")
        return [e["attrs"]["job"] for e in got["events"]].count("over-crash") if status == 200 else 0
    until("over-crash: the primary has the event", 60, ended)
    check("over-crash: one event", ended() == 1, ended())

    job = Job(f, sid, "over-worker")
    line = job.line("sleep 600")
    status, got = job.start(line)
    check("over-worker: start", status == 201, (status, got))
    f.worker.stop("sbx-fleet", "KILL")
    f.start_worker()
    f.ready()
    lost = until("over-worker: the job is lost", 60, lambda: (
        lambda job: job if job["state"] == "lost" else None)(job.get()))
    check("over-worker: no result", lost["exit_code"] is None and lost["output_removed"], lost)
    status, got = job.start(line)
    check("over-worker: a repeat does not run it again", status == 200 and got["state"] == "lost", (status, got))
    status, got = f.call("GET", f"/v1/sandboxes/{sid}")
    check("over-worker: reads leave the sandbox cold", got["state"] == "cold", got)

    fresh = [Job(f, sid, "after-cold") for _ in range(4)]
    line = fresh[0].line("echo up")
    with concurrent.futures.ThreadPoolExecutor(4) as pool:
        replies = list(pool.map(lambda job: job.start(line), fresh))
    check("after-cold: one of four starts is new", sorted(s for s, _ in replies) == [200, 200, 200, 201], replies)
    check("after-cold: it ended", fresh[0].finished()["exit_code"] == 0)
    check("after-cold: it ran once", fresh[0].runs() == 1)
    status, got = f.call("GET", f"/v1/sandboxes/{sid}")
    check("after-cold: one cold start", got["generation"] == 2, got)
    check("after-cold: the lost job stays lost", job.get()["state"] == "lost")
    c.done(sid)


class Viewer:
    def __init__(self, f, sid, job, key=True, **params):
        query = urllib.parse.urlencode(params)
        headers = {"Authorization": "Bearer " + f.key} if key else {}
        self.ws = WebSocket("127.0.0.1", f.args.port, f"/v1/sandboxes/{sid}/jobs/{job}/attach?{query}", headers)
        self.output = b""
        self.last = None

    def read(self, until=None, limit_s=60):
        deadline = time.monotonic() + limit_s
        while until is None or until not in self.output:
            self.ws.sock.settimeout(max(0.1, deadline - time.monotonic()))
            opcode, payload = self.ws.recv()
            if opcode in (None, 8):
                break
            if opcode == 2:
                self.output += payload
            elif opcode == 1:
                self.last = json.loads(payload)
        return self


def terminals(f, node):
    c, sid = sandbox(f, node, "terminals", persistent=True, timeout_s=None)
    job = Job(f, sid, "typed")
    status, got = job.start(job.line("read a; echo got=$a; stty size; exit 4"), tty={"cols": 100, "rows": 30})
    check("typed: start", status == 201 and got["tty"] == {"cols": 100, "rows": 30}, (status, got))
    t = Viewer(f, sid, "typed", cols=90, rows=20)
    check("typed: attach goes through the primary", t.ws.accepted, t.ws.head)
    t.ws.send(b"hello\n")
    t.read()
    check("typed: input, size and result", b"got=hello\r\n20 90\r\n" in t.output and t.last["type"] == "exit" and t.last["exit_code"] == 4,
          (t.output, t.last))

    status, got = f.call("POST", f"/v1/sandboxes/{sid}/session-tokens", {"audience": "job", "job": "typed"})
    check("typed: make a job token", status == 200, (status, got))
    t = Viewer(f, sid, "typed", key=False, session_token=got["token"], view="true").read()
    check("typed: a job token shows the job", t.last and t.last["type"] == "exit", (t.ws.head, t.last))
    t = Viewer(f, sid, "typed", key=False, session_token=got["token"])
    check("typed: a job token cannot type", t.ws.status == 401, t.ws.head)
    t = Viewer(f, sid, "nope")
    check("typed: an error comes back as it is", t.ws.status == 404, t.ws.head)

    job = Job(f, sid, "shown")
    status, got = job.start("i=0; while [ $i -lt 150 ]; do i=$((i+1)); echo $i; sleep 0.3; done", tty={})
    check("shown: start", status == 201, (status, got))
    t = Viewer(f, sid, "shown").read(b"9\r\n")
    f.primary.stop("sbx-fleet", "KILL")
    t.read()
    check("shown: a lost primary ends the connection", t.last["type"] == "attached", t.last)
    f.start_primary()
    f.ready()
    again = Viewer(f, sid, "shown", offset=len(t.output))
    check("shown: attach again", again.ws.accepted, again.ws.head)
    again.read(limit_s=90)
    want = b"".join(b"%d\r\n" % i for i in range(1, 151))
    check("shown: no output is missing or repeated", t.output + again.output == want and again.last["exit_code"] == 0,
          (len(t.output), len(again.output), again.last))
    c.done(sid)


class Volume:
    def __init__(self, fleet, node, name):
        self.f = fleet
        self.node = node
        self.name = name

    def path(self, rest=""):
        return f"/v1/volumes/{self.name}{rest}?tenant=fc"

    def make(self, **fields):
        status, got = self.f.call("POST", "/v1/volumes", {"name": self.name, "tenant": "fc", **fields})
        check(f"{self.name}: make the volume", status == 201, (status, got))
        return got

    def get(self):
        status, got = self.f.call("GET", self.path())
        check(f"{self.name}: get the volume", status == 200, (status, got))
        return got

    def run(self, cmd):
        c, sid = sandbox(self.f, self.node, self.name, volumes=[{"volume": self.name, "path": "/data"}])
        status, got = self.f.call("POST", f"/v1/sandboxes/{sid}/exec", {"cmd": cmd, "timeout_s": 300})
        check(f"{self.name}: run a command", status == 200 and got["exit_code"] == 0, (status, got))
        c.done(sid)
        return got["stdout"]

    def digest(self):
        return self.run("cd /data && find . -type f -not -path './lost+found/*' | sort | xargs sha256sum | sha256sum")

    def back_up(self):
        status, got = self.f.call("POST", self.path("/backups"))
        check(f"{self.name}: start a backup", status == 202 and got["state"] == "creating", (status, got))
        return got["id"]

    def backed_up(self, backup, state="ready", limit_s=120):
        def probe():
            status, got = self.f.call("GET", self.path(f"/backups/{backup}"))
            return got if status == 200 and got["state"] != "creating" else None
        got = until(f"{self.name}: the backup ends", limit_s, probe)
        check(f"{self.name}: the backup is {state}", got["state"] == state, got)
        return got

    def restore(self, backup):
        status, got = self.f.call("POST", self.path(":restore"), {"backup": backup})
        check(f"{self.name}: start a restore", status == 202 and got["state"] == "restoring", (status, got))

    def restored(self, state="ready", limit_s=120):
        got = until(f"{self.name}: the restore ends", limit_s, lambda: (
            lambda v: v if v["state"] != "restoring" else None)(self.get()))
        check(f"{self.name}: the volume is {state}", got["state"] == state, got)
        return got

    def delete(self):
        status, got = self.f.call("DELETE", self.path())
        check(f"{self.name}: delete the volume", status == 204, (status, got))


FILL = "head -c 600M /dev/urandom > /data/big && echo one > /data/note && sync"


def copies(f, node, name):
    v = Volume(f, node, name)
    v.make(size_gib=1)
    v.run(FILL)
    was = v.digest()
    backup = v.back_up()
    got = v.backed_up(backup)
    check(f"{name}: the backup is of the worker's backend", got["backend"] == "firecracker", got)
    copy = Volume(f, node, f"{name}-copy")
    copy.make(from_backup=backup)
    got = copy.restored()
    check(f"{name}: the copy is on the worker", got["node"] == node, got)
    check(f"{name}: the copy has the same files", copy.digest() == was)
    copy.delete()
    v.run("echo two > /data/note; sync")
    v.restore(backup)
    v.restored()
    check(f"{name}: an in-place restore brings the files back", v.digest() == was)
    return v, backup, was


def backups(f, node):
    v, backup, was = copies(f, node, "vol")

    cut = f.worker.crash_during("sbx-fleet", v.back_up)
    got = v.backed_up(cut, "failed")
    report["backup_after_worker_crash"] = got["error"]
    until("vol: the worker is down", 90, lambda: f.node()["state"] == "down")
    status, got = f.call("POST", v.path("/backups"))
    check("vol: no backup without its host", status == 503 and code(got) == "volume_unavailable", (status, got))
    fresh = Volume(f, node, "vol-fresh")
    status, got = f.call("POST", "/v1/volumes", {"name": "vol-fresh", "tenant": "fc", "from_backup": backup})
    check("vol: no restore without a fitting host", status == 503 and code(got) == "no_capacity", (status, got))
    f.start_worker()
    f.ready()
    check("vol: the volume is unchanged", v.digest() == was)

    f.worker.crash_during("sbx-fleet", lambda: fresh.make(from_backup=backup))
    got = fresh.restored("failed")
    report["restore_after_worker_crash"] = got["error"]
    f.start_worker()
    f.ready()
    fresh.restore(backup)
    fresh.restored()
    check("vol-fresh: a second restore works", fresh.digest() == was)
    fresh.delete()

    f.worker.crash_during("sbx-fleet", lambda: v.restore(backup))
    got = v.restored()
    check("vol: a cut in-place restore says so", got["error"], got)
    f.start_worker()
    f.ready()
    check("vol: a cut in-place restore leaves whole files", v.digest() == was)

    cut = f.primary.crash_during("sbx-fleet", v.back_up)
    f.start_primary()
    f.ready()
    v.backed_up(cut, "failed")
    check("vol: the volume is free after a primary crash", v.digest() == was)
    f.primary.crash_during("sbx-fleet", lambda: v.restore(backup))
    f.start_primary()
    f.ready()
    got = v.restored()
    check("vol: a primary crash ends the restore", got["error"], got)
    check("vol: the files are whole after a primary crash", v.digest() == was)

    status, got = f.call("POST", f"/v1/nodes/{node}:drain")
    check("vol: drain the worker", status in (200, 202), (status, got))
    status, got = f.call("POST", "/v1/volumes", {"name": "vol-fresh", "tenant": "fc", "from_backup": backup})
    check("vol: no new volume on a draining host", status == 503 and code(got) == "no_capacity", (status, got))
    again = v.back_up()
    v.backed_up(again)
    status, got = f.call("POST", f"/v1/nodes/{node}:undrain")
    check("vol: undrain the worker", status == 200, (status, got))
    f.ready()

    v.delete()
    status, got = f.call("GET", v.path("/backups"))
    check("vol: its backups are kept", status == 200 and {backup, again} <= {b["id"] for b in got["backups"]}, got)
    v.make(from_backup=backup)
    v.restored()
    check("vol: the deleted volume is back", v.digest() == was)
    v.delete()
    left = f.worker.run(f"sudo ls {f.data}/volumes")
    check("vol: no volume file is left on the worker", left == "", left)
    for b in got["backups"]:
        status, reply = f.call("DELETE", v.path(f"/backups/{b['id']}"))
        check("vol: delete a backup", status == 204, (status, reply))
    left = f.primary.run(f"sudo find {f.store}/backups -type f")
    check("vol: the store is empty", left == "", left)


class Limited:
    def __init__(self, fleet, name):
        self.f = fleet
        self.id = name
        status, got = fleet.call("POST", "/v1/tenants", {"id": name, "isolation": "microvm-only"})
        check(f"{name}: make the tenant", status == 201, (status, got))

    def change(self, **fields):
        status, got = self.f.call("PATCH", f"/v1/tenants/{self.id}", fields)
        check(f"{self.id}: change {fields}", status == 200, (status, got))
        self.f.ready()

    def stored(self):
        status, got = self.f.call("GET", f"/v1/tenants/{self.id}")
        check(f"{self.id}: get the tenant", status == 200, (status, got))
        return got["usage"]["snapshot_storage_bytes"]

    def make(self, node):
        c = Case(self.f, self.id, self.id, template="limits")
        status, got = until(f"{self.id}: the template is ready", 300, lambda: (
            lambda r: r if r[0] == 201 else None)(c.create()))
        check(f"{self.id}: it is on the right host", got["node"] == node, got)
        return got["id"]

    def act(self, sid, verb):
        return self.f.call("POST", f"/v1/sandboxes/{sid}:{verb}")

    def refused(self, name, sid):
        def probe():
            status, got = self.act(sid, "pause")
            if status == 200:
                check(name, self.act(sid, "resume")[0] == 200)
            return status == 429 and "snapshot_storage_gib" in got["error"]["message"]
        until(name, 15, probe)
        check(name, True)

    def allowed(self, name, sid, limit_s=15):
        until(name, limit_s, lambda: self.act(sid, "pause")[0] == 200)
        check(name, True)


def snapshot_quota(f, node, far, near):
    t = Limited(f, "stored")
    there = t.make(node)
    far()
    t.change(isolation="any", quotas={"snapshot_storage_gib": 1})
    here = t.make(None)
    near()
    for sid in (there, here):
        status, got = f.call("POST", f"/v1/sandboxes/{sid}/exec", {"cmd": "head -c 300M /dev/urandom > /dev/shm/fill"})
        check("snapshots: fill the memory", status == 200 and got["exit_code"] == 0, (status, got))

    t.allowed("snapshots: the worker saves one", there)
    until("snapshots: the primary counts the worker", 15, lambda: t.stored() > 300 << 20)
    t.refused("snapshots: the primary has no room after the worker saved one", here)
    time.sleep(20)
    alone = t.stored()
    report["snapshot_bytes_on_worker"] = alone
    time.sleep(12)
    check("snapshots: heartbeats do not add up", t.stored() == alone, (t.stored(), alone))

    check("snapshots: the worker resumes", t.act(there, "resume")[0] == 200)
    t.allowed("snapshots: the primary has room again", here)
    t.refused("snapshots: the worker has no room after the primary saved one", there)

    check("snapshots: the primary resumes", t.act(here, "resume")[0] == 200)
    t.allowed("snapshots: the worker saves one again", there)
    until("snapshots: the primary counts the worker again", 15, lambda: t.stored() > 300 << 20)
    f.primary.stop("sbx-fleet", "KILL")
    f.start_primary()
    f.ready()
    until("snapshots: a new primary counts the worker", 30, lambda: t.stored() > 300 << 20)
    f.worker.stop("sbx-fleet", "KILL")
    until("snapshots: a lost worker is not counted", 90, lambda: f.node()["state"] == "down" and t.stored() < 300 << 20)
    f.start_worker()
    f.ready()
    until("snapshots: a returned worker is counted", 30, lambda: t.stored() > 300 << 20)
    check("snapshots: the totals were as expected", True)
    for sid in (there, here):
        f.call("DELETE", f"/v1/sandboxes/{sid}")


def wake_limit(f, node, name):
    many, other = Limited(f, f"many-{name}"), Limited(f, f"other-{name}")
    if node is None:
        many.change(isolation="any")
        other.change(isolation="any")
    sids = [t.make(node) for t in (many, many, many, many, other)]
    for sid in sids:
        status, got = Job(f, sid, "web").start(
            "node -e 'require(\"http\").createServer((_, r) => r.end(\"up\")).listen(3000)'")
        check(f"{name}: start the app", status == 201, (status, got))
        status, got = f.call("POST", f"/v1/sandboxes/{sid}/ports", {"port": 3000, "access": "gateway"})
        check(f"{name}: publish the port", status in (200, 201), (status, got))

    def ask(chosen):
        asks = json.dumps({"key": f.key, "targets": [f"{sid}:3000" for sid in chosen]})
        return json.loads(f.primary.run("python3 /tmp/sbx-forward.py", stdin=asks))

    def pause_all():
        for sid in sids:
            status, got = f.call("POST", f"/v1/sandboxes/{sid}:pause")
            check(f"{name}: pause", status == 200, (status, got))

    for sid in sids:
        until(f"{name}: the app answers", 30, lambda: ask([sid])[0][::2] == [200, "up"])
    pause_all()
    free = ask(sids[:4])
    report.setdefault("wakes", []).append([name, "no limit", free])
    check(f"{name}: without a limit, one tenant fills the host",
          any(a[1] == "wake_busy" for a in free) and not any("concurrent_wakes" in a[2] for a in free), free)

    many.change(quotas={"concurrent_wakes": 1})
    for turn in range(5):
        pause_all()
        got = ask(sids)
        report["wakes"].append([name, "limit 1", got])
        busy = [a for a in got[:4] if a[0] != 200]
        check(f"{name}: the limit holds in round {turn}",
              busy and all(a[:2] == [503, "wake_busy"] and "concurrent_wakes" in a[2] for a in busy), got)
        check(f"{name}: the other tenant still wakes in round {turn}", got[4][::2] == [200, "up"], got)
    for sid in sids[:4]:
        check(f"{name}: a later request wakes it", ask([sid])[0][::2] == [200, "up"])
    for sid in sids:
        f.call("DELETE", f"/v1/sandboxes/{sid}")


def limits(f, node):
    def far():
        status, got = f.call("POST", f"/v1/nodes/{node}:drain")
        check("limits: drain the worker", status in (200, 202), (status, got))

    def near():
        status, got = f.call("POST", f"/v1/nodes/{node}:undrain")
        check("limits: undrain the worker", status == 200, (status, got))
        f.ready()

    status, got = f.call("POST", "/v1/templates", {
        "name": "limits", "setup": ["true"], "resources": {"vcpus": 1, "memory_mib": 900, "disk_gib": 4}})
    check("limits: make a template", status == 202, (status, got))
    snapshot_quota(f, node, far, near)
    wake_limit(f, node, "worker")
    far()
    wake_limit(f, None, "primary")
    near()


def burst(f, flags, calls):
    memory = f.node()["capacity"]["memory_limit_mib"] * 2 // 5
    status, got = f.call("POST", "/v1/templates", {
        "name": "big", "setup": ["true"], "resources": {"vcpus": 1, "memory_mib": memory, "disk_gib": 1}})
    check("autoscale: make a template two of which fill a worker", status == 202, (status, got))
    build = f"/v1/templates/big/builds/{got['build']['id']}"
    until("autoscale: the primary builds that too", 400, lambda: f.call("GET", build)[1]["state"] == "ready")
    until("autoscale: so does the worker", 400, lambda: any(
        t["key"].endswith("big") for t in f.node()["capacity"]["templates"]))
    waiting = {f"burst-{i}" for i in range(5)}
    served = {}
    turn = 0

    def attempt(job):
        return job, *f.call("POST", "/v1/sandboxes", {
            "tenant": "fc", "template": "big", "labels": {"job": job}, "timeout_s": 1800 - turn})

    def attempts():
        nonlocal turn
        turn += 1
        with concurrent.futures.ThreadPoolExecutor(5) as pool:
            for job, status, got in pool.map(attempt, sorted(waiting)):
                check(f"autoscale: {job} is served or refused", status == 201 or code(got) == "no_capacity",
                      (status, got))
                if status == 201:
                    waiting.discard(job)
                    served[job] = got["id"]

    def asked():
        return {call[1] for call in calls() if call[0] == "scale_up"}

    before = asked()
    began = time.monotonic()
    attempts()
    check("autoscale: the worker takes two of five", len(served) == 2, served)
    until("autoscale: a burst asks for more workers", 30, lambda: asked() - before)
    first_after = round(time.monotonic() - began, 1)
    until("autoscale: three waiting creates launch two workers", 20, lambda: len(asked() - before) >= 2)
    both_after = round(time.monotonic() - began, 1)
    report["autoscale_burst"] = {"first_after_s": first_after, "both_after_s": both_after}
    check("autoscale: both at once, not at the next check", both_after - first_after < 5, report["autoscale_burst"])
    time.sleep(12)
    first = asked() - before
    report["autoscale_burst"]["launched"] = len(first)
    check("autoscale: they launch no third", len(first) == 2, first)
    for _ in range(4):
        time.sleep(10)
        attempts()
    check("autoscale: retries with another timeout_s launch no more", asked() - before == first, asked())
    f.primary.stop("sbx-fleet", signal="KILL")
    f.start_primary(*flags)
    for _ in range(6):
        attempts()
        time.sleep(10)
    f.ready()
    check("autoscale: a restart in the burst launches no more", asked() - before == first, asked())
    report["autoscale_burst"]["served"] = len(served)
    for sid in served.values():
        status, got = f.call("DELETE", f"/v1/sandboxes/{sid}")
        check("delete", status == 204, (status, got))


def autoscale(f):
    log = "/var/tmp/spawnbox-fleet-scale.log"
    hook = "/var/tmp/spawnbox-fleet-hook.sh"
    f.primary.run(f"sudo rm -f {log} {hook} && sudo tee {hook} >/dev/null && sudo chmod 755 {hook}", stdin=HOOK)
    flags = ["--autoscale-hook", hook, "--autoscale-max-workers", "4", "--autoscale-worker-warmup-s", "30"]
    f.up_primary(f.args.bin, *flags)
    status, got = f.call("POST", "/v1/tenants", {"id": "fc", "isolation": "microvm-only"})
    check("autoscale: make the microvm-only tenant", status == 201, (status, got))
    status, got = f.call("POST", "/v1/templates", {"name": "slow", "setup": ["sleep 120"]})
    check("autoscale: make a slow template", status == 202, (status, got))
    build = f"/v1/templates/slow/builds/{got['build']['id']}"
    until("autoscale: the primary builds it", 400, lambda: f.call("GET", build)[1]["state"] == "ready")

    def calls():
        return [line.split() for line in f.primary.run(f"sudo cat {log} 2>/dev/null", ok=False).splitlines()]

    c = Case(f, "autoscale", "fc", template="slow")
    status, got = c.create()
    check("autoscale: the first create is refused", status == 503 and code(got) == "no_capacity", (status, got))
    asked = until("autoscale: the hook runs", 60, calls)
    check("autoscale: it asks for a worker", asked[0][0] == "scale_up", asked)
    f.join = {"token": asked[0][2], "ca_sha256": asked[0][3]}
    boot = time.monotonic()
    started = False

    def served():
        nonlocal started
        if not started and time.monotonic() - boot > 45:
            f.start_worker()
            started = True
        time.sleep(3)
        status, got = c.create()
        return got if status == 201 else None

    got = until("autoscale: the new worker takes the create", 900, served)
    check("autoscale: it runs on the new worker", got["node"] == f.node()["id"], got)
    report["autoscale_served_after_s"] = round(time.monotonic() - boot, 1)
    time.sleep(45)
    ran = [call[:2] for call in calls()]
    report["autoscale_calls"] = ran
    check("autoscale: one refused create launches one worker", len(ran) == 1, ran)
    c.done(got["id"])
    burst(f, flags, calls)
    f.clean()
    f.primary.run(f"sudo rm -f {log} {hook}")


def main():
    p = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    p.add_argument("--primary", required=True, help="ssh target of the primary")
    p.add_argument("--worker", required=True, help="ssh target of the worker, which needs /dev/kvm")
    p.add_argument("--primary-address", required=True, help="private IP address of the primary")
    p.add_argument("--worker-address", required=True, help="private IP address of the worker")
    p.add_argument("--bin", required=True, help="path of spawn-api on both hosts")
    p.add_argument("--old-worker-bin", help="path of an older spawn-api on the worker")
    p.add_argument("--only", choices=["creates", "failed", "jobs", "terminals", "backups", "limits", "autoscale"], help="run only these checks")
    p.add_argument("--artifacts", required=True, help="path of the artifacts on both hosts")
    p.add_argument("--ssh-config", help="ssh config file")
    p.add_argument("--port", type=int, default=28080, help="local port for the tunnel to the API")
    args = p.parse_args()
    f = Fleet(args)
    try:
        if args.old_worker_bin:
            f.up(args.old_worker_bin)
            make_tenant(f)
            old_worker(f, args.bin)
        if args.only in (None, "autoscale"):
            autoscale(f)
        node = None
        if args.only != "autoscale":
            f.up(args.bin)
            make_tenant(f)
            node = f.ready()["id"]
        if args.only in (None, "creates"):
            on_worker(f, node)
            lost_reply(f, node, "lost")
            lost_reply(f, node, "lost-persistent", persistent=True, timeout_s=None)
            late_reply(f, node)
            cut_reply(f, node)
            primary_crash(f, "primary-crash")
            primary_crash(f, "primary-crash-persistent", persistent=True, timeout_s=None)
            worker_restart(f)
            failed_delete(f, node)
            worker_down(f)
            local_crash(f, node)
        if args.only == "failed":
            failed_delete(f, node)
        if args.only in (None, "jobs"):
            jobs(f, node)
        if args.only in (None, "terminals"):
            terminals(f, node)
        if args.only in (None, "backups"):
            backups(f, node)
        if args.only in (None, "limits"):
            limits(f, node)
        f.clean()
    finally:
        if f.tunnel:
            f.tunnel.terminate()
    print(json.dumps(report, indent=2))


main()
