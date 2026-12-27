#!/usr/bin/env python3
"""End-to-end checks for the spawn-api HTTP API. Uses only the standard
library. Prints a JSON report and exits non-zero on the first failed check.

Usage: m1_smoke.py <base-url> <api-key> [api|templates|interactive|pause|jobs|egress|tenants|events|restart <build-id> <paused-id>|jobs-restart <id>|jobs-lost <id>|backups|backups-step <step> <report>]
  api          sandboxes, exec and limits (the default)
  templates    custom template builds and file access
  interactive  terminals, git clone and preview URLs (needs internet and
               the template from `templates`; SPAWNBOX_PREVIEW is the
               preview listener's base URL)
  pause      pause, resume, idle pause and waking on calls (needs the
             template from `templates`); leaves one paused sandbox for
             `restart`, its id in the report as `paused_id`
  jobs       background jobs: repeats, output, cancel, timeout, limits,
             pauses and forks; leaves a persistent sandbox with a running
             job for `jobs-restart`, its id in the report as `jobs_kept_id`
  egress     secrets, injection and egress policies (needs internet)
  tenants    tenants, tenant keys, scopes, quotas and namespaced templates
             and secrets (needs internet and an org key)
  events     the event log: step IDs, exec, network, secret and file
             events, filters, paging, live follow and tenant isolation
             (needs internet; SPAWNBOX_OTLP_LOG is a file the test OTLP
             receiver appends request bodies to)
  volumes    persistent volumes: create, mount, one writer or many
             readers, read-only mounts, pause and resume, and delete
             (uses the template from `templates` if it exists)
  restart    after a server restart: the template build from `templates`
             is still current and works, and the paused sandbox resumes
  terminal-jobs  jobs on a terminal: size, input, several viewers, reconnects,
             the ring of kept output, pauses, tokens and refusals; leaves a
             running job for `terminal-jobs-restart`
  terminal-jobs-restart  after a server restart: that job goes on
  jobs-restart  after a server restart: the job from `jobs` goes on
  jobs-lost  after a server crash: the jobs from `jobs-restart` are lost
  backups    volume backups: refusals, readers during a backup, restores to
             a new volume and in place, tenants and events (needs a server
             with --build-store); leaves the volume `smoke-kept` and a
             backup of it for `backups-step`
  backups-step  one step around a server crash or a damaged backup, with
             the report of `backups`"""

import base64
import concurrent.futures
import datetime
import hashlib
import http.client
import json
import os
import re
import socket
import statistics
import sys
import time
import urllib.parse

from smoke_websocket import WebSocket

BASE, KEY = sys.argv[1], sys.argv[2]
MODE = sys.argv[3] if len(sys.argv) > 3 else "api"
URL = urllib.parse.urlsplit(BASE)
report = {"checks": []}

def request(method, path, body=None, key=KEY, accept="application/json", timeout=120, headers=None):
    conn = http.client.HTTPConnection(URL.hostname, URL.port, timeout=timeout)
    headers = {"Accept": accept, **(headers or {})}
    if key:
        headers["Authorization"] = "Bearer " + key
    data = None
    if body is not None:
        data = body if isinstance(body, bytes) else json.dumps(body).encode()
        headers["Content-Type"] = "application/json"
    conn.request(method, path, body=data, headers=headers)
    resp = conn.getresponse()
    raw = resp.read()
    conn.close()
    try:
        parsed = json.loads(raw) if raw else None
    except json.JSONDecodeError:
        parsed = raw.decode(errors="replace")
    return resp.status, parsed

def check(name, ok, detail=None):
    report["checks"].append(name)
    if not ok:
        print(json.dumps(report, indent=2))
        sys.exit(f"FAILED: {name}: {detail!r}")

def expect_error(name, status, body, want_status, want_code):
    ok = (
        status == want_status
        and isinstance(body, dict)
        and body.get("error", {}).get("code") == want_code
        and body["error"].get("request_id", "").startswith("req_")
    )
    check(name, ok, (status, body))

def create(body=None):
    status, sandbox = request("POST", "/v1/sandboxes", body or {})
    check("create returns 201", status == 201, (status, sandbox))
    check("create is running", sandbox["state"] == "running", sandbox)
    return sandbox

def run(sandbox_id, cmd, **fields):
    status, body = request("POST", f"/v1/sandboxes/{sandbox_id}/exec", {"cmd": cmd, **fields})
    check(f"exec {cmd[:40]!r} returns 200", status == 200, (status, body))
    return body

def sse(sandbox_id, cmd, read_events=None):
    """Returns [(seconds since request, event, data)]. Stops after
    `read_events` events when given, closing the connection."""
    conn = http.client.HTTPConnection(URL.hostname, URL.port, timeout=60)
    start = time.monotonic()
    conn.request(
        "POST",
        f"/v1/sandboxes/{sandbox_id}/exec",
        body=json.dumps({"cmd": cmd}).encode(),
        headers={
            "Authorization": "Bearer " + KEY,
            "Accept": "text/event-stream",
            "Content-Type": "application/json",
        },
    )
    resp = conn.getresponse()
    check("sse returns 200", resp.status == 200, resp.status)
    check(
        "sse content type",
        resp.getheader("Content-Type", "").startswith("text/event-stream"),
        resp.getheader("Content-Type"),
    )
    events, name, data = [], None, []
    while True:
        line = resp.fp.readline()
        if not line:
            break
        line = line.decode().rstrip("\r\n")
        if line.startswith("event:"):
            name = line[6:].strip()
        elif line.startswith("data:"):
            data.append(line[5:].lstrip(" "))
        elif line == "" and name:
            events.append((time.monotonic() - start, name, json.loads("\n".join(data))))
            name, data = None, []
            if read_events and len(events) >= read_events:
                break
            if events[-1][1] in ("exit", "error"):
                break
    conn.close()
    return events

def keyed_create_checks():
    suffix = str(time.time_ns())
    key = {"Idempotency-Key": f"smoke-{suffix}"}
    odd = f'a="b",%_\\é-{suffix}'
    body = {"labels": {"job": odd, "suite": "keys"}, "timeout_s": 600}

    def post(fields, headers=key):
        return request("POST", "/v1/sandboxes", fields, headers=headers)

    def found(**labels):
        query = urllib.parse.urlencode([("label", f"{k}={v}") for k, v in labels.items()])
        status, page = request("GET", f"/v1/sandboxes?{query}")
        check("list by label", status == 200, (status, page))
        return [s["id"] for s in page["sandboxes"]]

    with concurrent.futures.ThreadPoolExecutor(4) as pool:
        replies = list(pool.map(lambda _: post(body), range(4)))
    check("one of four equal creates is new", sorted(s for s, _ in replies) == [200, 200, 200, 201], replies)
    ids = {got["id"] for _, got in replies}
    check("equal creates give one sandbox", len(ids) == 1, ids)
    sid = ids.pop()
    check("only one sandbox was made", found(job=odd) == [sid], found(job=odd))
    status, got = post({"timeout_s": 600, "labels": {"suite": "keys", "job": odd}})
    check("field order does not matter", status == 200 and got["id"] == sid and "timings_ms" not in got, (status, got))
    expect_error("same key, other body", *post({**body, "timeout_s": 601}), 409, "idempotency_mismatch")
    check("a refused repeat makes nothing", found(job=odd) == [sid], found(job=odd))

    check("all labels must match", found(job=odd, suite="keys") == [sid] and found(job=odd, suite="other") == [])
    check("labels match in full", found(job=odd[:-1]) == [] and found(job="%") == [])
    expect_error("label filter without =", *request("GET", "/v1/sandboxes?label=job"), 400, "invalid_request")
    for name, bad in [("empty", ""), ("spaced", "a b"), ("long", "k" * 256)]:
        expect_error(f"{name} key", *post({}, {"Idempotency-Key": bad}), 400, "invalid_request")

    gone = {"Idempotency-Key": f"smoke-gone-{suffix}"}
    dropped = {"labels": {"job": f"gone-{suffix}"}, "timeout_s": 600}
    conn = http.client.HTTPConnection(URL.hostname, URL.port, timeout=10)
    conn.request("POST", "/v1/sandboxes", body=json.dumps(dropped).encode(), headers={
        "Authorization": "Bearer " + KEY, "Content-Type": "application/json", **gone,
    })
    conn.close()
    time.sleep(1)
    status, got = post(dropped, gone)
    check("create after a dropped connection", status in (200, 201), (status, got))
    check("a dropped create makes one sandbox", found(job=f"gone-{suffix}") == [got["id"]], got)
    request("DELETE", f"/v1/sandboxes/{got['id']}")

    failing = {"Idempotency-Key": f"smoke-fail-{suffix}"}
    expect_error("failed create", *post({"template": "nope"}, failing), 400, "invalid_request")
    status, got = post({"timeout_s": 600}, failing)
    check("a failed create frees its key", status == 201, (status, got))
    request("DELETE", f"/v1/sandboxes/{got['id']}")

    status, _ = request("DELETE", f"/v1/sandboxes/{sid}")
    check("delete keyed sandbox", status == 204, status)
    status, got = post(body)
    check("a repeat shows the deleted sandbox", status == 200 and got["id"] == sid and got["state"] == "deleted", (status, got))

def api_checks():
    conn = http.client.HTTPConnection(URL.hostname, URL.port, timeout=10)
    conn.request("GET", "/healthz")
    check("healthz", conn.getresponse().status == 200)
    conn.close()
    expect_error("no key is rejected", *request("GET", "/v1/sandboxes", key=None), 401, "unauthorized")
    expect_error(
        "unknown key is rejected",
        *request("GET", "/v1/sandboxes", key="sbk_" + "a" * 52),
        401,
        "unauthorized",
    )
    expect_error("unknown endpoint", *request("GET", "/v1/nope"), 404, "not_found")

    expect_error(
        "unknown template",
        *request("POST", "/v1/sandboxes", {"template": "node22"}),
        400,
        "invalid_request",
    )
    expect_error(
        "unsupported field",
        *request("POST", "/v1/sandboxes", {"ports": [3000]}),
        400,
        "invalid_request",
    )
    expect_error("bad json", *request("POST", "/v1/sandboxes", b"{"), 400, "invalid_request")

    a = create({"labels": {"suite": "m1"}, "env": {"GREETING": "hi"}, "timeout_s": 600})
    check("timings are returned", set(a["timings_ms"]) == {"prepare", "restore", "fixups", "total"}, a)
    check("created_at format", a["created_at"].endswith("Z") and len(a["created_at"]) == 24, a)
    status, got = request("GET", f"/v1/sandboxes/{a['id']}")
    check("get", status == 200 and got["labels"] == {"suite": "m1"} and "timings_ms" not in got, got)

    out = run(a["id"], "echo $GREETING; id -un; pwd; hostname")
    check(
        "default user, cwd, sandbox env and hostname",
        out["stdout"] == f"hi\nuser\n/workspace\n{a['id'].replace('_', '-')}\n" and out["exit_code"] == 0,
        out,
    )
    out = run(a["id"], "echo $GREETING; id -un; pwd", user="root", cwd="/tmp", env={"GREETING": "yo"})
    check("exec user, cwd and env override", out["stdout"] == "yo\nroot\n/tmp\n", out)
    out = run(a["id"], "echo oops >&2; exit 3")
    check("exit code and stderr", out["exit_code"] == 3 and out["stderr"] == "oops\n", out)
    out = run(a["id"], "tr a-z A-Z; echo done", stdin="hello\nworld\n")
    check("exec stdin", out["stdout"] == "HELLO\nWORLD\ndone\n", out)
    out = run(a["id"], "cat; echo end")
    check("exec without stdin reads nothing", out["stdout"] == "end\n", out)
    started = time.monotonic()
    out = run(a["id"], "sleep 30 & echo bg")
    check(
        "background job does not hold exec open",
        out["stdout"] == "bg\n" and time.monotonic() - started < 5,
        (out, time.monotonic() - started),
    )
    run(a["id"], "pkill -x sleep; true")
    out = run(a["id"], "sleep 10", timeout_s=1)
    check("exec timeout", out["timed_out"] is True and out["duration_ms"] < 3000, out)
    out = run(a["id"], "head -c 2000000 /dev/zero | tr '\\0' a")
    check(
        "json output is capped",
        len(out["stdout"]) == 1024 * 1024 and out["stdout_truncated"] is True,
        {k: v for k, v in out.items() if k != "stdout"},
    )
    expect_error(
        "missing cwd",
        *request("POST", f"/v1/sandboxes/{a['id']}/exec", {"cmd": "true", "cwd": "/nope"}),
        400,
        "invalid_request",
    )
    expect_error(
        "unknown user",
        *request("POST", f"/v1/sandboxes/{a['id']}/exec", {"cmd": "true", "user": "nobody2"}),
        400,
        "invalid_request",
    )
    out = run(
        a["id"],
        "curl -sS -o /dev/null -w '%{http_code}' --max-time 10 https://deb.debian.org/debian/",
    )
    check("internet works", out["stdout"][:1] in "23" and out["stdout"] != "", out)
    out = run(
        a["id"],
        "curl -s --max-time 3 -o /dev/null http://169.254.169.254/ && echo reachable || echo blocked",
    )
    check("metadata blocked", out["stdout"] == "blocked\n", out)

    events = sse(a["id"], "for i in 1 2 3; do echo line$i; sleep 0.3; done; printf '\\xe2'; sleep 0.2; printf '\\x82\\xac'")
    stdout = "".join(d["text"] for _, e, d in events if e == "stdout")
    exits = [d for _, e, d in events if e == "exit"]
    check("sse output", stdout == "line1\nline2\nline3\n€", events)
    check("sse exit", exits and exits[0]["exit_code"] == 0, events)
    check("sse streams before exit", events[0][0] + 0.5 < events[-1][0], events)

    events = sse(a["id"], "echo started; sleep 30; touch /workspace/not-killed", read_events=1)
    check("sse first event", events and events[0][2]["text"] == "started\n", events)
    time.sleep(1)
    out = run(a["id"], "pgrep -x sleep || echo none")
    check("disconnect kills the command", out["stdout"] == "none\n", out)

    b = create()
    run(a["id"], "echo secret > /workspace/a.txt")
    out = run(b["id"], "test -e /workspace/a.txt && echo shared || echo isolated")
    check("sandboxes are isolated", out["stdout"] == "isolated\n", out)

    status, page = request("GET", "/v1/sandboxes?limit=1")
    check("list first page", status == 200 and len(page["sandboxes"]) == 1 and page["next_cursor"], page)
    status, page2 = request("GET", f"/v1/sandboxes?limit=1&cursor={page['next_cursor']}")
    check(
        "list next page",
        status == 200 and page2["sandboxes"][0]["id"] != page["sandboxes"][0]["id"],
        page2,
    )
    expect_error("bad list state", *request("GET", "/v1/sandboxes?state=nope"), 400, "invalid_request")
    keyed_create_checks()

    with concurrent.futures.ThreadPoolExecutor(5) as pool:
        parallel = list(pool.map(lambda _: create(), range(5)))
    check("parallel ids differ", len({s["id"] for s in parallel}) == 5)
    timings = [s["timings_ms"]["total"] for s in [a, b, *parallel]]
    report["create_total_ms"] = {
        "single": [a["timings_ms"], b["timings_ms"]],
        "parallel_5": [s["timings_ms"]["total"] for s in parallel],
        "median_all": statistics.median(timings),
    }
    for s in parallel:
        status, _ = request("DELETE", f"/v1/sandboxes/{s['id']}")
        check("delete parallel", status == 204, status)

    sequential = []
    for _ in range(10):
        s = create()
        sequential.append(s["timings_ms"])
        out = run(s["id"], "echo ok")
        check("exec after create", out["stdout"] == "ok\n", out)
        request("DELETE", f"/v1/sandboxes/{s['id']}")
    report["create_sequential_ms"] = {
        key: {
            "p50": statistics.median(t[key] for t in sequential),
            "max": max(t[key] for t in sequential),
        }
        for key in ("prepare", "restore", "fixups", "total")
    }

    c = create({"timeout_s": 2})
    time.sleep(4)
    status, got = request("GET", f"/v1/sandboxes/{c['id']}")
    check("expired sandbox is deleted", got["state"] == "deleted", got)
    expect_error(
        "exec on deleted sandbox",
        *request("POST", f"/v1/sandboxes/{c['id']}/exec", {"cmd": "true"}),
        409,
        "conflict",
    )

    for s in (a, b):
        status, _ = request("DELETE", f"/v1/sandboxes/{s['id']}")
        check("delete returns 204", status == 204, status)
    status, got = request("GET", f"/v1/sandboxes/{a['id']}")
    check("deleted state", got["state"] == "deleted", got)
    status, _ = request("DELETE", f"/v1/sandboxes/{a['id']}")
    check("delete is repeatable", status == 204, status)
    expect_error("unknown id", *request("GET", "/v1/sandboxes/sbx_0000000000000000"), 404, "not_found")
    expect_error("malformed id", *request("GET", "/v1/sandboxes/..%2f..%2fetc"), 404, "not_found")
    status, page = request("GET", "/v1/sandboxes")
    check("nothing left running", page["sandboxes"] == [], page)

def raw(method, path, body=None, timeout=300):
    """Like `request`, but sends and returns bytes."""
    conn = http.client.HTTPConnection(URL.hostname, URL.port, timeout=timeout)
    headers = {"Authorization": "Bearer " + KEY}
    if body is not None:
        headers["Content-Type"] = "application/octet-stream"
    conn.request(method, path, body=body, headers=headers)
    resp = conn.getresponse()
    data = resp.read()
    conn.close()
    return resp.status, data

def files_path(sandbox_id, path, **params):
    query = urllib.parse.urlencode({"path": path, **params})
    return f"/v1/sandboxes/{sandbox_id}/files?{query}"

def wait_build(name, build_id, limit_s=1200):
    deadline = time.monotonic() + limit_s
    while True:
        status, build = request("GET", f"/v1/templates/{name}/builds/{build_id}")
        check("get build", status == 200, (status, build))
        if build["state"] not in ("queued", "building"):
            return build
        if time.monotonic() > deadline:
            check(f"build {name} finishes in time", False, build)
        time.sleep(2)

def template_checks():
    status, page = request("GET", "/v1/templates")
    names = [t["name"] for t in page["templates"]]
    check("base template is listed", status == 200 and "base" in names, page)
    status, base = request("GET", "/v1/templates/base")
    check("base is ready", status == 200 and base["current_build"], base)
    expect_error("base is reserved", *request("POST", "/v1/templates", {"name": "base"}), 400, "invalid_request")
    expect_error("base cannot be deleted", *request("DELETE", "/v1/templates/base"), 400, "invalid_request")
    expect_error("bad template name", *request("POST", "/v1/templates", {"name": "Bad Name"}), 400, "invalid_request")
    expect_error(
        "unknown template field",
        *request("POST", "/v1/templates", {"name": "x", "image": "node"}),
        400,
        "invalid_request",
    )
    expect_error(
        "too much memory",
        *request("POST", "/v1/templates", {"name": "x", "resources": {"memory_mib": 999999}}),
        400,
        "invalid_request",
    )
    expect_error("unknown template get", *request("GET", "/v1/templates/nope"), 404, "not_found")

    spec = {
        "name": "smoke-jq",
        "setup": [
            "apt-get update -qq && apt-get install -y -qq --no-install-recommends jq python3",
            "echo from-setup > /opt/marker && echo setup env: $TPL",
        ],
        "warmup": [
            "id -un > /workspace/warm",
            "sh -c 'while true; do echo tick; date +%s%N > /workspace/tick; sleep 0.5; done' &",
        ],
        "env": {"TPL": "template", "GREETING": "from-template"},
        "resources": {"memory_mib": 1536},
    }
    started = time.monotonic()
    status, put = request("POST", "/v1/templates", spec)
    check("put template returns 202", status == 202 and put["build"]["state"] in ("queued", "building"), (status, put))
    build_id = put["build"]["id"]
    check("template view", put["template"]["env"] == spec["env"] and put["template"]["resources"]["memory_mib"] == 1536, put)
    expect_error(
        "create while building",
        *request("POST", "/v1/sandboxes", {"template": "smoke-jq"}),
        409,
        "conflict",
    )
    build = wait_build("smoke-jq", build_id)
    report["template_build_s"] = round(time.monotonic() - started, 1)
    check("template build is ready", build["state"] == "ready", build)
    check("build log", "== ready" in build["log"] and "setup env: template" in build["log"], build["log"][-2000:])
    status, got = request("GET", "/v1/templates/smoke-jq")
    check("current build", got["current_build"] == build_id and got["latest_build"]["id"] == build_id, got)

    t = create({"template": "smoke-jq", "env": {"GREETING": "from-sandbox"}})
    check("sandbox records template and build", t["template"] == "smoke-jq" and t["build"] == build_id, t)
    out = run(t["id"], "jq -n '1+1'; cat /opt/marker /workspace/warm; echo $TPL $GREETING; nproc; id -un")
    check(
        "setup, warmup and env reach the sandbox",
        out["stdout"] == "2\nfrom-setup\nuser\ntemplate from-sandbox\n2\nuser\n" and out["exit_code"] == 0,
        out,
    )
    out = run(t["id"], "a=$(cat /workspace/tick); sleep 2; b=$(cat /workspace/tick); [ \"$a\" != \"$b\" ] && echo alive")
    check("warmup daemon keeps running", out["stdout"] == "alive\n", out)
    out = run(t["id"], "free -m | awk '/Mem:/ {print $2}'")
    most = 1536 + (256 if os.environ.get("SPAWNBOX_BACKEND") == "gvisor" else 0)
    check("template memory", 1200 < int(out["stdout"]) <= most, out)
    out = run(t["id"], "echo changed > /opt/marker", user="root")
    out = run(t["id"], "cat /opt/marker")
    check("layer files can be changed", out["stdout"] == "changed\n", out)
    t2 = create({"template": "smoke-jq"})
    out = run(t2["id"], "cat /opt/marker")
    check("changes stay in their sandbox", out["stdout"] == "from-setup\n", out)
    report["template_create_ms"] = [t["timings_ms"], t2["timings_ms"]]

    file_checks(t["id"])

    for s in (t, t2):
        request("DELETE", f"/v1/sandboxes/{s['id']}")

    status, put = request("POST", "/v1/templates", {"name": "smoke-broken", "setup": ["echo before-fail; exit 7"]})
    check("put broken template", status == 202, (status, put))
    build = wait_build("smoke-broken", put["build"]["id"])
    check("failed build", build["state"] == "failed" and build["error"], build)
    check("failed build log", "before-fail" in build["log"], build)
    expect_error(
        "create from failed template",
        *request("POST", "/v1/sandboxes", {"template": "smoke-broken"}),
        409,
        "conflict",
    )
    status, _ = request("DELETE", "/v1/templates/smoke-broken")
    check("delete template", status == 204, status)
    expect_error("deleted template", *request("GET", "/v1/templates/smoke-broken"), 404, "not_found")
    expect_error(
        "create from deleted template",
        *request("POST", "/v1/sandboxes", {"template": "smoke-broken"}),
        400,
        "invalid_request",
    )
    report["template_build_id"] = build_id
    expiry_checks()

def expiry_checks():
    for bad in (59, -1, 31536001):
        expect_error(
            f"expire_unused_s {bad}",
            *request("POST", "/v1/templates", {"name": "smoke-unused", "expire_unused_s": bad}),
            400,
            "invalid_request",
        )
    builds = {}
    for name in ("smoke-unused", "smoke-used"):
        status, put = request("POST", "/v1/templates", {"name": name, "setup": ["true"]})
        check(f"put {name}", status == 202 and "expire_unused_s" not in put["template"], (status, put))
        builds[name] = put["build"]["id"]
        build = wait_build(name, builds[name])
        check(f"build {name}", build["state"] == "ready", build)
    used = create({"template": "smoke-used"})
    saved = time.monotonic()
    for name, build in builds.items():
        status, put = request("POST", "/v1/templates", {"name": name, "setup": ["true"], "expire_unused_s": 60})
        check(f"a new expiry of {name} starts no build", status == 202 and put["build"]["id"] == build
              and put["build"]["state"] == "ready" and put["template"]["expire_unused_s"] == 60, (status, put))
    while request("GET", "/v1/templates/smoke-unused")[0] == 200 and time.monotonic() - saved < 180:
        time.sleep(2)
    took = time.monotonic() - saved
    expect_error("an unused template expires", *request("GET", "/v1/templates/smoke-unused"), 404, "not_found")
    check("it does not expire early", took >= 58, took)
    status, got = request("GET", "/v1/events?type=template.deleted&limit=1000")
    gone = [e["attrs"] for e in got["events"] if e["attrs"].get("reason") == "unused"]
    check("template.deleted says why", status == 200 and [a["name"] for a in gone] == ["smoke-unused"], got)
    status, got = request("GET", "/v1/templates/smoke-used")
    check("a template with a sandbox stays", status == 200 and got["current_build"] == builds["smoke-used"], (status, got))
    request("DELETE", f"/v1/sandboxes/{used['id']}")
    status, _ = request("DELETE", "/v1/templates/smoke-used")
    check("delete smoke-used", status == 204, status)
    report["template_expired_after_s"] = round(took, 1)

def file_checks(sid):
    blob = bytes(range(256)) * 4
    status, info = request("PUT", files_path(sid, "bin/data.bin"), blob)
    check("write file", status == 200 and info["size"] == len(blob) and info["kind"] == "file", (status, info))
    check("relative path", info["path"] == "/workspace/bin/data.bin" and info["mode"] == "0644", info)
    status, data = raw("GET", files_path(sid, "/workspace/bin/data.bin"))
    check("read file", status == 200 and data == blob, (status, len(data)))
    out = run(sid, "stat -c '%U %s' /workspace/bin/data.bin")
    check("file belongs to user", out["stdout"] == f"user {len(blob)}\n", out)

    big = os.urandom(50 * 1024 * 1024)
    started = time.monotonic()
    status, info = request("PUT", files_path(sid, "/tmp/big.bin"), big)
    up = time.monotonic() - started
    check("write 50 MB", status == 200 and info["size"] == len(big), (status, info))
    started = time.monotonic()
    status, data = raw("GET", files_path(sid, "/tmp/big.bin"))
    down = time.monotonic() - started
    check("read 50 MB", status == 200 and hashlib.sha256(data).digest() == hashlib.sha256(big).digest(), len(data))
    out = run(sid, "sha256sum /tmp/big.bin | cut -d' ' -f1")
    check("guest sees the same bytes", out["stdout"].strip() == hashlib.sha256(big).hexdigest(), out)
    report["files_50mb_s"] = {"upload": round(up, 2), "download": round(down, 2)}

    run(sid, "printf old > /workspace/script.sh && chmod 755 /workspace/script.sh")
    status, info = request("PUT", files_path(sid, "script.sh"), b"#!/bin/sh\necho new\n")
    check("overwrite keeps mode", status == 200 and info["mode"] == "0755", info)
    out = run(sid, "./script.sh")
    check("overwritten file runs", out["stdout"] == "new\n", out)

    status, info = request("PUT", files_path(sid, "empty"), b"")
    check("write empty file", status == 200 and info["size"] == 0, (status, info))
    status, listing = request("GET", files_path(sid, "/workspace"))
    names = {e["name"]: e["kind"] for e in listing["entries"]}
    check(
        "list directory",
        status == 200 and listing["path"] == "/workspace" and names.get("bin") == "dir" and names.get("script.sh") == "file",
        listing,
    )

    expect_error("read root-only file", *request("GET", files_path(sid, "/etc/shadow")), 403, "forbidden")
    status, data = raw("GET", files_path(sid, "/etc/shadow", user="root"))
    check("root reads root-only file", status == 200 and b"root:" in data, status)
    expect_error("write as user into /etc", *request("PUT", files_path(sid, "/etc/x"), b"x"), 403, "forbidden")
    status, info = request("PUT", files_path(sid, "/etc/spawn-smoke", user="root"), b"x")
    check("write as root", status == 200, (status, info))
    out = run(sid, "stat -c %U /etc/spawn-smoke")
    check("root file owner", out["stdout"] == "root\n", out)

    expect_error("missing file", *request("GET", files_path(sid, "/nope")), 404, "not_found")
    expect_error("missing path", *request("GET", f"/v1/sandboxes/{sid}/files"), 400, "invalid_request")
    expect_error("unknown file user", *request("GET", files_path(sid, "x", user="nobody2")), 400, "invalid_request")
    expect_error("read a device", *request("GET", files_path(sid, "/dev/zero")), 400, "invalid_request")
    expect_error(
        "files on unknown sandbox",
        *request("GET", files_path("sbx_0000000000000000", "x")),
        404,
        "not_found",
    )

    status, _ = request("DELETE", files_path(sid, "empty"))
    check("delete file", status == 204, status)
    expect_error("delete non-empty dir", *request("DELETE", files_path(sid, "bin")), 409, "conflict")
    status, _ = request("DELETE", files_path(sid, "bin", recursive="true"))
    check("delete dir recursively", status == 204, status)
    expect_error("deleted dir", *request("GET", files_path(sid, "bin")), 404, "not_found")

def curl(sandbox_id, args, timeout_s=20):
    """Runs curl in the sandbox. Returns (exit code, stdout)."""
    out = run(sandbox_id, f"curl -sS -m {timeout_s} {args}")
    return out["exit_code"], out["stdout"]

UDP_DNS = (
    "exec 3<>/dev/udp/8.8.8.8/53; "
    "printf '\\022\\064\\001\\000\\000\\001\\000\\000\\000\\000\\000\\000\\007\\145\\170\\141\\155\\160\\154\\145\\003\\143\\157\\155\\000\\000\\001\\000\\001' >&3; "
    "timeout 3 head -c 12 <&3 | wc -c"
)

def egress_checks():
    value = "s3cret-" + os.urandom(8).hex()
    spec = {
        "name": "echo_token",
        "type": "http_header",
        "allowed_hosts": ["postman-echo.com"],
        "env": "ECHO_TOKEN",
        "value": value,
        "inject_missing": True,
    }
    status, made = request("POST", "/v1/secrets", spec)
    check("create secret", status == 201 and made["version"] == 1, (status, made))
    check("created secret hides value", value not in json.dumps(made), made)
    check(
        "secret defaults",
        made["header"] == "Authorization" and made["format"] == "Bearer {value}",
        made,
    )
    status, got = request("GET", "/v1/secrets/echo_token")
    check("get secret hides value", status == 200 and value not in json.dumps(got), got)
    status, page = request("GET", "/v1/secrets")
    check("list secrets", status == 200 and [x["name"] for x in page["secrets"]] == ["echo_token"], page)
    expect_error("duplicate secret", *request("POST", "/v1/secrets", spec), 409, "conflict")
    expect_error(
        "bad secret name",
        *request("POST", "/v1/secrets", {**spec, "name": "Bad Name"}),
        400,
        "invalid_request",
    )
    expect_error(
        "secret without hosts",
        *request("POST", "/v1/secrets", {**spec, "name": "x", "allowed_hosts": []}),
        400,
        "invalid_request",
    )
    expect_error("unknown secret get", *request("GET", "/v1/secrets/nope"), 404, "not_found")
    expect_error(
        "unknown secret on create",
        *request("POST", "/v1/sandboxes", {"secrets": ["nope"]}),
        400,
        "invalid_request",
    )
    expect_error(
        "env clashes with secret",
        *request("POST", "/v1/sandboxes", {"secrets": ["echo_token"], "env": {"ECHO_TOKEN": "x"}}),
        400,
        "invalid_request",
    )
    expect_error(
        "bad egress policy",
        *request("POST", "/v1/sandboxes", {"egress": {"mode": "allowlist"}}),
        400,
        "invalid_request",
    )
    git_value = "ghp_" + os.urandom(8).hex()
    status, made = request(
        "POST",
        "/v1/secrets",
        {
            "name": "git_token",
            "type": "git_https",
            "allowed_hosts": ["postman-echo.com"],
            "env": "GIT_TOKEN",
            "value": git_value,
        },
    )
    check("create git secret", status == 201 and made["username"] == "x-access-token", (status, made))

    s = create({"secrets": ["echo_token", "git_token"]})
    sid = s["id"]
    check("view lists secrets", s["secrets"] == ["echo_token", "git_token"], s)
    check("view has default egress", s["egress"]["mode"] == "allow_all", s)
    out = run(sid, "echo $ECHO_TOKEN; echo $GIT_TOKEN; echo $SSL_CERT_FILE")
    lines = out["stdout"].split()
    check("env has placeholders", len(lines) == 3 and all(x.startswith("sbx_ph_") for x in lines[:2]), out)
    check("env points at the CA bundle", lines[2] == "/etc/ssl/certs/ca-certificates.crt", out)
    out = run(sid, f"echo {value} | sudo grep -rqsF -f - /proc/*/environ /etc /workspace; echo $?")
    check("value is not in the sandbox", out["stdout"] in ("1\n", "2\n"), out)

    code, body = curl(sid, "https://postman-echo.com/headers")
    check("secret added for allowed host", code == 0 and f"Bearer {value}" in body, (code, body))
    code, body = curl(sid, '-H "Authorization: token $ECHO_TOKEN" -H "X-Token: $ECHO_TOKEN" https://postman-echo.com/headers')
    sent = json.loads(body)["headers"] if code == 0 else {}
    check("placeholder replaced in its header", sent.get("authorization") == f"token {value}", body)
    check("placeholder kept in other headers", sent.get("x-token") == lines[0], body)
    code, _ = curl(sid, '-H "Host: httpbin.org" https://postman-echo.com/headers')
    check("Host must match the TLS name", code != 0, code)
    code, body = curl(sid, '-H "X-Token: $ECHO_TOKEN" https://httpbin.org/headers')
    check(
        "placeholder kept for other hosts",
        code == 0 and value not in body and lines[0] in body,
        (code, body),
    )
    code, body = curl(sid, '-u "x-access-token:$GIT_TOKEN" https://postman-echo.com/headers')
    basic = base64.b64encode(f"x-access-token:{git_value}".encode()).decode()
    check("git secret in basic auth", code == 0 and f"Basic {basic}" in body, (code, body))
    out = run(sid, UDP_DNS)
    check("allow_all relays UDP", out["stdout"].strip() == "12", out)
    host_ip = os.environ.get("SPAWNBOX_HOST_IP")
    if host_ip:
        code, _ = curl(sid, f"http://{host_ip}:18999/", 5)
        check("sandbox cannot reach the host's own addresses", code != 0, code)
    code, body = curl(sid, "-v https://example.com -o /dev/null 2>&1 | grep -i 'issuer:'")
    check("hosts without secrets are not intercepted", "spawnbox" not in body.lower(), body)

    status, rotated = request("PATCH", "/v1/secrets/echo_token", {"value": value + "-v2"})
    check("rotate secret", status == 200 and rotated["version"] == 2, (status, rotated))
    code, body = curl(sid, "https://postman-echo.com/headers")
    check("running sandbox gets rotated value", f"Bearer {value}-v2" in body, (code, body))
    request("DELETE", f"/v1/sandboxes/{sid}")

    s = create({"egress": {"mode": "allowlist", "allow": ["example.com"]}})
    sid = s["id"]
    check("view shows allowlist", s["egress"] == {"mode": "allowlist", "allow": ["example.com"]}, s)
    code, body = curl(sid, "https://example.com")
    check("allowlist allows listed https", code == 0 and "Example Domain" in body, (code, body))
    code, body = curl(sid, "http://example.com")
    check("allowlist allows listed http", code == 0 and "Example Domain" in body, (code, body))
    code, _ = curl(sid, "https://www.google.com", 10)
    check("allowlist denies other https", code != 0, code)
    code, _ = curl(sid, "http://www.google.com", 10)
    check("allowlist denies other http", code != 0, code)
    code, _ = curl(sid, "http://example.com:8080", 5)
    check("allowlist denies other ports", code != 0, code)
    out = run(sid, "getent ahostsv4 www.google.com")
    check("allowlist refuses other names", out["stdout"].strip() == "", out)
    out = run(sid, "getent ahostsv4 example.com | awk '{print $1; exit}'")
    check("allowlist resolves listed names", out["stdout"].strip() != "", out)
    ip = "1.1.1.1"
    code, body = curl(sid, f"-k --resolve example.com:443:{ip} https://example.com")
    check("fake address goes to the named host", code == 0 and "Example Domain" in body, (code, body))
    code, _ = curl(sid, f"-k https://{ip}", 10)
    check("allowlist denies TLS without a name", code != 0, code)
    code, _ = curl(sid, f'-H "Host: example.com" http://{ip}', 10)
    check("allowlist ignores the address for http", code == 0, code)
    out = run(sid, UDP_DNS)
    check("allowlist drops UDP", out["stdout"].strip() == "0", out)
    request("DELETE", f"/v1/sandboxes/{sid}")

    s = create({"egress": {"mode": "deny_all"}})
    sid = s["id"]
    code, _ = curl(sid, "https://example.com", 5)
    check("deny_all denies https", code != 0, code)
    out = run(sid, "timeout 5 getent hosts example.com")
    check("deny_all denies DNS", out["exit_code"] != 0, out)
    request("DELETE", f"/v1/sandboxes/{sid}")

    status, _ = request("DELETE", "/v1/secrets/echo_token")
    check("delete secret", status == 204, status)
    request("DELETE", "/v1/secrets/git_token")
    expect_error("deleted secret", *request("GET", "/v1/secrets/echo_token"), 404, "not_found")

class Terminal:
    """A terminal session: collects output and the final text frames."""

    def __init__(self, sandbox_id, path="pty", key=None, **params):
        query = urllib.parse.urlencode(params)
        headers = {} if "session_token" in params else {"Authorization": "Bearer " + (key or KEY)}
        self.ws = WebSocket(URL.hostname, URL.port, f"/v1/sandboxes/{sandbox_id}/{path}?{query}", headers)
        self.output = b""
        self.messages = []

    def until(self, pattern, timeout_s=20):
        """Reads until the output matches `pattern` or the session ends."""
        deadline = time.monotonic() + timeout_s
        while not re.search(pattern, self.output.decode(errors="replace")):
            if time.monotonic() > deadline:
                return False
            self.ws.sock.settimeout(max(0.1, deadline - time.monotonic()))
            opcode, payload = self.ws.recv()
            if opcode is None or opcode == 8:
                return bool(re.search(pattern, self.output.decode(errors="replace")))
            if opcode == 2:
                self.output += payload
            elif opcode == 1:
                self.messages.append(json.loads(payload))
        return True

    def finish(self, timeout_s=20):
        """Reads to the end. Returns the last text message."""
        deadline = time.monotonic() + timeout_s
        while time.monotonic() < deadline:
            self.ws.sock.settimeout(max(0.1, deadline - time.monotonic()))
            opcode, payload = self.ws.recv()
            if opcode is None or opcode == 8:
                break
            if opcode == 2:
                self.output += payload
            elif opcode == 1:
                self.messages.append(json.loads(payload))
        self.ws.sock.close()
        return self.messages[-1] if self.messages else None

def terminal_checks(sid):
    t = Terminal(sid, cols=100, rows=30)
    check("terminal upgrades", t.ws.accepted, t.ws.head)
    t.ws.send(b"tty; stty size; echo T=$TERM U=$(id -un) D=$PWD\n")
    check(
        "terminal is a tty with the asked size",
        t.until(r"/dev/pts/\d+\s+30 100\s+T=xterm-256color U=user D=/workspace"),
        t.output[-500:],
    )
    t.ws.text({"type": "resize", "cols": 120, "rows": 40})
    t.ws.text({"type": "input", "data": "stty size\n"})
    check("terminal resizes", t.until(r"40 120"), t.output[-300:])
    out = run(sid, "ls -l /proc/self/fd | grep -c -e ptmx -e /pts/ || true")
    check("other processes do not inherit open terminals", out["stdout"] == "0\n", out)
    t.ws.send(b"sleep 100\n")
    time.sleep(0.5)
    t.ws.send(b"\x03")
    t.ws.send(b"echo after-$((40+2))\n")
    check("ctrl-c stops the foreground job", t.until(r"after-42"), t.output[-300:])
    t.ws.send(b"exit 3\n")
    last = t.finish()
    check("shell exit is reported", last == {"type": "exit", "exit_code": 3, "signal": None, "duration_ms": last and last.get("duration_ms")}, t.messages)

    t = Terminal(sid, cmd="echo hi from $(id -un)", user="root", cwd="/tmp")
    last = t.finish()
    check("terminal runs a command", b"hi from root" in t.output and last["type"] == "exit" and last["exit_code"] == 0, (t.output, last))

    t = Terminal(sid, cmd="echo $$ > /tmp/pty.pid; echo started; sleep 1000")
    check("long command starts", t.until("started"), t.output)
    t.ws.close()
    out = run(sid, "sleep 3; kill -0 $(cat /tmp/pty.pid) 2>/dev/null && echo alive || echo gone")
    check("closing the socket ends the session", out["stdout"] == "gone\n", out)

    ws = WebSocket(URL.hostname, URL.port, f"/v1/sandboxes/{sid}/pty", {})
    check("terminal needs an API key", ws.status == 401, ws.head)
    ws.sock.close()
    ws = WebSocket(URL.hostname, URL.port, f"/v1/sandboxes/{sid}/pty?cols=0", {"Authorization": "Bearer " + KEY})
    check("terminal checks its size", ws.status == 400, ws.head)
    ws.sock.close()
    ws = WebSocket(URL.hostname, URL.port, f"/v1/sandboxes/{sid}/pty?user=nobody2", {"Authorization": "Bearer " + KEY})
    check("terminal checks the user", ws.status == 400, ws.head)
    ws.sock.close()

def git_checks(sid):
    status, got = request("POST", f"/v1/sandboxes/{sid}/git:clone", {"url": "https://github.com/octocat/Hello-World"})
    check("clone returns 200", status == 200, (status, got))
    check(
        "clone reports path, commit and branch",
        got["path"] == "/workspace/Hello-World" and re.fullmatch(r"[0-9a-f]{40}", got["commit"]) and got["branch"] == "master",
        got,
    )
    out = run(sid, "cd /workspace/Hello-World && cat README && stat -c %U .")
    check("clone is owned by user", out["stdout"].startswith("Hello World!") and out["stdout"].endswith("user\n"), out)
    status, got = request(
        "POST",
        f"/v1/sandboxes/{sid}/git:clone",
        {"url": "https://github.com/octocat/Hello-World.git", "path": "/tmp/hw shallow", "branch": "test", "depth": 1},
    )
    check("shallow branch clone", status == 200 and got["branch"] == "test" and got["path"] == "/tmp/hw shallow", (status, got))
    out = run(sid, "git -C '/tmp/hw shallow' rev-list --count HEAD")
    check("clone is shallow", out["stdout"] == "1\n", out)
    status, got = request("POST", f"/v1/sandboxes/{sid}/git:clone", {"url": "https://github.com/octocat/Hello-World"})
    check("clone into an existing path fails", status == 400 and "already exists" in got["error"]["message"], (status, got))
    status, got = request(
        "POST", f"/v1/sandboxes/{sid}/git:clone", {"url": "https://github.com/octocat/no-such-repo-spawnbox", "timeout_s": 60}
    )
    check("clone of a missing repo fails fast", status == 400 and "git clone failed" in got["error"]["message"], (status, got))
    expect_error(
        "clone with credentials in the url",
        *request("POST", f"/v1/sandboxes/{sid}/git:clone", {"url": "https://x:y@github.com/octocat/Hello-World"}),
        400,
        "invalid_request",
    )
    expect_error(
        "clone over ssh",
        *request("POST", f"/v1/sandboxes/{sid}/git:clone", {"url": "git@github.com:octocat/Hello-World.git"}),
        400,
        "invalid_request",
    )

    s = create({"egress": {"mode": "allowlist", "allow": ["github.com"]}})
    status, got = request("POST", f"/v1/sandboxes/{s['id']}/git:clone", {"url": "https://github.com/octocat/Hello-World"})
    check("clone in an allowlist sandbox", status == 200 and got["branch"] == "master", (status, got))
    status, got = request(
        "POST", f"/v1/sandboxes/{s['id']}/git:clone", {"url": "https://gitlab.com/gitlab-org/gitlab-foss.git", "timeout_s": 30}
    )
    check("clone from a host outside the allowlist fails", status == 400, (status, got))
    request("DELETE", f"/v1/sandboxes/{s['id']}")

PREVIEW_APP = r"""
import json, socket, sys, threading, time
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

class H(BaseHTTPRequestHandler):
    protocol_version = "HTTP/1.1"
    def log_message(self, *a): pass
    def do_GET(self):
        if self.headers.get("Upgrade"):
            self.send_response(101)
            self.send_header("Upgrade", self.headers["Upgrade"])
            self.send_header("Connection", "Upgrade")
            self.end_headers()
            self.wfile.flush()
            while True:
                data = self.connection.recv(65536)
                if not data:
                    return
                self.connection.sendall(data[::-1])
        if self.path == "/sse":
            self.send_response(200)
            self.send_header("Content-Type", "text/event-stream")
            self.send_header("Transfer-Encoding", "chunked")
            self.end_headers()
            for n in (1, 2):
                chunk = f"data: {n}\n\n".encode()
                self.wfile.write(b"%x\r\n%s\r\n" % (len(chunk), chunk))
                self.wfile.flush()
                time.sleep(1)
            self.wfile.write(b"0\r\n\r\n")
            return
        body = json.dumps({"path": self.path, "port": self.server.server_address[1],
                           "headers": {k.lower(): v for k, v in self.headers.items()}}).encode()
        self.send_response(200)
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(body)))
        self.end_headers()
        self.wfile.write(body)
    def do_POST(self):
        body = self.rfile.read(int(self.headers["Content-Length"]))
        self.send_response(200)
        self.send_header("Content-Length", str(len(body)))
        self.end_headers()
        self.wfile.write(body.upper())

servers = [ThreadingHTTPServer(("127.0.0.1", port), H) for port in (3000, 3001)]
for s in servers[1:]:
    threading.Thread(target=s.serve_forever, daemon=True).start()
servers[0].serve_forever()
"""

def preview_request(url, method="GET", path=None, headers=None, body=None):
    """Sends a request to the preview listener with the URL's host name."""
    preview = urllib.parse.urlsplit(os.environ["SPAWNBOX_PREVIEW"])
    target = urllib.parse.urlsplit(url)
    conn = http.client.HTTPConnection(preview.hostname, preview.port, timeout=30)
    if path is None:
        path = target.path or "/"
        if target.query:
            path += "?" + target.query
    conn.request(method, path, body=body, headers={"Host": target.netloc, **(headers or {})})
    resp = conn.getresponse()
    raw = resp.read()
    conn.close()
    try:
        parsed = json.loads(raw)
    except json.JSONDecodeError:
        parsed = raw.decode(errors="replace")
    return resp.status, dict(resp.getheaders()), parsed

def preview_checks(sid):
    run(sid, f"cat > /tmp/app.py <<'EOF'\n{PREVIEW_APP}\nEOF")
    run(sid, "setsid python3 /tmp/app.py >/tmp/app.log 2>&1 < /dev/null &")
    out = run(sid, "for i in $(seq 50); do curl -s -o /dev/null localhost:3000 && curl -s -o /dev/null localhost:3001 && break; sleep 0.2; done; curl -s localhost:3000/x")
    check("preview app runs", '"port": 3000' in out["stdout"], (out, run(sid, "cat /tmp/app.log")))

    status, pub = request("POST", f"/v1/sandboxes/{sid}/ports", {"port": 3000, "access": "public"})
    check("publish a public port", status == 200 and pub["access"] == "public" and "3000-sbx-" in pub["url"], (status, pub))
    status, headers, got = preview_request(pub["url"] + "/hello?x=1")
    check("public preview", status == 200 and got["path"] == "/hello?x=1", (status, got))
    check(
        "preview forwards host headers",
        got["headers"]["host"] == urllib.parse.urlsplit(pub["url"]).netloc
        and got["headers"]["x-forwarded-host"] == got["headers"]["host"]
        and got["headers"]["x-forwarded-proto"] == "http",
        got,
    )
    status, _, got = preview_request(pub["url"], method="POST", path="/echo", body=b"shout", headers={"Content-Type": "text/plain"})
    check("preview POST body", status == 200 and got == "SHOUT", (status, got))

    preview = urllib.parse.urlsplit(os.environ["SPAWNBOX_PREVIEW"])
    conn = http.client.HTTPConnection(preview.hostname, preview.port, timeout=30)
    started = time.monotonic()
    conn.request("GET", "/sse", headers={"Host": urllib.parse.urlsplit(pub["url"]).netloc})
    resp = conn.getresponse()
    first = resp.read1(64)
    first_s = time.monotonic() - started
    rest = resp.read()
    conn.close()
    check("preview streams SSE", first.startswith(b"data: 1") and first_s < 0.9 and b"data: 2" in rest, (first, first_s, rest))

    sock = socket.create_connection((preview.hostname, preview.port), timeout=30)
    host = urllib.parse.urlsplit(pub["url"]).netloc
    sock.sendall(f"GET /ws HTTP/1.1\r\nHost: {host}\r\nUpgrade: reverse\r\nConnection: Upgrade\r\n\r\n".encode())
    head = b""
    while b"\r\n\r\n" not in head:
        head += sock.recv(1)
    sock.sendall(b"spawnbox")
    echoed = b""
    while len(echoed) < 8:
        echoed += sock.recv(64)
    sock.close()
    check("preview upgrades connections", head.startswith(b"HTTP/1.1 101") and echoed == b"xobnwaps", (head, echoed))

    status, pub6 = request("POST", f"/v1/sandboxes/{sid}/ports", {"port": 3001, "access": "public"})
    status, _, got = preview_request(pub6["url"])
    check("preview reaches a second port", status == 200 and got["port"] == 3001, (status, got))

    status, priv = request("POST", f"/v1/sandboxes/{sid}/ports", {"port": 3000, "access": "private"})
    check("republish as private", status == 200 and priv["access"] == "private" and "?" not in priv["url"], priv)
    status, _, got = preview_request(priv["url"])
    check("private preview needs a key", status == 401, (status, got))
    status, _, got = preview_request(priv["url"], headers={"Authorization": "Bearer sbk_wrong"})
    check("private preview rejects a wrong key", status == 401, (status, got))
    status, _, got = preview_request(priv["url"], headers={"Authorization": "Bearer " + KEY})
    check("private preview with a key", status == 200 and "authorization" not in got["headers"], (status, got))

    status, tok = request("POST", f"/v1/sandboxes/{sid}/ports", {"port": 3000, "access": "token", "ttl_s": 600})
    check("publish with a token", status == 200 and "spawnbox_token=spt_" in tok["url"] and tok["token_expires_at"], tok)
    bare = tok["url"].split("/?")[0]
    status, _, got = preview_request(bare)
    check("token preview needs the link", status == 401, (status, got))
    status, _, got = preview_request(bare + "/?spawnbox_token=spt_wrong")
    check("token preview rejects a wrong token", status == 401, (status, got))
    token = tok["url"].split("spawnbox_token=")[1]
    status, headers, _ = preview_request(f"{bare}/page?a=1&spawnbox_token={token}&b=2")
    cookie = headers.get("set-cookie", "")
    check(
        "token link sets a cookie and redirects",
        status == 302 and headers.get("location") == "/page?a=1&b=2" and cookie.startswith("spawnbox_preview=" + token) and "HttpOnly" in cookie,
        (status, headers),
    )
    status, _, got = preview_request(bare + "/page", headers={"Cookie": f"theme=dark; spawnbox_preview={token}"})
    check(
        "token cookie opens the preview and is not forwarded",
        status == 200 and got["headers"].get("cookie") == "theme=dark",
        (status, got),
    )
    status, page = request("GET", f"/v1/sandboxes/{sid}/ports")
    check("list ports", status == 200 and sorted(p["port"] for p in page["ports"]) == [3000, 3001], page)

    status, _ = request("DELETE", f"/v1/sandboxes/{sid}/ports/3001")
    check("unpublish", status == 204, status)
    status, _, got = preview_request(pub6["url"])
    check("unpublished port is gone", status == 404, (status, got))
    expect_error("unpublish twice", *request("DELETE", f"/v1/sandboxes/{sid}/ports/3001"), 404, "not_found")

    status, idle = request("POST", f"/v1/sandboxes/{sid}/ports", {"port": 4000, "access": "public"})
    status, _, got = preview_request(idle["url"])
    check("nothing listening is a 502", status == 502, (status, got))
    status, _, got = preview_request("http://3000-sbx-0000000000000000.localhost")
    check("unknown sandbox is a 404", status == 404, (status, got))
    expect_error("bad port", *request("POST", f"/v1/sandboxes/{sid}/ports", {"port": 0}), 400, "invalid_request")
    expect_error(
        "ttl only for token",
        *request("POST", f"/v1/sandboxes/{sid}/ports", {"port": 80, "access": "public", "ttl_s": 5}),
        400,
        "invalid_request",
    )
    request("DELETE", f"/v1/sandboxes/{sid}")
    status, _, got = preview_request(pub["url"])
    check("deleted sandbox has no previews", status == 404, (status, got))

def interactive_checks():
    s = create({"template": "smoke-jq"})
    terminal_checks(s["id"])
    git_checks(s["id"])
    preview_checks(s["id"])

def stamp(text):
    return datetime.datetime.fromisoformat(text.replace("Z", "+00:00")).timestamp()

def get_sandbox(sid):
    status, got = request("GET", f"/v1/sandboxes/{sid}")
    check("get sandbox", status == 200, (status, got))
    return got

def pause(sid, name="pause"):
    started = time.monotonic()
    status, got = request("POST", f"/v1/sandboxes/{sid}:pause")
    elapsed = time.monotonic() - started
    check(
        name,
        status == 200 and got["state"] == "paused" and got["expires_at"] is None and got["paused_at"],
        (status, got),
    )
    return got, elapsed

def pause_checks():
    s = create({"template": "smoke-jq", "timeout_s": 900})
    sid = s["id"]
    check("view has idle_pause_s", s["idle_pause_s"] == 600 and s["paused_at"] is None, s)
    run(sid, "echo kept > /workspace/note; setsid sh -c 'i=0; while :; do i=$((i+1)); echo $i > /tmp/count; sleep 0.2; done' >/dev/null 2>&1 < /dev/null &")
    run(sid, f"cat > /tmp/app.py <<'EOF'\n{PREVIEW_APP}\nEOF")
    run(sid, "setsid python3 /tmp/app.py >/tmp/app.log 2>&1 < /dev/null &")
    run(sid, "for i in $(seq 50); do curl -s -o /dev/null localhost:3000 && break; sleep 0.2; done")
    status, pub = request("POST", f"/v1/sandboxes/{sid}/ports", {"port": 3000, "access": "public"})
    check("publish before pause", status == 200, (status, pub))
    run(sid, "timeout 5 getent hosts example.com")
    before = get_sandbox(sid)

    paused, pause_s = pause(sid)
    report["pause_s"] = round(pause_s, 3)
    paused_again, _ = pause(sid, "pause is idempotent")
    check("second pause keeps paused_at", paused_again["paused_at"] == paused["paused_at"], paused_again)
    check("paused sandbox is listed as paused", get_sandbox(sid)["state"] == "paused")
    time.sleep(5)

    started = time.monotonic()
    out = run(sid, "cat /workspace/note; cat /tmp/count; sleep 1; cat /tmp/count")
    report["exec_resume_s"] = round(time.monotonic() - started, 3)
    lines = out["stdout"].split("\n")
    check("exec wakes the sandbox with its files", lines[0] == "kept", out)
    check("background processes survive a pause", int(lines[2]) > int(lines[1]), out)
    after = get_sandbox(sid)
    check("woken sandbox is running", after["state"] == "running" and after["paused_at"] is None, after)
    shift = stamp(after["expires_at"]) - stamp(before["expires_at"])
    check("paused time does not count toward the timeout", shift >= 4.5, (before, after))
    out = run(sid, "date +%s")
    check("guest clock is right after resume", abs(int(out["stdout"]) - time.time()) < 3, out)
    out = run(sid, "timeout 5 getent hosts example.com")
    check("network works after resume", out["exit_code"] == 0, out)

    pause(sid)
    started = time.monotonic()
    status, _, got = preview_request(pub["url"] + "/woken")
    report["preview_resume_s"] = round(time.monotonic() - started, 3)
    check("preview wakes the sandbox", status == 200 and got["path"] == "/woken", (status, got))

    pause(sid)
    status, body = raw("GET", files_path(sid, "/workspace/note"))
    check("file read wakes the sandbox", status == 200 and body == b"kept\n", (status, body))

    pause(sid)
    t = Terminal(sid, cmd="cat /workspace/note")
    last = t.finish()
    check("terminal wakes the sandbox", b"kept" in t.output and last and last["exit_code"] == 0, (t.output, last))

    pause(sid)
    status, pub2 = request("POST", f"/v1/sandboxes/{sid}/ports", {"port": 3001, "access": "public"})
    check("publish while paused", status == 200 and "3001-sbx-" in pub2["url"], (status, pub2))
    status, page = request("GET", f"/v1/sandboxes/{sid}/ports")
    check("list ports while paused", status == 200 and sorted(p["port"] for p in page["ports"]) == [3000, 3001], page)
    status, _ = request("DELETE", f"/v1/sandboxes/{sid}/ports/3001")
    check("unpublish while paused", status == 204, status)
    check("port changes do not wake the sandbox", get_sandbox(sid)["state"] == "paused")

    with concurrent.futures.ThreadPoolExecutor(8) as pool:
        outs = list(pool.map(lambda i: request("POST", f"/v1/sandboxes/{sid}/exec", {"cmd": f"echo {i}"}), range(8)))
    check("concurrent calls share one resume", all(o[0] == 200 and o[1]["stdout"] == f"{i}\n" for i, o in enumerate(outs)), outs)

    status, got = request("POST", f"/v1/sandboxes/{sid}:resume")
    check("explicit resume of a running sandbox", status == 200 and got["state"] == "running", (status, got))
    out = run(sid, "head -c 600M /dev/urandom > /dev/shm/fill && md5sum < /dev/shm/fill")
    _, pause_s = pause(sid, "pause with most memory in use")
    report["pause_full_s"] = round(pause_s, 3)
    check("pause with most memory in use finishes", pause_s < 60, pause_s)
    again = run(sid, "md5sum < /dev/shm/fill; rm /dev/shm/fill")
    check("memory survives a pause", again["stdout"] == out["stdout"], (out, again))

    pause(sid)
    started = time.monotonic()
    status, got = request("POST", f"/v1/sandboxes/{sid}:resume")
    report["resume_s"] = round(time.monotonic() - started, 3)
    check("explicit resume", status == 200 and got["state"] == "running" and got["expires_at"], (status, got))
    out = run(sid, "cat /workspace/note")
    check("resumed sandbox runs commands", out["stdout"] == "kept\n", out)

    expect_error("unknown action", *request("POST", f"/v1/sandboxes/{sid}:explode"), 404, "not_found")
    expect_error("pause an unknown sandbox", *request("POST", "/v1/sandboxes/sbx_0000000000000000:pause"), 404, "not_found")
    expect_error("idle_pause_s too large", *request("POST", "/v1/sandboxes", {"idle_pause_s": 10**9}), 400, "invalid_request")

    pause(sid)
    status, _ = request("DELETE", f"/v1/sandboxes/{sid}")
    check("delete a paused sandbox", status == 204, status)
    check("deleted paused sandbox", get_sandbox(sid)["state"] == "deleted")
    expect_error("resume a deleted sandbox", *request("POST", f"/v1/sandboxes/{sid}:resume"), 409, "conflict")

    idle = create({"idle_pause_s": 2})
    check("create sets idle_pause_s", idle["idle_pause_s"] == 2, idle)
    stream = sse(idle["id"], "sleep 4; echo done")
    check("a running command keeps the sandbox awake", any(e == "exit" for _, e, _ in stream) and get_sandbox(idle["id"])["state"] == "running", stream)
    deadline = time.monotonic() + 20
    while get_sandbox(idle["id"])["state"] != "paused" and time.monotonic() < deadline:
        time.sleep(0.5)
    check("idle sandbox pauses itself", get_sandbox(idle["id"])["state"] == "paused")
    out = run(idle["id"], "echo awake")
    check("idle-paused sandbox wakes", out["stdout"] == "awake\n", out)
    never = create({"idle_pause_s": 0})
    time.sleep(3)
    check("idle_pause_s 0 never pauses", get_sandbox(never["id"])["state"] == "running")
    for x in (idle, never):
        request("DELETE", f"/v1/sandboxes/{x['id']}")

    keep = create({"template": "smoke-jq", "timeout_s": 900})
    run(keep["id"], "echo survives > /workspace/restart")
    pause(keep["id"])
    report["paused_id"] = keep["id"]

def restart_checks(build_id, paused_id):
    got = get_sandbox(paused_id)
    check("paused sandbox survives a restart", got["state"] == "paused", got)
    out = run(paused_id, "cat /workspace/restart")
    check("paused sandbox resumes after a restart", out["stdout"] == "survives\n", out)
    request("DELETE", f"/v1/sandboxes/{paused_id}")
    status, got = request("GET", "/v1/templates/smoke-jq")
    check("template survives restart", status == 200 and got["current_build"] == build_id, got)
    t = create({"template": "smoke-jq"})
    out = run(t["id"], "jq -n '3'; cat /workspace/warm")
    check("restored build works", out["stdout"] == "3\nuser\n", out)
    request("DELETE", f"/v1/sandboxes/{t['id']}")
    status, _ = request("DELETE", "/v1/templates/smoke-jq")
    check("delete built template", status == 204, status)
    expect_error(
        "create from deleted template",
        *request("POST", "/v1/sandboxes", {"template": "smoke-jq"}),
        400,
        "invalid_request",
    )

def start_job(sid, cmd, want=201, **fields):
    status, job = request("POST", f"/v1/sandboxes/{sid}/jobs", {"cmd": cmd, **fields})
    check(f"start job {cmd[:40]!r}", status == want, (status, job))
    return job

def get_job(sid, job):
    status, got = request("GET", f"/v1/sandboxes/{sid}/jobs/{job}")
    check("get job", status == 200, (status, got))
    return got

def cancel_job(sid, job):
    status, got = request("POST", f"/v1/sandboxes/{sid}/jobs/{job}:cancel")
    check("cancel job", status == 200, (status, got))
    return got

def output_path(sid, job, stream="stdout", offset=0, wait_s=0):
    return f"/v1/sandboxes/{sid}/jobs/{job}/output?stream={stream}&offset={offset}&wait_s={wait_s}"

def job_output(sid, job, stream="stdout", offset=0, wait_s=0):
    conn = http.client.HTTPConnection(URL.hostname, URL.port, timeout=120)
    conn.request("GET", output_path(sid, job, stream, offset, wait_s), headers={"Authorization": "Bearer " + KEY})
    resp = conn.getresponse()
    data = resp.read()
    conn.close()
    check("read job output", resp.status == 200, (resp.status, data[:300]))
    check("next offset", int(resp.getheader("X-Spawnbox-Next-Offset")) == offset + len(data), dict(resp.getheaders()))
    return data, resp.getheader("X-Spawnbox-Output-End") == "true", resp.getheader("X-Spawnbox-Output-Truncated") == "true"

def all_output(sid, job, stream="stdout", limit_s=120):
    data, deadline = b"", time.monotonic() + limit_s
    while True:
        part, end, truncated = job_output(sid, job, stream, len(data), 30)
        data += part
        if end:
            return data, truncated
        check("job output ends in time", time.monotonic() < deadline, len(data))

def finish_job(sid, job, limit_s=120):
    all_output(sid, job, limit_s=limit_s)
    got = get_job(sid, job)
    check("a job is finished once its output ended", got["state"] == "finished" and got["finished_at"], got)
    return got

def persistent_sandbox(**fields):
    status, got = request("PATCH", "/v1/tenants/default", {"quotas": {"persistent_sandboxes": 5}})
    check("allow persistent sandboxes", status == 200, (status, got))
    return create({"persistent": True, **fields})["id"]

def job_checks():
    sid = create({"timeout_s": 1800, "env": {"FROM_SANDBOX": "sandbox", "BOTH": "sandbox"}})["id"]

    started = time.monotonic()
    job = start_job(sid, "echo one; sleep 2; echo two; echo bad >&2; exit 3")
    report["job_start_s"] = round(time.monotonic() - started, 3)
    check("a start does not wait for the command", report["job_start_s"] < 1.5, report["job_start_s"])
    check("a new job runs", job["id"].startswith("job_") and job["state"] == "running" and job["exit_code"] is None, job)
    data, end, _ = job_output(sid, job["id"], wait_s=10)
    check("output can be read while the job runs", data == b"one\n" and not end, (data, end))
    started = time.monotonic()
    data, end, _ = job_output(sid, job["id"], offset=4, wait_s=30)
    waited = time.monotonic() - started
    check("a waiting read returns with the new output", data == b"two\n" and 0.5 < waited < 5, (data, waited))
    done = finish_job(sid, job["id"])
    check(
        "a finished job has its result",
        done["exit_code"] == 3 and done["signal"] is None and 1900 < done["duration_ms"] < 5000
        and done["stdout_bytes"] == 8 and done["stderr_bytes"] == 4 and not done["timed_out"] and not done["cancelled"],
        done,
    )
    check("stderr is separate", all_output(sid, job["id"], "stderr") == (b"bad\n", False))
    check("output can be read again", all_output(sid, job["id"]) == (b"one\ntwo\n", False))
    expect_error("offset past the end", *request("GET", output_path(sid, job["id"], offset=9)), 400, "invalid_request")

    job = start_job(sid, "echo $FROM_SANDBOX $BOTH $OWN; pwd; whoami", cwd="/tmp", user="root", env={"BOTH": "job", "OWN": "own"})
    check("job env, cwd and user", all_output(sid, job["id"])[0] == b"sandbox job own\n/tmp\nroot\n", all_output(sid, job["id"]))
    job = start_job(sid, "kill -KILL $$")
    done = finish_job(sid, job["id"])
    check("a killed job has its signal", done["signal"] == 9 and done["exit_code"] is None, done)
    job = start_job(sid, "grep NoNewPrivs /proc/self/status; cat", no_new_privs=True)
    data, _ = all_output(sid, job["id"])
    check("a job has no stdin and can drop privileges", data in (b"NoNewPrivs:\t1\n", b""), data)

    same = {"id": "build-1", "env": {"A": "1", "B": "2"}}
    line = "echo ran >> /workspace/ran; sleep 1; echo built"
    with concurrent.futures.ThreadPoolExecutor(6) as pool:
        replies = list(pool.map(lambda _: request("POST", f"/v1/sandboxes/{sid}/jobs", {"cmd": line, **same}), range(6)))
    check("one of six equal starts is new", sorted(s for s, _ in replies) == [200] * 5 + [201], replies)
    finish_job(sid, "build-1")
    again = start_job(sid, line, want=200, **same)
    check("a repeat gives the finished job", again["state"] == "finished" and again["exit_code"] == 0, again)
    check("the command ran once", run(sid, "cat /workspace/ran")["stdout"] == "ran\n")
    for name, body in [
        ("command", {"cmd": "echo other", **same}),
        ("env", {"cmd": line, "id": "build-1"}),
        ("timeout", {"cmd": line, "timeout_s": 5, **same}),
    ]:
        expect_error(f"same id, other {name}", *request("POST", f"/v1/sandboxes/{sid}/jobs", body), 409, "conflict")

    conn = socket.create_connection((URL.hostname, URL.port), timeout=10)
    body = json.dumps({"id": "gone", "cmd": "sleep 1; echo still here"}).encode()
    conn.sendall(
        f"POST /v1/sandboxes/{sid}/jobs HTTP/1.1\r\nHost: x\r\nAuthorization: Bearer {KEY}\r\n"
        f"Content-Type: application/json\r\nContent-Length: {len(body)}\r\n\r\n".encode() + body
    )
    time.sleep(0.05)
    conn.close()
    status, got = request("POST", f"/v1/sandboxes/{sid}/jobs", json.loads(body))
    check("start after a dropped connection", status in (200, 201), (status, got))
    check("the job outlives its caller", all_output(sid, "gone")[0] == b"still here\n")

    job = start_job(sid, "head -c 9000000 /dev/zero | tr '\\0' x; echo end >&2")
    data, truncated = all_output(sid, job["id"])
    done = get_job(sid, job["id"])
    check(
        "output is cut at 8 MiB",
        truncated and len(data) == 8 << 20 and set(data) == {120} and done["stdout_truncated"]
        and done["stdout_bytes"] == 8 << 20 and done["exit_code"] == 0 and not done["stderr_truncated"],
        (len(data), done),
    )
    check("one read has at most 1 MiB", len(job_output(sid, job["id"])[0]) == 1 << 20)
    job = start_job(sid, "head -c 3000000 /dev/urandom > /workspace/blob; cat /workspace/blob")
    data, truncated = all_output(sid, job["id"])
    want = run(sid, "sha256sum < /workspace/blob")["stdout"].split()[0]
    check("binary output is exact", hashlib.sha256(data).hexdigest() == want and not truncated, len(data))

    tree = "sh -c 'sleep 301 & sleep 302' & sleep 303"
    alive = "ps ax -o args | grep -c '^sleep 30[0-9]' || true"
    job = start_job(sid, f"echo up; {tree}")
    job_output(sid, job["id"], wait_s=10)
    time.sleep(0.5)
    check("the job's processes run", run(sid, alive)["stdout"] == "3\n", run(sid, alive))
    got = cancel_job(sid, job["id"])
    check("a cancel is recorded", got["cancelled"] is True, got)
    done = finish_job(sid, job["id"])
    check("a cancelled job ends", done["signal"] == 15 and done["cancelled"] and not done["timed_out"] and done["duration_ms"] < 5000, done)
    check("a cancel stops the whole tree", run(sid, alive)["stdout"] == "0\n", run(sid, "ps ax"))
    check("a second cancel changes nothing", cancel_job(sid, job["id"]) == done)
    job = start_job(sid, "trap '' TERM; echo up; while :; do sleep 0.2; done")
    job_output(sid, job["id"], wait_s=10)
    started = time.monotonic()
    cancel_job(sid, job["id"])
    done = finish_job(sid, job["id"])
    took = time.monotonic() - started
    check("a job that ignores SIGTERM is killed", done["signal"] == 9 and 4 < took < 8, (done, took))
    job = start_job(sid, "echo up; sleep 304", timeout_s=1)
    done = finish_job(sid, job["id"])
    check("a job times out", done["timed_out"] and not done["cancelled"] and done["signal"] == 15 and 900 < done["duration_ms"] < 3000, done)

    started = time.monotonic()
    job = start_job(sid, "(while :; do echo tick; sleep 0.1; done) & echo $! > /workspace/child; echo parent")
    done = finish_job(sid, job["id"])
    check("a child in the background does not hold the job", time.monotonic() - started < 5 and done["exit_code"] == 0, done)
    size = get_job(sid, job["id"])["stdout_bytes"]
    time.sleep(1)
    check("the child keeps running", run(sid, "kill -0 $(cat /workspace/child) && echo yes")["stdout"] == "yes\n")
    check("a finished job's output does not change", get_job(sid, job["id"])["stdout_bytes"] == size)
    run(sid, "kill $(cat /workspace/child)")

    for name, body in [
        ("no command", {}),
        ("empty command", {"cmd": ""}),
        ("bad id", {"cmd": "true", "id": "../x"}),
        ("long id", {"cmd": "true", "id": "x" * 65}),
        ("zero timeout", {"cmd": "true", "timeout_s": 0}),
        ("long timeout", {"cmd": "true", "timeout_s": 86401}),
        ("stdin", {"cmd": "true", "stdin": "x"}),
        ("unknown user", {"cmd": "true", "user": "nobody-here", "id": "retry"}),
        ("missing cwd", {"cmd": "true", "cwd": "/no/such/dir", "id": "retry"}),
    ]:
        expect_error(f"start with {name}", *request("POST", f"/v1/sandboxes/{sid}/jobs", body), 400, "invalid_request")
    start_job(sid, "true", id="retry")
    expect_error("unknown job", *request("GET", f"/v1/sandboxes/{sid}/jobs/nope"), 404, "not_found")
    expect_error("cancel an unknown job", *request("POST", f"/v1/sandboxes/{sid}/jobs/nope:cancel"), 404, "not_found")
    expect_error("output of an unknown job", *request("GET", output_path(sid, "nope")), 404, "not_found")
    expect_error("job in an unknown sandbox", *request("POST", "/v1/sandboxes/sbx_0000000000000000/jobs", {"cmd": "true"}), 404, "not_found")
    expect_error("a long wait", *request("GET", output_path(sid, "retry", wait_s=61)), 400, "invalid_request")
    expect_error("an unknown stream", *request("GET", output_path(sid, "retry", stream="both")), 400, "invalid_request")

    many = [start_job(sid, "sleep 305", id=f"many-{i}")["id"] for i in range(32)]
    expect_error("33 jobs at once", *request("POST", f"/v1/sandboxes/{sid}/jobs", {"cmd": "true", "id": "over"}), 429, "quota_exceeded")
    with concurrent.futures.ThreadPoolExecutor(8) as pool:
        list(pool.map(lambda job: cancel_job(sid, job), many))
    for job in many:
        finish_job(sid, job)
    finish_job(sid, start_job(sid, "true", id="over")["id"])

    status, got = request("GET", f"/v1/sandboxes/{sid}/jobs")
    ids = [job["id"] for job in got["jobs"]]
    check("list has every job in order", status == 200 and ids[-1] == "over" and set(many) < set(ids) and len(set(ids)) == len(ids), ids)

    for i in range(34):
        finish_job(sid, start_job(sid, "head -c 8388608 /dev/zero", id=f"big-{i}")["id"])
    first = get_job(sid, "build-1")
    check("old output goes when 256 MiB are stored", first["output_removed"] and first["exit_code"] == 0, first)
    expect_error("removed output", *request("GET", output_path(sid, "build-1")), 409, "conflict")
    check("new output stays", not get_job(sid, "big-33")["output_removed"])
    check("a repeat still finds the old job", start_job(sid, line, want=200, **same)["output_removed"])

    job = start_job(sid, "i=0; while [ $i -lt 60 ]; do i=$((i+1)); echo $i; sleep 0.2; done", id="paused")
    data, _, _ = job_output(sid, "paused", wait_s=10)
    pause(sid)
    time.sleep(3)
    rest, _ = all_output(sid, "paused")
    check("a job goes on after a pause", rest == b"".join(b"%d\n" % i for i in range(1, 61)) and rest.startswith(data), rest[-50:])
    check("a job read wakes the sandbox", get_sandbox(sid)["state"] == "running")

    start_job(sid, "sleep 6; echo late", id="waits")
    with concurrent.futures.ThreadPoolExecutor(1) as pool:
        started = time.monotonic()
        reading = pool.submit(job_output, sid, "waits", wait_s=60)
        time.sleep(1)
        pause(sid)
        got, took = reading.result(), time.monotonic() - started
    check("a pause ends a waiting read", got == (b"", False, False) and took < 5, (got, took))
    check("the ended read does not wake the sandbox", get_sandbox(sid)["state"] == "paused")
    check("the next read goes on", all_output(sid, "waits")[0] == b"late\n")

    start_job(sid, "sleep 100", id="slow", timeout_s=6)
    time.sleep(1)
    pause(sid)
    time.sleep(8)
    get_job(sid, "slow")
    time.sleep(1)
    check("paused time does not count toward a job's timeout", get_job(sid, "slow")["state"] == "running")
    check("the job times out after the resume", finish_job(sid, "slow")["timed_out"])

    start_job(sid, "echo source; sleep 306", id="forked")
    status, got = request("POST", f"/v1/sandboxes/{sid}:fork", {"count": 1})
    if status in (200, 201):
        copy = got["sandboxes"][0]["id"]
        status, got = request("GET", f"/v1/sandboxes/{copy}/jobs")
        check("a copy does not list its source's jobs", status == 200 and got["jobs"] == [], got)
        start_job(copy, "echo copy", id="forked")
        check("a copy has its own job IDs", all_output(copy, "forked")[0] == b"copy\n")
        check("the source keeps its job", get_job(sid, "forked")["state"] == "running")
        request("DELETE", f"/v1/sandboxes/{copy}")
    report["fork_status"] = status
    time.sleep(2)
    status, page = request("GET", f"/v1/sandboxes/{sid}/events?type=job.*&limit=1000")
    seen = [(e["type"], e["attrs"]["job"]) for e in page["events"]]
    check("job events", seen.count(("job.started", "build-1")) == 1 and seen.count(("job.finished", "build-1")) == 1, seen[:10])
    ended = next(e["attrs"] for e in page["events"] if e["type"] == "job.finished" and e["attrs"]["job"] == "paused")
    check("the event has the result", ended["exit_code"] == 0 and ended["duration_ms"] > 0, ended)
    status, _ = request("DELETE", f"/v1/sandboxes/{sid}")
    check("delete a sandbox with a running job", status == 204, status)

    idle = create({"idle_pause_s": 2})["id"]
    start_job(idle, "sleep 8; echo slept", id="quiet")
    time.sleep(6)
    check("a running job keeps the sandbox awake", get_sandbox(idle)["state"] == "running")
    deadline = time.monotonic() + 25
    while get_sandbox(idle)["state"] != "paused" and time.monotonic() < deadline:
        time.sleep(0.5)
    check("the sandbox pauses after the job", get_sandbox(idle)["state"] == "paused")
    check("the result is there after an idle pause", all_output(idle, "quiet")[0] == b"slept\n")
    request("DELETE", f"/v1/sandboxes/{idle}")

    kept = persistent_sandbox()
    start_job(kept, "echo first", id="done")
    finish_job(kept, "done")
    start_job(kept, "i=0; while [ $i -lt 150 ]; do i=$((i+1)); echo $i; sleep 0.2; done", id="long")
    report["jobs_kept_id"] = kept

def job_restart_checks(sid):
    got = get_job(sid, "long")
    check("a job survives a server restart", got["state"] in ("running", "finished") and not got["cancelled"], got)
    data, _ = all_output(sid, "long")
    check("its output has no gap", data == b"".join(b"%d\n" % i for i in range(1, 151)), data[-50:])
    check("a job from before the restart is not run again", start_job(sid, "echo first", want=200, id="done")["exit_code"] == 0)
    start_job(sid, "sleep 307", id="running")
    start_job(sid, "echo saved; echo > /workspace/crash", id="finished")
    finish_job(sid, "finished")

def job_lost_checks(sid):
    check("the sandbox is cold after a crash", get_sandbox(sid)["state"] == "cold", get_sandbox(sid))
    for job in ("running", "finished", "done"):
        got = get_job(sid, job)
        check(f"job {job} is lost", got["state"] == "lost" and got["exit_code"] is None and got["output_removed"], got)
    expect_error("output of a lost job", *request("GET", output_path(sid, "running")), 409, "conflict")
    check("cancel a lost job", cancel_job(sid, "running")["state"] == "lost")
    check("a repeat of a lost job does not run it", start_job(sid, "sleep 307", want=200, id="running")["state"] == "lost")
    check("reads do not start a cold sandbox", get_sandbox(sid)["state"] == "cold")
    start_job(sid, "ls /workspace; echo new", id="fresh")
    check("a new job starts the sandbox", all_output(sid, "fresh")[0] == b"new\n" and get_sandbox(sid)["generation"] > 1, get_sandbox(sid))
    status, got = request("GET", f"/v1/sandboxes/{sid}/jobs")
    states = {job["id"]: job["state"] for job in got["jobs"]}
    check("the list has lost and new jobs", states == {"done": "lost", "long": "lost", "running": "lost", "finished": "lost", "fresh": "finished"}, states)
    check("a lost job stays lost", get_job(sid, "finished")["state"] == "lost")
    status, _ = request("DELETE", f"/v1/sandboxes/{sid}")
    check("delete the persistent sandbox", status == 204, status)

def attach(sid, job, **params):
    t = Terminal(sid, f"jobs/{job}/attach", **params)
    check(f"attach to {job}", t.ws.accepted, t.ws.head)
    return t

def refused_attach(name, want, sid, job, **params):
    t = Terminal(sid, f"jobs/{job}/attach", **params)
    t.ws.sock.close()
    check(f"attach is refused: {name}", t.ws.status == want, t.ws.head)

def session_token(sid, **fields):
    status, got = request("POST", f"/v1/sandboxes/{sid}/session-tokens", fields)
    check(f"make a {fields['audience']} token", status == 200, (status, got))
    return got["token"]

def terminal_job_checks():
    sid = create({"timeout_s": 1800})["id"]

    line = "tty; stty size; echo T=$TERM U=$(id -un); read a; echo got=$a; stty size; exit 3"
    job = start_job(sid, line, id="shell", tty={"cols": 100, "rows": 30})
    check("a terminal job shows its size", job["tty"] == {"cols": 100, "rows": 30}, job)
    check("a repeat gives the same job", start_job(sid, line, want=200, id="shell", tty={"cols": 100, "rows": 30})["id"] == "shell")
    body = {"cmd": line, "id": "shell"}
    expect_error("same id, no terminal", *request("POST", f"/v1/sandboxes/{sid}/jobs", body), 409, "conflict")
    t = attach(sid, "shell")
    check("a job has a terminal of the asked size", t.until(r"/dev/\S+\s+30 100\s+T=xterm-256color U=user\s"), t.output)
    check("the first frame says where the output starts", t.messages[0] == {"type": "attached", "offset": 0, "cols": 100, "rows": 30}, t.messages)
    t.ws.text({"type": "resize", "cols": 120, "rows": 40})
    t.ws.text({"type": "input", "data": "he"})
    t.ws.send(b"llo\n")
    last = t.finish()
    check("typing and resizing reach the job", re.search(rb"got=hello\s+40 120\s", t.output), t.output)
    check(
        "the last frame is the result",
        last["type"] == "exit" and last["exit_code"] == 3 and last["signal"] is None and not last["timed_out"]
        and not last["cancelled"] and last["duration_ms"] > 0,
        t.messages,
    )
    check("a viewer hears the new size", {"type": "resize", "cols": 120, "rows": 40} in t.messages, t.messages)
    done = get_job(sid, "shell")
    check("the job has its result", done["exit_code"] == 3 and done["tty"] == {"cols": 120, "rows": 40} and done["stderr_bytes"] == 0, done)
    check("the output endpoint has the same bytes", all_output(sid, "shell") == (t.output, False))
    check("stderr is empty", all_output(sid, "shell", "stderr") == (b"", False))
    t = attach(sid, "shell", view="true")
    check("a finished job plays back", t.finish()["exit_code"] == 3 and t.output == all_output(sid, "shell")[0], t.messages)

    finish_job(sid, start_job(sid, "stty size; echo err >&2", id="plain", tty={})["id"])
    check("the default size, and stderr on the terminal", all_output(sid, "plain")[0] == b"24 80\r\nerr\r\n", all_output(sid, "plain"))
    finish_job(sid, start_job(sid, "echo no", id="pipe")["id"])
    check("a job without a terminal says so", get_job(sid, "pipe")["tty"] is None)

    start_job(sid, "i=0; while [ $i -lt 200 ]; do i=$((i+1)); echo line-$i; sleep 0.03; done", id="lines", tty={})
    first = attach(sid, "lines")
    check("the first viewer reads", first.until(r"line-20\r"), first.output)
    first.ws.sock.close()
    time.sleep(1)
    check("the job goes on without a viewer", get_job(sid, "lines")["state"] == "running")
    second = attach(sid, "lines", offset=len(first.output))
    second.finish()
    want = b"".join(b"line-%d\r\n" % i for i in range(1, 201))
    check("a new connection goes on at the offset", first.output + second.output == want, (len(first.output), len(second.output), len(want)))

    start_job(sid, "trap 'echo size=$(stty size)' WINCH; echo up; while :; do sleep 0.1; done", id="shared", tty={})
    one, two = attach(sid, "shared"), attach(sid, "shared", view="true")
    check("both viewers see the output", one.until("up") and two.until("up"), (one.output, two.output))
    three = attach(sid, "shared", cols=80, rows=24)
    check("an attach with the same size draws again", one.until("size=24 80") and two.until("size=24 80"), one.output)
    three.ws.close()
    two.ws.send(b"\x03")
    two.ws.text({"type": "resize", "cols": 10, "rows": 10})
    deadline = time.monotonic() + 10
    while len([m for m in two.messages if m["type"] == "error"]) < 2 and time.monotonic() < deadline:
        two.until("never", 0.5)
    check("a viewer that types gets errors", [m["message"] for m in two.messages if m["type"] == "error"] == ["this connection can only view the job"] * 2, two.messages)
    one.ws.text({"type": "resize", "cols": 0, "rows": 5})
    one.ws.text({"nonsense": 1})
    one.ws.text({"type": "resize", "cols": 90, "rows": 25})
    check("bad messages do not end the connection", one.until("size=25 90") and two.until("size=25 90"), (one.output, one.messages))
    check("bad messages give errors", len([m for m in one.messages if m["type"] == "error"]) == 2, one.messages)
    one.ws.send(b"\x03")
    last = one.finish()
    check("ctrl-c reaches the job", last["type"] == "exit" and last["signal"] == 2 or last["exit_code"] == 130, last)
    check("the viewer gets the same result", two.finish() == last, two.messages)

    size, kept = 20_000_000, 8 << 20
    start_job(sid, f"stty -opost; seq -f %09.0f 1 {size // 10}", id="ring", tty={})
    done = finish_job(sid, "ring")
    want = b"".join(b"%09d\n" % i for i in range(1, size // 10 + 1))
    check("all output is counted", done["stdout_bytes"] == size and done["stdout_truncated"], done)
    t = attach(sid, "ring", offset=0)
    t.finish(60)
    check("the last 8 MiB are kept", t.messages[0]["offset"] == size - kept and t.output == want[-kept:], (t.messages, len(t.output)))
    t = attach(sid, "ring")
    t.finish()
    check("an attach starts with the last 256 KiB", t.messages[0]["offset"] == size - (256 << 10) and t.output == want[-(256 << 10):], t.messages[:1])
    refused_attach("offset past the end", 400, sid, "ring", offset=size + 1)

    start_job(sid, f"stty -opost; echo up; sleep 2; seq -f %09.0f 1 {size // 5}; sleep 1", id="slow", tty={})
    t = attach(sid, "slow")
    t.until("up")
    deadline = time.monotonic() + 120
    while get_job(sid, "slow")["state"] == "running" and time.monotonic() < deadline:
        time.sleep(0.5)
    check("a slow viewer does not hold the job", get_job(sid, "slow")["state"] == "finished")
    last = t.finish(60)
    skips = [m for m in t.messages if m["type"] == "skipped"]
    check("a slow viewer skips old output", skips and last["type"] == "exit" and t.output.endswith(b"%09d\n" % (size // 5)), t.messages)
    report["slow_viewer"] = {"skips": len(skips), "read_bytes": len(t.output)}

    start_job(sid, "stty raw -echo; echo up; sleep 8; echo still", id="deaf", tty={})
    t = attach(sid, "deaf")
    t.until("up")
    for _ in range(8):
        t.ws.send(b"x" * 65536)
    check("a job that does not read input gives an error, not a hang", t.until("still", 30) and any("input was dropped" in m.get("message", "") for m in t.messages), t.messages)
    check("the job still ends", t.finish()["type"] == "exit", t.messages)

    start_job(sid, "cat > /dev/null; echo closed", id="eof", tty={})
    t = attach(sid, "eof")
    t.ws.send(b"abc\n\x04")
    check("ctrl-d ends the input", t.finish()["exit_code"] == 0 and b"closed" in t.output, t.output)
    started = time.monotonic()
    start_job(sid, "(trap '' HUP; sleep 20) & echo parent", id="child", tty={})
    finish_job(sid, "child")
    check("a child on the terminal does not hold the job", time.monotonic() - started < 6, time.monotonic() - started)

    start_job(sid, "echo up; sleep 308", id="stopped", tty={})
    t = attach(sid, "stopped")
    t.until("up")
    cancel_job(sid, "stopped")
    last = t.finish()
    check("a viewer hears a cancel", last["cancelled"] and last["signal"] is not None, last)
    start_job(sid, "echo up; sleep 309", id="late", tty={}, timeout_s=2)
    check("a viewer hears a timeout", attach(sid, "late").finish()["timed_out"])

    start_job(sid, "i=0; while [ $i -lt 40 ]; do i=$((i+1)); echo $i; sleep 0.2; done", id="paused", tty={})
    t = attach(sid, "paused")
    t.until("3\r")
    pause(sid)
    last = t.finish()
    check("a pause ends the connection", last["type"] == "error" and "attach again" in last["message"], t.messages)
    time.sleep(1)
    check("the ended connection does not wake the sandbox", get_sandbox(sid)["state"] == "paused")
    again = attach(sid, "paused", offset=len(t.output))
    check("an attach wakes the sandbox and the job goes on", again.finish()["exit_code"] == 0 and t.output + again.output == b"".join(b"%d\r\n" % i for i in range(1, 41)), (t.output, again.output))

    start_job(sid, "read a; echo got=$a", id="mine", tty={})
    token = session_token(sid, audience="job", job="mine")
    refused_attach("job token without view", 401, sid, "mine", session_token=token)
    refused_attach("job token, view=false", 401, sid, "mine", session_token=token, view="false")
    refused_attach("job token for another job", 401, sid, "shell", session_token=token, view="true")
    t = Terminal(sid, session_token=token)
    check("a job token does not open a shell", t.ws.status == 401, t.ws.head)
    viewer = attach(sid, "mine", session_token=token, view="true")
    viewer.ws.send(b"no\n")
    typist = attach(sid, "mine", session_token=session_token(sid, audience="terminal"))
    typist.ws.send(b"yes\n")
    check("only the terminal token can type", typist.finish()["exit_code"] == 0 and b"got=yes" in typist.output and viewer.finish()["exit_code"] == 0, (typist.output, viewer.messages))
    for name, fields in [
        ("no job", {"audience": "job"}),
        ("bad job", {"audience": "job", "job": "../x"}),
        ("job and port", {"audience": "job", "job": "mine", "port": 80}),
        ("terminal and job", {"audience": "terminal", "job": "mine"}),
    ]:
        expect_error(f"token with {name}", *request("POST", f"/v1/sandboxes/{sid}/session-tokens", fields), 400, "invalid_request")

    refused_attach("no terminal", 409, sid, "pipe")
    refused_attach("unknown job", 404, sid, "nope")
    refused_attach("unknown sandbox", 404, "sbx_0000000000000000", "nope")
    refused_attach("bad key", 401, sid, "shell", key="sbk_wrong")
    refused_attach("unknown field", 400, sid, "shell", colour="red")
    refused_attach("cols without rows", 400, sid, "shell", cols=80)
    refused_attach("a viewer with a size", 400, sid, "shell", cols=80, rows=24, view="true")
    refused_attach("a size of 0", 400, sid, "shell", cols=0, rows=24)
    status, got = request("GET", f"/v1/sandboxes/{sid}/jobs/shell/attach")
    check("attach needs a WebSocket", status in (400, 426), (status, got))
    for name, tty in [("zero", {"cols": 0}), ("large", {"rows": 1001}), ("unknown", {"depth": 1}), ("bool", True)]:
        expect_error(f"terminal size: {name}", *request("POST", f"/v1/sandboxes/{sid}/jobs", {"cmd": "true", "tty": tty}), 400, "invalid_request")

    for i in range(20):
        finish_job(sid, start_job(sid, "echo hi", id=f"many-{i}", tty={})["id"])
    left = "for p in $(ps ax -o pid=,comm= | awk '/spawn/ {print $1}'); do ls -l /proc/$p/fd; done | grep -c -e ptmx -e /dev/pts || true"
    report["open_terminals"] = run(sid, left, user="root")["stdout"].strip()
    check("finished jobs hold no terminal", report["open_terminals"] == "0", report["open_terminals"])

    time.sleep(2)
    status, page = request("GET", f"/v1/sandboxes/{sid}/events?type=job.*&limit=1000")
    events = [e for e in page["events"] if e["attrs"]["job"] == "stopped"]
    kinds = [e["type"] for e in events]
    check("events for a terminal job", sorted(kinds) == ["job.attached", "job.detached", "job.finished", "job.started"], kinds)
    ended = next(e["attrs"] for e in events if e["type"] == "job.detached")
    check("a detach has its reason", ended["reason"] == "job finished" and ended["view"] is False and ended["duration_ms"] > 0, ended)
    request("DELETE", f"/v1/sandboxes/{sid}")

    kept = persistent_sandbox()
    start_job(kept, "i=0; while [ $i -lt 150 ]; do i=$((i+1)); echo $i; sleep 0.2; done", id="long", tty={})
    t = attach(kept, "long")
    t.until("5\r")
    t.ws.sock.close()
    report["terminal_kept_id"] = kept

def terminal_job_restart_checks(sid):
    t = attach(sid, "long", offset=0)
    check("a terminal job survives a server restart", t.finish(60)["exit_code"] == 0 and t.output == b"".join(b"%d\r\n" % i for i in range(1, 151)), t.output[-50:])
    request("DELETE", f"/v1/sandboxes/{sid}")

def tenant_checks():
    def as_key(key):
        def call(method, path, body=None):
            return request(method, path, body, key=key)
        call.key = key
        return call

    def make(call, body=None, name="create"):
        status, got = call("POST", "/v1/sandboxes", body or {})
        check(name, status == 201 and got["state"] == "running", (status, got))
        return got

    def sh(call, sid, cmd):
        status, got = call("POST", f"/v1/sandboxes/{sid}/exec", {"cmd": cmd})
        check(f"exec {cmd[:40]!r}", status == 200, (status, got))
        return got

    org = as_key(KEY)
    suffix = str(int(time.time()))[-6:]
    acme_id, beta_id = f"acme-{suffix}", f"beta-{suffix}"

    status, got = org("GET", "/v1/tenants")
    default = next((t for t in got["tenants"] if t["id"] == "default"), None) if status == 200 else None
    check("default tenant exists", default is not None, (status, got))

    status, acme = org("POST", "/v1/tenants", {
        "id": acme_id,
        "name": "Acme",
        "quotas": {"running_sandboxes": 1, "max_session_s": 120, "max_paused_retention_s": 3600},
        "egress": {"mode": "allowlist", "allow": ["example.com"]},
    })
    check(
        "create tenant",
        status == 201 and acme["quotas"]["running_sandboxes"] == 1 and acme["quotas"]["running_vcpus"] == 40,
        (status, acme),
    )
    expect_error("duplicate tenant", *org("POST", "/v1/tenants", {"id": acme_id}), 409, "conflict")
    expect_error("bad tenant id", *org("POST", "/v1/tenants", {"id": "Acme!"}), 400, "invalid_request")
    expect_error("unknown tenant", *org("GET", "/v1/tenants/nope-nope"), 404, "not_found")
    status, beta = org("POST", "/v1/tenants", {"id": beta_id})
    check("create second tenant", status == 201, (status, beta))
    status, got = org("PATCH", f"/v1/tenants/{beta_id}", {"name": "Beta", "quotas": {"running_vcpus": None}})
    check("update tenant", status == 200 and got["name"] == "Beta" and got["quotas"]["running_vcpus"] is None, (status, got))

    status, key = org("POST", "/v1/keys", {"tenant": acme_id, "name": "acme-ci"})
    check("create tenant key", status == 201 and key["key"].startswith("sbx_tn_") and key["tenant"] == acme_id, (status, key))
    acme_key_id = key["id"]
    acme = as_key(key["key"])
    status, key = org("POST", "/v1/keys", {"tenant": acme_id, "scopes": ["sandboxes:read"]})
    check("create read-only key", status == 201 and key["scopes"] == ["sandboxes:read"], (status, key))
    reader = as_key(key["key"])
    status, key = org("POST", "/v1/keys", {"tenant": beta_id})
    beta = as_key(key["key"])
    status, key = org("POST", "/v1/keys", {})
    check("create org key", status == 201 and key["key"].startswith("sbx_org_") and key["tenant"] is None, (status, key))
    spare = as_key(key["key"])
    expect_error(
        "tenant keys cannot admin",
        *org("POST", "/v1/keys", {"tenant": acme_id, "scopes": ["tenants:admin"]}),
        400,
        "invalid_request",
    )
    expect_error("key for unknown tenant", *org("POST", "/v1/keys", {"tenant": "nope-nope"}), 400, "invalid_request")
    status, got = org("GET", "/v1/keys")
    check("list keys hides secrets", status == 200 and all("key" not in k for k in got["keys"]), (status, got))

    expect_error("tenant key cannot list tenants", *acme("GET", "/v1/tenants"), 403, "forbidden")
    expect_error("tenant key cannot make keys", *acme("POST", "/v1/keys", {}), 403, "forbidden")
    expect_error("read-only key cannot create", *reader("POST", "/v1/sandboxes", {}), 403, "forbidden")

    a = make(acme, name="tenant creates a sandbox")
    check("sandbox has its tenant", a["tenant"] == acme_id, a)
    lifetime = (
        datetime.datetime.fromisoformat(a["expires_at"].replace("Z", "+00:00"))
        - datetime.datetime.fromisoformat(a["created_at"].replace("Z", "+00:00"))
    ).total_seconds()
    check("default timeout fits max_session_s", 115 <= lifetime <= 120, a)
    expect_error("timeout over max_session_s", *acme("POST", "/v1/sandboxes", {"timeout_s": 121}), 400, "invalid_request")
    expect_error("running_sandboxes quota", *acme("POST", "/v1/sandboxes", {}), 429, "quota_exceeded")
    status, got = org("GET", f"/v1/tenants/{acme_id}")
    check("tenant shows usage", status == 200 and got["usage"]["running_sandboxes"] == 1, (status, got))
    status, got = reader("GET", f"/v1/sandboxes/{a['id']}")
    check("read-only key reads its tenant's sandbox", status == 200, (status, got))
    expect_error("read-only key cannot exec", *reader("POST", f"/v1/sandboxes/{a['id']}/exec", {"cmd": "true"}), 403, "forbidden")
    expect_error("read-only key cannot start a job", *reader("POST", f"/v1/sandboxes/{a['id']}/jobs", {"cmd": "true"}), 403, "forbidden")

    d = make(org, name="org key creates in default")
    check("org sandbox defaults to default tenant", d["tenant"] == "default", d)
    for name, method, path, body in [
        ("get", "GET", "", None),
        ("exec", "POST", "/exec", {"cmd": "true"}),
        ("files", "GET", "/files?path=/etc/hostname", None),
        ("start a job", "POST", "/jobs", {"cmd": "true"}),
        ("jobs", "GET", "/jobs", None),
        ("job output", "GET", "/jobs/x/output", None),
        ("pause", "POST", ":pause", None),
        ("delete", "DELETE", "", None),
    ]:
        expect_error(f"other tenant's sandbox: {name}", *acme(method, f"/v1/sandboxes/{d['id']}{path}", body), 404, "not_found")
    expect_error("other tenant's sandbox: pty", *beta("GET", f"/v1/sandboxes/{a['id']}/pty"), 404, "not_found")
    encoded = d["id"].replace("_", "%5F", 1)
    expect_error("encoded id cannot reach another tenant", *acme("GET", f"/v1/sandboxes/{encoded}"), 404, "not_found")
    expect_error("encoded verb cannot reach another tenant", *acme("POST", f"/v1/sandboxes/{d['id']}%3Apause"), 404, "not_found")
    expect_error("tenant key names another tenant", *acme("POST", "/v1/sandboxes", {"tenant": "default"}), 404, "not_found")
    status, got = acme("GET", "/v1/sandboxes")
    check("tenant lists only its own", status == 200 and [s["id"] for s in got["sandboxes"]] == [a["id"]], (status, got))
    status, got = org("GET", f"/v1/sandboxes?tenant={acme_id}")
    check("org lists one tenant", status == 200 and [s["id"] for s in got["sandboxes"]] == [a["id"]], (status, got))
    status, got = org("GET", "/v1/sandboxes")
    ids_all = {s["id"] for s in got["sandboxes"]}
    check("org lists every tenant", status == 200 and {a["id"], d["id"]} <= ids_all, (status, got))
    status, got = org("GET", f"/v1/sandboxes/{a['id']}")
    check("org sees tenant sandboxes", status == 200 and got["tenant"] == acme_id, (status, got))

    keyed = lambda key, body: request("POST", "/v1/sandboxes", body, key=key, headers={"Idempotency-Key": f"shared-{suffix}"})
    expect_error("keyed create over quota", *keyed(acme.key, {}), 429, "quota_exceeded")
    status, in_beta = keyed(beta.key, {})
    check("same key in another tenant", status == 201 and in_beta["tenant"] == beta_id, (status, in_beta))
    status, got = keyed(KEY, {"tenant": beta_id})
    check("org key repeats a tenant's create", status == 200 and got["id"] == in_beta["id"], (status, got))
    status, got = keyed(KEY, {})
    check("same key in the default tenant", status == 201 and got["tenant"] == "default", (status, got))
    org("DELETE", f"/v1/sandboxes/{got['id']}")
    beta("DELETE", f"/v1/sandboxes/{in_beta['id']}")

    status, pub = acme("POST", f"/v1/sandboxes/{a['id']}/ports", {"port": 3000, "access": "private"})
    check("publish a private port", status == 200, (status, pub))
    status, _, got = preview_request(pub["url"], headers={"Authorization": "Bearer " + beta.key})
    check("other tenant's key cannot open a private preview", status == 404, (status, got))
    status, _, got = preview_request(pub["url"], headers={"Authorization": "Bearer " + acme.key})
    check("own key passes the preview check", status not in (401, 403, 404), (status, got))

    out = sh(acme, a["id"], "curl -s -o /dev/null -w '%{http_code}' -m 15 https://example.com/")
    check("tenant allowlist allows", out["stdout"] == "200", out)
    out = sh(acme, a["id"], "curl -s -o /dev/null -w '%{http_code}' -m 15 https://github.com/ || true")
    check("tenant allowlist blocks", out["stdout"] != "200", out)

    status, got = acme("POST", f"/v1/sandboxes/{a['id']}:pause")
    check("tenant pauses", status == 200 and got["state"] == "paused", (status, got))
    b = make(acme, name="paused sandboxes free the quota")
    expect_error("resume over quota", *acme("POST", f"/v1/sandboxes/{a['id']}:resume"), 429, "quota_exceeded")
    expect_error("exec wakes over quota", *acme("POST", f"/v1/sandboxes/{a['id']}/exec", {"cmd": "true"}), 429, "quota_exceeded")
    status, _ = acme("DELETE", f"/v1/sandboxes/{b['id']}")
    check("tenant deletes", status == 204, status)
    status, got = acme("POST", f"/v1/sandboxes/{a['id']}:resume")
    check("resume within quota", status == 200 and got["state"] == "running", (status, got))

    secret = lambda name, value: {"name": name, "type": "http_header", "value": value, "allowed_hosts": ["example.com"]}
    status, got = org("POST", "/v1/secrets", secret(f"smoke-org-{suffix}", "org-value"))
    check("org-wide secret", status == 201 and got["tenant"] is None, (status, got))
    status, got = acme("POST", "/v1/secrets", secret(f"smoke-org-{suffix}", "acme-value"))
    check("tenant shadows an org-wide secret", status == 201 and got["tenant"] == acme_id and got["name"] == f"smoke-org-{suffix}", (status, got))
    status, got = org("POST", "/v1/secrets", secret(f"smoke-shared-{suffix}", "shared"))
    expect_error("org-wide secret is read-only", *acme("PATCH", f"/v1/secrets/smoke-shared-{suffix}", {"value": "x"}), 403, "forbidden")
    expect_error("tenant cannot delete org-wide", *acme("DELETE", f"/v1/secrets/smoke-shared-{suffix}"), 403, "forbidden")
    status, got = acme("GET", "/v1/secrets")
    names = sorted(
        ((s["name"], s["tenant"]) for s in got["secrets"] if suffix in s["name"]),
        key=lambda item: (item[0], item[1] or ""),
    )
    check(
        "tenant lists own and org-wide",
        names == [(f"smoke-org-{suffix}", None), (f"smoke-org-{suffix}", acme_id), (f"smoke-shared-{suffix}", None)],
        names,
    )
    status, got = beta("GET", "/v1/secrets")
    check("other tenant sees only org-wide", all(s["tenant"] is None for s in got["secrets"]), got)
    expect_error("other tenant cannot reach a private secret", *beta("GET", f"/v1/secrets/smoke-org-{suffix}?tenant={acme_id}"), 404, "not_found")
    status, got = org("GET", f"/v1/secrets/smoke-org-{suffix}?tenant={acme_id}")
    check("org reads in a tenant's namespace", status == 200 and got["tenant"] == acme_id, (status, got))

    status, got = acme("GET", "/v1/templates/base")
    check("tenant reads base", status == 200 and got["tenant"] is None, (status, got))
    expect_error("tenant cannot delete base", *acme("DELETE", "/v1/templates/base"), 400, "invalid_request")
    status, _ = acme("DELETE", f"/v1/sandboxes/{a['id']}")
    tpl = f"smoke-tn-{suffix}"
    status, got = acme("POST", "/v1/templates", {"name": tpl, "setup": ["echo acme > /etc/acme"]})
    check("tenant creates a template", status == 202 and got["template"]["tenant"] == acme_id, (status, got))
    build_id = got["build"]["id"]
    deadline = time.monotonic() + 600
    while True:
        status, build = acme("GET", f"/v1/templates/{tpl}/builds/{build_id}")
        check("tenant reads its build", status == 200 and build["template"] == tpl, (status, build))
        if build["state"] not in ("queued", "building"):
            break
        check("tenant build finishes in time", time.monotonic() < deadline, build)
        time.sleep(2)
    check("tenant build is ready", build["state"] == "ready", build)
    expect_error("org-wide lookup misses a tenant's template", *org("GET", f"/v1/templates/{tpl}"), 404, "not_found")
    status, got = org("GET", "/v1/templates")
    check("org lists every template", any(t["name"] == tpl and t["tenant"] == acme_id for t in got["templates"]), got)
    expect_error("other tenant cannot use it", *beta("POST", "/v1/sandboxes", {"template": tpl}), 400, "invalid_request")
    t = make(acme, {"template": tpl, "secrets": [f"smoke-org-{suffix}"]}, name="create from own template")
    out = sh(acme, t["id"], "cat /etc/acme")
    check("own template content", out["stdout"] == "acme\n", out)
    out = sh(acme, t["id"], "curl -s -m 15 -H 'X-Probe: 1' https://example.com/ -o /dev/null -w '%{http_code}'")
    check("tenant secret attaches", out["stdout"] == "200", out)

    expect_error("delete default", *org("DELETE", "/v1/tenants/default"), 400, "invalid_request")
    expect_error("delete busy tenant", *org("DELETE", f"/v1/tenants/{acme_id}"), 409, "conflict")
    acme("DELETE", f"/v1/sandboxes/{t['id']}")
    expect_error("delete tenant with templates", *org("DELETE", f"/v1/tenants/{acme_id}"), 409, "conflict")
    status, _ = acme("DELETE", f"/v1/templates/{tpl}")
    check("tenant deletes its template", status == 204, status)
    expect_error("delete tenant with secrets", *org("DELETE", f"/v1/tenants/{acme_id}"), 409, "conflict")
    status, _ = acme("DELETE", f"/v1/secrets/smoke-org-{suffix}")
    check("tenant deletes its secret", status == 204, status)
    status, got = org("GET", f"/v1/secrets/smoke-org-{suffix}")
    check("org-wide secret stays", status == 200 and got["tenant"] is None, (status, got))
    status, _ = org("DELETE", f"/v1/tenants/{acme_id}")
    check("delete empty tenant", status == 204, status)
    expect_error("deleted tenant's keys stop working", *acme("GET", "/v1/sandboxes"), 401, "unauthorized")
    status, got = org("GET", "/v1/keys")
    revoked = next(k for k in got["keys"] if k["id"] == acme_key_id)
    check("deleted tenant's keys are revoked", revoked["revoked_at"] is not None, revoked)

    status, got = spare("GET", "/v1/tenants")
    check("new org key works", status == 200, (status, got))
    status, _ = org("DELETE", f"/v1/keys/{key['id']}")
    check("revoke key", status == 204, status)
    expect_error("revoked key", *spare("GET", "/v1/tenants"), 401, "unauthorized")
    expect_error("revoke unknown key", *org("DELETE", "/v1/keys/key_nope"), 404, "not_found")

    org("DELETE", f"/v1/sandboxes/{d['id']}")
    for name in (f"smoke-org-{suffix}", f"smoke-shared-{suffix}"):
        org("DELETE", f"/v1/secrets/{name}")
    status, _ = org("DELETE", f"/v1/tenants/{beta_id}")
    check("delete second tenant", status == 204, status)

def event_checks():
    suffix = str(int(time.time()))[-6:]

    def step(name):
        return {"X-Spawnbox-Step": name}

    def events(path, want=None, limit_s=15):
        """GETs `path` until `want(events)` holds, for events written in
        the background."""
        deadline = time.monotonic() + limit_s
        while True:
            status, got = request("GET", path)
            check(f"GET {path}", status == 200, (status, got))
            if want is None or want(got["events"]) or time.monotonic() > deadline:
                return got
            time.sleep(0.3)

    def of(evs, kind, **attrs):
        return [
            e for e in evs
            if e["type"] == kind and all(e["attrs"].get(k) == v for k, v in attrs.items())
        ]

    secret = f"ev-tok-{suffix}"
    status, got = request("POST", "/v1/secrets", {
        "name": secret, "type": "http_header", "value": f"s3cret-{suffix}",
        "allowed_hosts": ["postman-echo.com"], "inject_missing": True,
    })
    check("create secret", status == 201, (status, got))

    status, sb = request("POST", "/v1/sandboxes", {
        "secrets": [secret],
        "egress": {"mode": "allowlist", "allow": ["example.com", "postman-echo.com"]},
    }, headers=step("step-create"))
    check("create with a step", status == 201, (status, sb))
    sid = sb["id"]
    base = f"/v1/sandboxes/{sid}/events"

    status, got = request("POST", f"/v1/sandboxes/{sid}/exec", {"cmd": "true"}, headers=step("bad step"))
    expect_error("step with a space", status, got, 400, "invalid_request")

    net_cmd = (
        "curl -s -o /dev/null -w '%{http_code}\\n' https://example.com; "
        "curl -s -m 5 -o /dev/null --resolve github.com:443:1.1.1.1 https://github.com || echo blocked; "
        "curl -s https://postman-echo.com/headers >/dev/null; sleep 1"
    )
    status, got = request("POST", f"/v1/sandboxes/{sid}/exec", {"cmd": net_cmd}, headers=step("step-net"))
    check("network exec", status == 200 and "200" in got["stdout"] and "blocked" in got["stdout"], (status, got))

    status, out = request(
        "POST", f"/v1/sandboxes/{sid}/exec",
        {"cmd": "echo hello-out; echo err-out >&2; exit 3"},
        headers={**step("step-out"), "traceparent": "00-0af7651916cd43dd8448eb211c80319c-b7ad6b7169203331-01"},
    )
    check("exec result has an exec_id", status == 200 and out["exec_id"].startswith("ex_"), (status, out))

    payload = b"abc"
    status, got = request("PUT", f"/v1/sandboxes/{sid}/files?path=ev.txt", payload, headers=step("step-file"))
    check("write file", status == 200, (status, got))

    got = events(base + "?limit=1000", lambda evs: of(evs, "exec.finished", exec_id=out["exec_id"])
                 and of(evs, "file.written") and of(evs, "secret.injected"))
    evs = got["events"]
    ids = [int(e["id"]) for e in evs]
    check("ids increase", ids == sorted(ids), ids)
    created = of(evs, "sandbox.created")
    check("sandbox.created has the step and the key", created and created[0]["step_id"] == "step-create"
          and created[0]["actor"].startswith("key_") and created[0]["tenant"] == "default", created)
    started = of(evs, "exec.started", exec_id=out["exec_id"])
    check("exec.started", started and started[0]["step_id"] == "step-out", started)
    finished = of(evs, "exec.finished", exec_id=out["exec_id"])
    f = finished[0] if finished else {}
    check("exec.finished has exit and output tails", f.get("step_id") == "step-out"
          and f["attrs"]["exit_code"] == 3 and f["attrs"]["stdout_tail"] == "hello-out\n"
          and f["attrs"]["stderr_tail"] == "err-out\n" and f["attrs"]["stdout_bytes"] == 10, f)
    check("exec.finished has the trace", f.get("trace_id") == "0af7651916cd43dd8448eb211c80319c", f)
    conn = of(evs, "net.connection", host="example.com")
    check("net.connection is tagged with the step", conn and conn[0]["step_id"] == "step-net"
          and conn[0]["attrs"]["bytes_down"] > 0, conn)
    blocked = of(evs, "net.blocked", host="github.com")
    check("net.blocked", blocked and blocked[0]["step_id"] == "step-net", blocked)
    injected = of(evs, "secret.injected", name=secret)
    tapped = of(evs, "net.connection", host="postman-echo.com", verdict="intercept")
    check("intercepted connections count bytes", tapped and tapped[0]["attrs"]["bytes_down"] > 0, tapped)
    check("secret.injected", injected and injected[0]["step_id"] == "step-net"
          and injected[0]["attrs"]["host"] == "postman-echo.com" and injected[0]["attrs"]["status"] == 200, injected)
    check("no secret value in events", f"s3cret-{suffix}" not in json.dumps(evs), "value leaked")
    written = of(evs, "file.written", path="/workspace/ev.txt")
    check("file.written has the hash", written and written[0]["attrs"]["sha256"] == hashlib.sha256(payload).hexdigest()
          and written[0]["step_id"] == "step-file", written)

    got = events(base + "?step_id=step-out")
    check("filter by step", got["events"] and all(e["step_id"] == "step-out" for e in got["events"]), got)
    got = events(base + "?type=exec.*,file.written")
    kinds = {e["type"] for e in got["events"]}
    check("filter by type group", kinds == {"exec.started", "exec.finished", "file.written"}, kinds)
    first = events(base + "?limit=2")
    check("paging has more", len(first["events"]) == 2 and first["has_more"], first)
    second = events(base + f"?limit=2&cursor={first['next_cursor']}")
    check("next page continues", int(second["events"][0]["id"]) > int(first["events"][-1]["id"]), second)
    got = events(f"/v1/events?sandbox={sid}&type=sandbox.*")
    check("global feed filters by sandbox", got["events"] and all(e["sandbox"] == sid for e in got["events"]), got)
    got = events(f"/v1/events?type=secret.created")
    check("admin events", of(got["events"], "secret.created", name=secret), got)
    future = (datetime.datetime.now(datetime.timezone.utc) + datetime.timedelta(hours=1)).isoformat()
    got = events(base + "?since=" + urllib.parse.quote(future))
    check("since filter", got["events"] == [], got)
    expect_error("bad since", *request("GET", base + "?since=yesterday"), 400, "invalid_request")
    expect_error("bad type", *request("GET", base + "?type=Exec!"), 400, "invalid_request")

    conn = http.client.HTTPConnection(URL.hostname, URL.port, timeout=30)
    conn.request("GET", f"{base}?follow=true&type=exec.finished",
                 headers={"Authorization": "Bearer " + KEY, "Accept": "text/event-stream"})
    resp = conn.getresponse()
    check("follow returns sse", resp.status == 200
          and resp.getheader("Content-Type", "").startswith("text/event-stream"), resp.status)
    live = run(sid, "echo live")
    seen = None
    deadline = time.monotonic() + 20
    while seen is None and time.monotonic() < deadline:
        line = resp.fp.readline().decode().rstrip("\r\n")
        if line.startswith("data:"):
            seen = json.loads(line[5:])
    conn.close()
    check("follow gets the live event", seen and seen["attrs"]["exec_id"] == live["exec_id"], seen)

    tenant = f"evt-{suffix}"
    status, got = request("POST", "/v1/tenants", {"id": tenant})
    check("create tenant", status == 201, (status, got))
    status, tk = request("POST", "/v1/keys", {"tenant": tenant})
    check("tenant key", status == 201, (status, tk))
    status, rk = request("POST", "/v1/keys", {"tenant": tenant, "scopes": ["sandboxes:read"]})
    check("read-only key", status == 201, (status, rk))
    status, got = request("GET", "/v1/events", key=tk["key"])
    check("tenant sees only its events", status == 200 and got["events"]
          and all(e["tenant"] == tenant for e in got["events"]), (status, got))
    expect_error("tenant cannot read other sandbox events", *request("GET", base, key=tk["key"]), 404, "not_found")
    expect_error("tenant cannot ask for another tenant",
                 *request("GET", "/v1/events?tenant=default", key=tk["key"]), 404, "not_found")
    expect_error("events need audit:read", *request("GET", "/v1/events", key=rk["key"]), 403, "forbidden")

    otlp_log = os.environ.get("SPAWNBOX_OTLP_LOG")
    if otlp_log:
        deadline, data = time.monotonic() + 20, b""
        while time.monotonic() < deadline:
            data = open(otlp_log, "rb").read() if os.path.exists(otlp_log) else b""
            if out["exec_id"].encode() in data:
                break
            time.sleep(0.5)
        check("events reach the OTLP collector", out["exec_id"].encode() in data
              and b"exec.finished" in data and b"step-out" in data, len(data))

    status, _ = request("DELETE", f"/v1/sandboxes/{sid}", headers=step("step-delete"))
    check("delete sandbox", status == 204, status)
    got = events(base + "?type=sandbox.killed", lambda evs: evs)
    check("sandbox.killed", got["events"] and got["events"][0]["step_id"] == "step-delete", got)
    got = events(base + "?type=exec.*", lambda evs: evs)
    check("deleted sandbox events stay readable", got["events"], got)
    request("DELETE", f"/v1/secrets/{secret}")
    request("DELETE", f"/v1/keys/{tk['id']}")
    request("DELETE", f"/v1/keys/{rk['id']}")
    status, _ = request("DELETE", f"/v1/tenants/{tenant}")
    check("delete tenant", status == 204, status)

def usage_checks():
    suffix = str(int(time.time()))[-6:]
    tenant = f"meter-{suffix}"
    status, got = request("POST", "/v1/tenants", {"id": tenant})
    check("create tenant", status == 201 and got["quotas"]["monthly_egress_bytes"] is None
          and got["quotas"]["snapshot_storage_gib"] is None, (status, got))
    status, tk = request("POST", "/v1/keys", {"tenant": tenant})
    check("tenant key", status == 201, (status, tk))
    status, rk = request("POST", "/v1/keys", {"tenant": tenant, "scopes": ["sandboxes:read"]})
    check("read-only key", status == 201, (status, rk))
    key = tk["key"]

    def usage(query="", as_key=key):
        status, got = request("GET", "/v1/usage" + query, key=as_key)
        check(f"GET /v1/usage{query}", status == 200, (status, got))
        return got

    def quotas(**fields):
        status, got = request("PATCH", f"/v1/tenants/{tenant}", {"quotas": fields})
        check(f"set quotas {fields}", status == 200, (status, got))

    expect_error("usage needs usage:read", *request("GET", "/v1/usage", key=rk["key"]), 403, "forbidden")
    expect_error("tenant key names another tenant",
                 *request("GET", "/v1/usage?tenant=default", key=key), 404, "not_found")
    expect_error("bad group_by", *request("GET", "/v1/usage?group_by=hour", key=key), 400, "invalid_request")
    expect_error("bad from", *request("GET", "/v1/usage?from=yesterday", key=key), 400, "invalid_request")
    expect_error("range too long",
                 *request("GET", "/v1/usage?from=2026-01-01T00:00:00Z&to=2026-06-01T00:00:00Z", key=key),
                 400, "invalid_request")
    empty = usage()
    check("no usage yet", empty["usage"] == [] and empty["total"]["vcpu_s"] == 0 and empty["tenant"] == tenant, empty)

    status, sb = request("POST", "/v1/sandboxes", {}, key=key)
    check("create", status == 201, (status, sb))
    created = time.monotonic()
    sid = sb["id"]
    status, info = request("GET", f"/v1/tenants/{tenant}")
    vcpus, gib = info["usage"]["running_vcpus"], info["usage"]["running_memory_mib"] / 1024
    out = run_as(key, sid, "head -c 1048576 /dev/urandom > ~/written && "
                 "curl -sS -o /dev/null -w '%{http_code}' https://example.com")
    check("download", out["stdout"] == "200", out)
    deadline = time.monotonic() + 15
    time.sleep(3)
    got = usage()
    while got["total"]["disk_gib_h"] == 0 and time.monotonic() < deadline:
        time.sleep(1)
        got = usage()
    elapsed = time.monotonic() - created
    total = got["total"]
    check("vcpu seconds match the reserved size", abs(total["vcpu_s"] - vcpus * elapsed) <= vcpus * 1.5,
          (total, vcpus, elapsed))
    check("memory GiB-seconds match", abs(total["mem_gib_s"] - gib * elapsed) <= gib * 1.5, (total, gib, elapsed))
    check("disk is counted", total["disk_gib_h"] > 0, total)
    check("egress is counted", total["egress_bytes"] > 1000, total)
    check("rows are per tenant and hour", got["usage"] and all(
        r["tenant"] == tenant and "sandbox" not in r and r["hour"].endswith(":00:00.000Z") for r in got["usage"]), got)
    by = usage("?group_by=sandbox")
    check("group_by=sandbox", by["usage"] and all(r["sandbox"] == sid for r in by["usage"]), by)

    status, _ = request("POST", f"/v1/sandboxes/{sid}:pause", key=key)
    check("pause", status == 200, status)
    before = usage()["total"]
    time.sleep(3)
    after = usage()["total"]
    check("paused sandboxes use no vCPU or memory",
          after["vcpu_s"] == before["vcpu_s"] and after["mem_gib_s"] == before["mem_gib_s"], (before, after))
    check("paused sandboxes store a snapshot", after["disk_gib_h"] > before["disk_gib_h"], (before, after))
    status, info = request("GET", f"/v1/tenants/{tenant}")
    stored = info["usage"]["snapshot_storage_bytes"]
    check("tenant shows snapshot storage", stored > 0 and info["usage"]["monthly_egress_bytes"] > 1000, info)
    check("snapshot storage has no shared build files", stored < (gib + 0.25) * 2**30, (stored, gib))
    report["snapshot_storage_bytes"] = stored

    expect_error("a wake limit of 0",
                 *request("PATCH", f"/v1/tenants/{tenant}", {"quotas": {"concurrent_wakes": 0}}), 400, "invalid_request")
    quotas(concurrent_wakes=3)
    status, info = request("GET", f"/v1/tenants/{tenant}")
    check("tenant shows its wake limit", info["quotas"]["concurrent_wakes"] == 3, info)
    quotas(concurrent_wakes=None)

    quotas(snapshot_storage_gib=0)
    status, got = request("POST", f"/v1/sandboxes/{sid}:resume", key=key)
    check("resume", status == 200 and got["state"] == "running", (status, got))
    expect_error("pause over snapshot quota", *request("POST", f"/v1/sandboxes/{sid}:pause", key=key),
                 429, "quota_exceeded")
    quotas(snapshot_storage_gib=None)

    quotas(monthly_egress_bytes=1)
    out = run_as(key, sid, "curl -sS -m 10 -o /dev/null -w '%{http_code}' https://example.com")
    check("egress over quota is refused", out["exit_code"] != 0, out)
    def quota_blocked(evs):
        return any(e["attrs"].get("reason") == "egress quota" for e in evs)

    deadline = time.monotonic() + 15
    while True:
        status, got = request("GET", f"/v1/sandboxes/{sid}/events?type=net.blocked", key=key)
        if status != 200 or quota_blocked(got["events"]) or time.monotonic() > deadline:
            break
        time.sleep(0.3)
    check("net.blocked for egress quota", status == 200 and quota_blocked(got["events"]), (status, got))
    expect_error("create over egress quota", *request("POST", "/v1/sandboxes", {}, key=key), 429, "quota_exceeded")
    quotas(monthly_egress_bytes=None)
    out = run_as(key, sid, "curl -sS -m 10 -o /dev/null -w '%{http_code}' https://example.com")
    check("egress works again", out["stdout"] == "200", out)

    status, _ = request("DELETE", f"/v1/sandboxes/{sid}", key=key)
    check("delete sandbox", status == 204, status)
    request("DELETE", f"/v1/keys/{tk['id']}")
    request("DELETE", f"/v1/keys/{rk['id']}")
    status, _ = request("DELETE", f"/v1/tenants/{tenant}")
    check("delete tenant", status == 204, status)
    got = usage(f"?tenant={tenant}&group_by=sandbox", as_key=KEY)
    check("a deleted tenant's usage stays readable", got["usage"] and got["usage"][0]["sandbox"] == sid, got)
    got = usage("", as_key=KEY)
    check("org keys see every tenant", any(r["tenant"] == tenant for r in got["usage"]) and got["tenant"] is None, got)

def volume_checks():
    expect_error("volume without name", *request("POST", "/v1/volumes", {}), 400, "invalid_request")
    expect_error(
        "bad volume name", *request("POST", "/v1/volumes", {"name": "Bad_Name"}), 400, "invalid_request"
    )
    expect_error(
        "volume too small",
        *request("POST", "/v1/volumes", {"name": "tiny", "size_gib": 0}),
        400,
        "invalid_request",
    )
    status, vol = request("POST", "/v1/volumes", {"name": "smoke-data", "size_gib": 1})
    check("create volume", status == 201 and vol["size_gib"] == 1 and vol["backend"] is None, (status, vol))
    expect_error(
        "duplicate volume", *request("POST", "/v1/volumes", {"name": "smoke-data"}), 409, "conflict"
    )
    status, vol2 = request("POST", "/v1/volumes", {"name": "smoke-other", "size_gib": 2})
    check("create second volume", status == 201, (status, vol2))
    status, listed = request("GET", "/v1/volumes")
    names = {v["name"] for v in listed["volumes"]}
    check("list volumes", status == 200 and {"smoke-data", "smoke-other"} <= names, listed)

    for name, mounts in [
        ("mount on /proc", [{"volume": "smoke-data", "path": "/proc/x"}]),
        ("relative mount path", [{"volume": "smoke-data", "path": "data"}]),
        ("root mount path", [{"volume": "smoke-data", "path": "/"}]),
        (
            "overlapping mount paths",
            [{"volume": "smoke-data", "path": "/a"}, {"volume": "smoke-other", "path": "/a/b"}],
        ),
        (
            "same volume twice",
            [{"volume": "smoke-data", "path": "/a"}, {"volume": "smoke-data", "path": "/b"}],
        ),
    ]:
        expect_error(name, *request("POST", "/v1/sandboxes", {"volumes": mounts}), 400, "invalid_request")
    expect_error(
        "unknown volume",
        *request("POST", "/v1/sandboxes", {"volumes": [{"volume": "nope", "path": "/data"}]}),
        404,
        "not_found",
    )

    status, got = request("GET", "/v1/templates/smoke-jq")
    template = "smoke-jq" if status == 200 else None
    with_template = {"template": template} if template else {}

    a = create({"volumes": [{"volume": "smoke-data", "path": "/data"}]})
    check("view lists volumes", a["volumes"] == [{"volume": "smoke-data", "path": "/data", "read_only": False}], a)
    out = run(a["id"], "echo hello > /data/note && cat /data/note && stat -c %U /data && df -B1G --output=size /data | tail -1")
    check("volume is writable by the user", out["stdout"].split() == ["hello", "user", "1"], out)
    status, got = request("GET", "/v1/volumes/smoke-data")
    check(
        "volume shows its mount",
        status == 200 and got["mounts"] == [{"sandbox": a["id"], "read_only": False}] and got["backend"],
        got,
    )
    expect_error(
        "second writer is refused",
        *request("POST", "/v1/sandboxes", {"volumes": [{"volume": "smoke-data", "path": "/data"}]}),
        409,
        "conflict",
    )
    expect_error(
        "reader beside a writer is refused",
        *request("POST", "/v1/sandboxes", {"volumes": [{"volume": "smoke-data", "path": "/data", "read_only": True}]}),
        409,
        "conflict",
    )
    expect_error("delete volume in use", *request("DELETE", "/v1/volumes/smoke-data"), 409, "conflict")
    status, _ = request("DELETE", f"/v1/sandboxes/{a['id']}")
    check("delete writer", status == 204, status)

    ro = {"volumes": [{"volume": "smoke-data", "path": "/data", "read_only": True}]}
    b = create(ro)
    c = create(ro)
    for sid in (b["id"], c["id"]):
        out = run(sid, "cat /data/note")
        check("data outlives its sandbox", out["stdout"] == "hello\n", out)
    out = run(b["id"], "echo x > /data/new", user="root")
    check("read-only mount refuses writes", out["exit_code"] != 0, out)
    expect_error(
        "writer beside readers is refused",
        *request("POST", "/v1/sandboxes", {"volumes": [{"volume": "smoke-data", "path": "/data"}]}),
        409,
        "conflict",
    )
    for sid in (b["id"], c["id"]):
        request("DELETE", f"/v1/sandboxes/{sid}")

    d = create(
        {
            **with_template,
            "timeout_s": 900,
            "volumes": [
                {"volume": "smoke-data", "path": "/data"},
                {"volume": "smoke-other", "path": "/home/user/other"},
            ],
        }
    )
    if template:
        out = run(d["id"], "jq -n 7")
        check("template layer works beside volumes", out["stdout"] == "7\n", out)
    out = run(
        d["id"],
        "cat /data/note && echo two > /home/user/other/f && df -B1G --output=size /home/user/other | tail -1",
    )
    check("two volumes mount apart", out["stdout"].split() == ["hello", "2"], out)
    run(d["id"], "echo before-pause >> /data/note")
    pause(d["id"], "pause sandbox with volumes")
    out = run(d["id"], "cat /data/note /home/user/other/f")
    check("volumes survive pause and resume", out["stdout"] == "hello\nbefore-pause\ntwo\n", out)
    run(d["id"], "echo after-resume >> /data/note")
    pause(d["id"], "pause again")
    status, _ = request("DELETE", f"/v1/sandboxes/{d['id']}")
    check("delete paused sandbox", status == 204, status)

    e = create({"volumes": [{"volume": "smoke-data", "path": "/data", "read_only": True}]})
    out = run(e["id"], "cat /data/note")
    check(
        "writes before a paused delete are kept",
        out["stdout"] == "hello\nbefore-pause\nafter-resume\n",
        out,
    )
    request("DELETE", f"/v1/sandboxes/{e['id']}")

    for name in ("smoke-data", "smoke-other"):
        status, _ = request("DELETE", f"/v1/volumes/{name}")
        check(f"delete volume {name}", status == 204, status)
    expect_error("deleted volume is gone", *request("GET", "/v1/volumes/smoke-data"), 404, "not_found")

VOLUME_STOPPED = "the server stopped before this finished"

def get_volume(name):
    status, got = request("GET", f"/v1/volumes/{name}")
    check(f"get volume {name}", status == 200, (status, got))
    return got

def mounted(name, path="/data", read_only=False, **fields):
    return {"volumes": [{"volume": name, "path": path, "read_only": read_only}], **fields}

def with_volume(name, cmd, read_only=False):
    sid = create(mounted(name, read_only=read_only))["id"]
    out = run(sid, cmd, timeout_s=300)
    check(f"command on {name}", out["exit_code"] == 0, out)
    status, _ = request("DELETE", f"/v1/sandboxes/{sid}")
    check("delete the sandbox", status == 204, status)
    return out["stdout"].strip()

DIGEST = "cd /data && { find . -path ./lost+found -prune -o -printf '%p %y %m %u %s %l\\n' | grep -v '^. ' | sort; find . -type f -not -path './lost+found/*' | sort | xargs sha256sum; } | sha256sum"

def digest(name):
    return with_volume(name, DIGEST, read_only=True)

def start_backup(name):
    status, got = request("POST", f"/v1/volumes/{name}/backups")
    check(f"start a backup of {name}", status == 202 and got["state"] == "creating" and got["finished_at"] is None, (status, got))
    return got["id"]

def wait_for(what, probe, busy, limit_s=180):
    deadline = time.monotonic() + limit_s
    while (got := probe())["state"] == busy:
        check(f"{what} ends in time", time.monotonic() < deadline, got)
        time.sleep(0.1)
    return got

def backup_done(name, backup, state="ready"):
    def probe():
        status, got = request("GET", f"/v1/volumes/{name}/backups/{backup}")
        check("get backup", status == 200, (status, got))
        return got
    got = wait_for("backup", probe, "creating")
    check(f"backup is {state}", got["state"] == state and got["finished_at"], got)
    return got

def restore(name, backup):
    status, got = request("POST", f"/v1/volumes/{name}:restore", {"backup": backup})
    check(f"start a restore of {name}", status == 202 and got["state"] == "restoring" and got["backup"] == backup, (status, got))
    return got

def restore_new(name, backup, **fields):
    status, got = request("POST", "/v1/volumes", {"name": name, "from_backup": backup, **fields})
    check(f"start a restore to {name}", status == 201 and got["state"] == "restoring" and got["backup"] == backup, (status, got))
    return got

def restored(name, state="ready"):
    got = wait_for("restore", lambda: get_volume(name), "restoring")
    check(f"volume {name} is {state}", got["state"] == state, got)
    return got

def delete_volume(name):
    status, got = request("DELETE", f"/v1/volumes/{name}")
    check(f"delete volume {name}", status == 204, (status, got))

def backup_checks():
    def refused(name, method, path, body=None, status=409, code="conflict"):
        expect_error(name, *request(method, path, body), status, code)

    status, kept = request("POST", "/v1/volumes", {"name": "smoke-kept", "size_gib": 1})
    check("create the volume", status == 201 and kept["state"] == "ready" and kept["backup"] is None, (status, kept))
    backups = "/v1/volumes/smoke-kept/backups"
    refused("backup of a volume that was never mounted", "POST", backups)
    refused("backup of an unknown volume", "POST", "/v1/volumes/nope/backups", status=404, code="not_found")
    refused("get an unknown backup", "GET", f"{backups}/vbk_nope", status=404, code="not_found")
    refused("restore an unknown backup", "POST", "/v1/volumes/smoke-kept:restore", {"backup": "vbk_nope"}, 404, "not_found")
    refused("new volume from an unknown backup", "POST", "/v1/volumes", {"name": "x", "from_backup": "vbk_nope"}, 404, "not_found")
    refused("restore without a backup", "POST", "/v1/volumes/smoke-kept:restore", {}, 400, "invalid_request")
    status, got = request("GET", backups)
    check("no backups yet", status == 200 and got == {"backups": []}, (status, got))

    writer = create(mounted("smoke-kept", timeout_s=900))["id"]
    out = run(
        writer,
        "cd /data && head -c 600M /dev/urandom > big && mkdir -p a/b && echo one > a/b/note && ln -s a/b/note link"
        " && chmod 750 a && truncate -s 200M hole && echo end >> hole",
        timeout_s=300,
    )
    check("fill the volume", out["exit_code"] == 0, out)
    refused("backup under a running writer", "POST", backups)
    pause(writer, "pause the writer")
    refused("backup under a paused writer", "POST", backups)
    status, _ = request("DELETE", f"/v1/sandboxes/{writer}")
    check("delete the writer", status == 204, status)
    before = digest("smoke-kept")

    reader = create(mounted("smoke-kept", read_only=True))["id"]
    first = start_backup("smoke-kept")
    refused("second backup at once", "POST", backups)
    refused("writer during a backup", "POST", "/v1/sandboxes", mounted("smoke-kept"))
    refused("delete the volume during a backup", "DELETE", "/v1/volumes/smoke-kept")
    refused("restore an unfinished backup", "POST", "/v1/volumes", {"name": "x", "from_backup": first})
    status, got = request("GET", f"{backups}/{first}")
    check("the refusals came during the backup", status == 200 and got["state"] == "creating", (status, got))
    out = run(reader, "cat /data/a/b/note")
    check("a reader works during a backup", out["stdout"] == "one\n", out)
    second = create(mounted("smoke-kept", read_only=True))["id"]
    status, got = request("GET", f"{backups}/{first}")
    report["reader_started_during_backup"] = got["state"] == "creating"
    done = backup_done("smoke-kept", first)
    check("the backup says what it holds", done["volume"] == "smoke-kept" and done["volume_id"] == kept["id"]
          and done["size_gib"] == 1 and done["error"] is None and 600 << 20 < done["stored_bytes"] < 700 << 20, done)
    report["backup_s"] = round(stamp(done["finished_at"]) - stamp(done["created_at"]), 2)
    refused("restore in place under readers", "POST", "/v1/volumes/smoke-kept:restore", {"backup": first})
    for sid in (reader, second):
        request("DELETE", f"/v1/sandboxes/{sid}")

    with_volume("smoke-kept", "echo two > /data/a/b/note; rm /data/link; echo new > /data/new; sync")
    refused("new volume with another size", "POST", "/v1/volumes", {"name": "x", "from_backup": first, "size_gib": 2}, 400, "invalid_request")
    started = time.monotonic()
    restore_new("smoke-copy", first)
    refused("mount during a restore", "POST", "/v1/sandboxes", mounted("smoke-copy", read_only=True))
    refused("delete the volume during a restore", "DELETE", "/v1/volumes/smoke-copy")
    refused("delete the backup during a restore", "DELETE", f"{backups}/{first}")
    refused("backup during a restore", "POST", "/v1/volumes/smoke-copy/backups")
    restored("smoke-copy")
    report["restore_s"] = round(time.monotonic() - started, 2)
    check("the copy has the files of the backup", digest("smoke-copy") == before)
    out = with_volume("smoke-copy", "echo mine >> /data/a/b/note; cat /data/a/b/note")
    check("the copy is writable", out == "one\nmine", out)
    out = with_volume("smoke-kept", "cat /data/a/b/note /data/new", read_only=True)
    check("the first volume did not change", out == "two\nnew", out)
    delete_volume("smoke-copy")

    status, _ = request("POST", "/v1/volumes", {"name": "smoke-large", "size_gib": 2})
    check("create a larger volume", status == 201, status)
    refused("restore into another size", "POST", "/v1/volumes/smoke-large:restore", {"backup": first}, 400, "invalid_request")
    delete_volume("smoke-large")

    got = restore("smoke-kept", first)
    check("an in-place restore keeps the volume", got["id"] == kept["id"], got)
    refused("mount during an in-place restore", "POST", "/v1/sandboxes", mounted("smoke-kept", read_only=True))
    restored("smoke-kept")
    check("the volume is back as it was", digest("smoke-kept") == before)

    names = [f"smoke-many-{i}" for i in range(4)]
    for name in names:
        restore_new(name, first)
    refused("a fifth restore at once", "POST", "/v1/volumes", {"name": "smoke-many-4", "from_backup": first}, 503, "too_many_requests")
    for name in names:
        restored(name)
        check(f"{name} is complete", digest(name) == before)
        delete_volume(name)

    stopped = start_backup("smoke-kept")
    status, _ = request("DELETE", f"{backups}/{stopped}")
    check("delete a backup while it is written", status == 204, status)
    refused("a deleted backup is gone", "GET", f"{backups}/{stopped}", status=404, code="not_found")
    with_volume("smoke-kept", "true")

    status, _ = request("POST", "/v1/volumes", {"name": "smoke-gone", "size_gib": 1})
    check("create a volume to lose", status == 201, status)
    with_volume("smoke-gone", "echo saved > /data/f")
    gone = start_backup("smoke-gone")
    small = backup_done("smoke-gone", gone)
    check("empty space is not stored", small["stored_bytes"] < 16 << 20, small)
    delete_volume("smoke-gone")
    status, got = request("GET", "/v1/volumes/smoke-gone/backups")
    check("a backup outlives its volume", status == 200 and [b["id"] for b in got["backups"]] == [gone], (status, got))

    status, got = request("POST", "/v1/tenants", {"id": "smoke-backups"})
    check("create another tenant", status == 201, (status, got))
    refused("another tenant restores the backup", "POST", "/v1/volumes",
            {"name": "x", "from_backup": gone, "tenant": "smoke-backups"}, 404, "not_found")
    refused("another tenant reads the backup", "GET", f"/v1/volumes/smoke-gone/backups/{gone}?tenant=smoke-backups", None, 404, "not_found")
    refused("another tenant deletes the backup", "DELETE", f"/v1/volumes/smoke-gone/backups/{gone}?tenant=smoke-backups", None, 404, "not_found")
    status, got = request("GET", "/v1/volumes/smoke-gone/backups?tenant=smoke-backups")
    check("another tenant does not see the backup", status == 200 and got == {"backups": []}, (status, got))
    status, _ = request("DELETE", "/v1/tenants/smoke-backups")
    check("delete the other tenant", status in (200, 202, 204), status)

    restore_new("smoke-gone", gone)
    restored("smoke-gone")
    check("a deleted volume comes back", with_volume("smoke-gone", "cat /data/f") == "saved")
    delete_volume("smoke-gone")
    status, _ = request("DELETE", f"/v1/volumes/smoke-gone/backups/{gone}")
    check("delete a backup", status == 204, status)

    for kind, want in (("volume.backed_up", 2), ("volume.restored", 7), ("volume.backup_deleted", 2)):
        status, got = request("GET", f"/v1/events?type={kind}&limit=100")
        check(f"{kind} events", status == 200 and len(got["events"]) == want, (status, got))

    with_volume("smoke-kept", "echo later > /data/later")
    report["kept_backup"] = first
    report["kept_before"] = before
    report["kept_now"] = digest("smoke-kept")

def backup_step(step, saved):
    with open(saved) as f:
        saved = json.load(f)
    first, before, now = saved["kept_backup"], saved["kept_before"], saved["kept_now"]
    backups = "/v1/volumes/smoke-kept/backups"

    if step == "start-backup":
        start_backup("smoke-kept")
    elif step == "cut-backup":
        status, got = request("GET", backups)
        cut = got["backups"][0]
        check("a crash fails the backup", cut["id"] != first and cut["state"] == "failed" and cut["error"] == VOLUME_STOPPED, got)
        expect_error("restore a failed backup", *request("POST", "/v1/volumes", {"name": "x", "from_backup": cut["id"]}), 409, "conflict")
        check("the volume is free and unchanged", digest("smoke-kept") == now)
        status, _ = request("DELETE", f"{backups}/{cut['id']}")
        check("delete the failed backup", status == 204, status)
    elif step == "start-new":
        restore_new("smoke-cut", first)
    elif step == "cut-new":
        got = restored("smoke-cut", "failed")
        check("a crash fails the restore", got["error"] == VOLUME_STOPPED, got)
        expect_error("mount a volume that was not restored", *request("POST", "/v1/sandboxes", mounted("smoke-cut")), 409, "conflict")
        restore("smoke-cut", first)
        got = restored("smoke-cut")
        check("a second restore works", got["error"] is None and digest("smoke-cut") == before, got)
        delete_volume("smoke-cut")
    elif step == "start-in-place":
        restore("smoke-kept", first)
    elif step == "cut-in-place":
        got = restored("smoke-kept")
        found = digest("smoke-kept")
        check("a cut restore leaves the old or the restored files", got["error"] == VOLUME_STOPPED and found in (before, now), (got, found))
        report["after_cut"] = "restored" if found == before else "old"
        restore("smoke-kept", first)
        got = restored("smoke-kept")
        check("the restore works again", got["error"] is None and digest("smoke-kept") == before, got)
        sid = persistent_sandbox(**mounted("smoke-kept"))
        run(sid, "echo later > /data/later; sync")
        report["cold_id"] = sid
    elif step == "cold":
        status, got = request("GET", "/v1/sandboxes?state=cold")
        sid = next(s["id"] for s in got["sandboxes"] if any(v["volume"] == "smoke-kept" for v in s["volumes"]))
        backup = start_backup("smoke-kept")
        expect_error("a cold writer can not wake during a backup", *request("POST", f"/v1/sandboxes/{sid}/exec", {"cmd": "true"}), 409, "conflict")
        check("it is still cold", get_sandbox(sid)["state"] == "cold")
        backup_done("smoke-kept", backup)
        out = run(sid, "cat /data/later")
        check("it wakes after the backup", out["stdout"] == "later\n", out)
        status, _ = request("DELETE", f"/v1/sandboxes/{sid}")
        check("delete the persistent sandbox", status == 204, status)
        status, _ = request("DELETE", f"{backups}/{backup}")
        check("delete the backup", status == 204, status)
    elif step == "damaged":
        was = digest("smoke-kept")
        restore("smoke-kept", first)
        got = restored("smoke-kept")
        check("a damaged backup does not touch the volume", "damaged" in (got["error"] or "") and digest("smoke-kept") == was, got)
        restore_new("smoke-bad", first)
        got = restored("smoke-bad", "failed")
        check("a damaged backup makes no volume", "damaged" in got["error"], got)
        expect_error("mount the failed volume", *request("POST", "/v1/sandboxes", mounted("smoke-bad")), 409, "conflict")
        delete_volume("smoke-bad")
        status, _ = request("DELETE", f"{backups}/{first}")
        check("delete the damaged backup", status == 204, status)
        delete_volume("smoke-kept")
    else:
        sys.exit(f"unknown step {step!r}")

def run_as(key, sandbox_id, cmd):
    status, body = request("POST", f"/v1/sandboxes/{sandbox_id}/exec", {"cmd": cmd}, key=key)
    check(f"exec {cmd[:40]!r} returns 200", status == 200, (status, body))
    return body

if MODE == "api":
    api_checks()
elif MODE == "templates":
    template_checks()
elif MODE == "interactive":
    interactive_checks()
elif MODE == "pause":
    pause_checks()
elif MODE == "jobs":
    job_checks()
elif MODE == "jobs-restart":
    job_restart_checks(sys.argv[4])
elif MODE == "jobs-lost":
    job_lost_checks(sys.argv[4])
elif MODE == "terminal-jobs":
    terminal_job_checks()
elif MODE == "terminal-jobs-restart":
    terminal_job_restart_checks(sys.argv[4])
elif MODE == "egress":
    egress_checks()
elif MODE == "tenants":
    tenant_checks()
elif MODE == "events":
    event_checks()
elif MODE == "usage":
    usage_checks()
elif MODE == "volumes":
    volume_checks()
elif MODE == "backups":
    backup_checks()
elif MODE == "backups-step":
    backup_step(sys.argv[4], sys.argv[5])
elif MODE == "restart":
    restart_checks(sys.argv[4], sys.argv[5])
else:
    sys.exit(f"unknown mode {MODE!r}")

report["pass"] = True
print(json.dumps(report, indent=2))
