#!/usr/bin/env python3
"""End-to-end checks for repeated creates on a fleet of two real hosts. Uses
only the standard library. Prints a JSON report and exits non-zero on the
first failed check.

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
        gone = f"systemctl is-active {unit}"
        until(f"{unit} stops", 120, lambda: self.run(gone, ok=False) not in ("active", "deactivating"))


class Fleet:
    def __init__(self, args):
        self.args = args
        self.primary = Host(args, args.primary, args.primary_address)
        self.worker = Host(args, args.worker, args.worker_address)
        self.data = "/var/tmp/spawnbox-fleet-smoke"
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
        ]

    def start_primary(self):
        self.primary.start("sbx-fleet", [
            *self.argv(self.args.bin, "gvisor"), "--listen", "127.0.0.1:18080",
            "--preview-listen", "127.0.0.1:18081", "--warm-pool-memory-pct", "0",
            "--fleet-listen", f"{self.primary.address}:7443", "--persistent-placement", "any",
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
            host.run(f"sudo rm -rf {self.data}")
        self.worker.stop("sbx-proxy")

    def up(self, worker_bin):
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
        self.proxy("pass")
        self.worker.start("sbx-proxy", [
            "python3", "/tmp/sbx-proxy.py", "7545", "7444", "/tmp/sbx-proxy.mode", self.worker.address])
        self.start_primary()
        status, self.join = self.call("POST", "/v1/nodes/tokens")
        check("make a join token", status == 201 or status == 200, (status, self.join))
        self.start_worker()
        self.ready()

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
    lost = Case(f, "old-lost", "fc")
    f.proxy("lose-once")
    status, got = lost.create()
    check("old worker: a lost reply is an error", status == 502, (status, got))
    status, got = lost.create()
    check("old worker: a retry is not blocked", status == 201, (status, got))
    report["old_worker_after_lost_reply"] = f.rows(f.worker, lost.job)
    f.worker.stop("sbx-fleet")
    f.worker_bin = new_bin
    until("old worker: the primary sees it stop", 60, lambda: f.node()["state"] != "ready")
    f.start_worker()
    f.ready()
    on_worker(f, node["id"])
    lost_reply(f, node["id"], "upgraded")


def main():
    p = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    p.add_argument("--primary", required=True, help="ssh target of the primary")
    p.add_argument("--worker", required=True, help="ssh target of the worker, which needs /dev/kvm")
    p.add_argument("--primary-address", required=True, help="private IP address of the primary")
    p.add_argument("--worker-address", required=True, help="private IP address of the worker")
    p.add_argument("--bin", required=True, help="path of spawn-api on both hosts")
    p.add_argument("--old-worker-bin", help="path of an older spawn-api on the worker")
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
        f.up(args.bin)
        make_tenant(f)
        node = f.ready()["id"]
        on_worker(f, node)
        lost_reply(f, node, "lost")
        lost_reply(f, node, "lost-persistent", persistent=True, timeout_s=None)
        late_reply(f, node)
        cut_reply(f, node)
        primary_crash(f, "primary-crash")
        primary_crash(f, "primary-crash-persistent", persistent=True, timeout_s=None)
        worker_restart(f)
        worker_down(f)
        local_crash(f, node)
        f.clean()
    finally:
        if f.tunnel:
            f.tunnel.terminate()
    print(json.dumps(report, indent=2))


main()
