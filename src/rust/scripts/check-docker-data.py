#!/usr/bin/env python3
"""Check a finished Docker prototype's records against its running Live API.

    python3 -IB src/rust/scripts/check-docker-data.py --run RUN --url http://127.0.0.1:8790
    # Also exercise the independent viewer reducer and full resume oracle:
    ... --oracle ~/openswarm-viewer/src/viewer/tests/live/test_conformance.py

This is a read-only acceptance check, not a run launcher or an isolation proof. It
requires a successful Docker run with at least one recorded model call (mock is
supported and costs nothing). It checks the current sanitized API contract; raw
producer records and full client logs are deliberately NOT claimed to be exported
by that API. The JSON result lists records that remain local. Run this after the
collector has sealed, against a provider serving the same runs root.

No request/reply body or secret is printed, even on a mismatch. A truncated body,
stopped recorder, missing data, or failed prerequisite fails acceptance. Bounds
are for a small prototype acceptance run, not a large-run performance test.
"""

from __future__ import annotations

import argparse
import hashlib
import http.client
import importlib.util
import io
import json
import math
import os
import subprocess
import sys
import tarfile
from contextlib import redirect_stderr
from pathlib import Path
from urllib.parse import quote, urlsplit

SCHEMA = "openswarm.events/1"
MAX_FILE = 256 << 20
MAX_HTTP = 512 << 20
MAX_LINE = 16 << 20
MAX_EVENTS = 250_000
MAX_PERF_SAMPLES = 200_000
# The published performance catalogue has latency, throughput, byte and token measurements.
# CPU, memory and monetary measurements are absent, not invented as zero-valued samples.
PERF_UNITS = {
    (component, metric): unit
    for component, units in {
        "vm": {
            "ms": (
                "start_wait_ms start_ms start_run_ms start_verify_ms start_facts_ms facts_first_ms "
                "boot_ms runner_start_ms guest_ready_ms "
                "host_ready_ms runner_exit_ms teardown_ms stopped_ms"
            )
        },
        "orchestrator": {
            "ms": "image_ms open_ms close_ms replay_ms seal_ms first_ready_to_open last_ready_to_open",
            "B": "record_bytes",
        },
        "edge": {"ms": "request_ms", "B": "bytes bytes_in"},
        "agent": {"ms": "think_ms"},
        "gateway": {
            "ms": "model_rtt_ms admission_ms",
            "calls": "refused",
            "tokens": "input_tokens output_tokens cached_tokens",
        },
        "world": {"ms": "act_p50_ms act_p95_ms loop_lag_p95_ms", "1/s": "requests_per_s"},
        "collector": {"ms": "lag_p50_ms lag_max_ms", "B": "stream_bytes", "events": "events"},
        "run": {"ms": "wall_ms", "acts": "acts", "calls": "calls"},
    }.items()
    for unit, names in units.items()
    for metric in names.split()
}
PROTOTYPE = {
    "kind": "docker",
    "profile": "prototype",
    "prototypeOnly": True,
    "securityAcceptance": False,
    "resourceScope": "container",
    "episodeCleanup": "uid-cohort",
}


class CheckError(Exception):
    """A missing prerequisite or failed data-contract assertion."""


def require(ok, message):
    if not ok:
        raise CheckError(message)


def digest(data):
    return "sha256:" + hashlib.sha256(data).hexdigest()


def record_path(root, name):
    """Do not follow a manifest's traversal or symlinks, including parent links."""
    parts = name.split("/")
    require(bool(name) and all(p not in ("", ".", "..") for p in parts), "unsafe record name")
    p = root
    for part in parts:
        p = p / part
        require(not p.is_symlink(), "record contains a symlink")
    require(p.is_file(), f"missing record: {name}")
    return p


def read_bytes(root, name):
    p = record_path(root, name)
    require(p.stat().st_size <= MAX_FILE, f"record exceeds prototype check bound: {name}")
    with p.open("rb") as f:
        data = f.read(MAX_FILE + 1)
    require(len(data) <= MAX_FILE, f"record grew beyond prototype check bound: {name}")
    return data


def decode_json(data, label):
    try:
        return json.loads(data)
    except (ValueError, UnicodeError):
        raise CheckError(f"invalid JSON: {label}") from None


def read_json(root, name):
    return decode_json(read_bytes(root, name), name)


def lines(data, label):
    require(not data or data.endswith(b"\n"), f"torn last line: {label}")
    rows = []
    for n, raw in enumerate(data.splitlines(), 1):
        require(bool(raw) and len(raw) <= MAX_LINE, f"invalid line size: {label}:{n}")
        row = decode_json(raw, f"{label}:{n}")
        require(isinstance(row, dict), f"non-object line: {label}:{n}")
        rows.append(row)
    return rows


def read_lines(root, name):
    return lines(read_bytes(root, name), name)


def short_agent(name):
    return name.removeprefix("local/") if isinstance(name, str) else name


def check_seal(run):
    manifest = read_json(run, "manifest.json")
    plan = read_json(run, "plan.json")
    replay = read_json(run, "replay.json")
    require(manifest.get("sandbox", {}).get("kind") == "docker", "record is not a Docker run")
    require(plan.get("sandbox", {}).get("kind") == "docker", "plan is not a Docker run")
    for label, value in (("manifest", manifest), ("plan", plan)):
        require(
            all(value.get("sandbox", {}).get(k) == v for k, v in PROTOTYPE.items()),
            f"{label} lacks the explicit prototype security/resource profile",
        )
    require(manifest.get("outcome", {}).get("ok") is True, "run did not succeed")
    require(replay.get("match") is True, "host replay did not match")
    require(plan.get("gateway", {}).get("recordBodies") is True, "call recording is not enabled")
    require(not manifest.get("bodiesStopped"), "call body recording stopped")
    require(not manifest.get("stopErrors"), "sandbox cleanup reported errors")
    require(str(plan.get("image", {}).get("digest", "")).startswith("sha256:"), "image is not pinned")
    agents = {a["agent"] for a in plan.get("agents", [])}
    require(bool(agents), "plan has no agents")
    stops = manifest.get("stops", [])
    require(len(stops) == len(agents), "one sandbox stop proof per agent is required")
    require(len({s.get("sandbox") for s in stops}) == len(agents), "duplicate sandbox stop proof")
    require(
        all(s.get("provider") == "docker" and isinstance(s.get("checks"), list) for s in stops),
        "invalid Docker stop proof",
    )
    # Docker's StopProof names the immutable container ID, not its mutable name.
    # v1 has no agent-to-container join: check distinct IDs and cardinality above,
    # without inventing an association from an agent-name suffix.
    require(
        all(
            isinstance(s.get("sandbox"), str)
            and len(s["sandbox"]) == 64
            and all(c in "0123456789abcdef" for c in s["sandbox"])
            for s in stops
        ),
        "Docker stop proof must name an immutable container ID",
    )
    require(
        all(f"docker inspect {s['sandbox']}: No such container" in s["checks"] for s in stops),
        "Docker stop proof lacks exact independent absence verification",
    )
    files = manifest.get("files")
    require(isinstance(files, dict) and files, "manifest has no file table")
    for name, sha in files.items():
        p = record_path(run, name)
        h = hashlib.sha256()
        with p.open("rb") as f:
            for chunk in iter(lambda: f.read(1 << 20), b""):
                h.update(chunk)
        require(sha == "sha256:" + h.hexdigest(), f"manifest digest mismatch: {name}")
    table = "".join(f"{name}\t{files[name]}\n" for name in sorted(files)).encode()
    return manifest, plan, agents, digest(table)


class Client:
    """No environment proxy, redirects, authentication, or unbounded HTTP reads."""

    def __init__(self, url, timeout=10):
        u = urlsplit(url)
        require(u.scheme in ("http", "https") and u.hostname, "provider URL must be HTTP(S)")
        require(
            not u.username and not u.password and u.path in ("", "/") and not u.query and not u.fragment,
            "provider URL must be an origin without credentials",
        )
        self.url = url.rstrip("/")
        self.host, self.port, self.timeout = u.hostname, u.port, timeout
        self.connection = http.client.HTTPSConnection if u.scheme == "https" else http.client.HTTPConnection

    def open(self, route, headers=None, method="GET"):
        conn = self.connection(self.host, self.port, timeout=self.timeout)
        try:
            conn.request(method, route, headers=headers or {})
            return conn, conn.getresponse()
        except Exception:
            conn.close()
            raise

    def get(self, route, headers=None, method="GET"):
        conn, response = self.open(route, headers, method)
        try:
            data = response.read(MAX_HTTP + 1)
            require(len(data) <= MAX_HTTP, "HTTP response exceeds prototype check bound")
            return response.status, dict((k.lower(), v) for k, v in response.getheaders()), data
        finally:
            conn.close()

    def json(self, route, expected=200, immutable=False, headers=None, method="GET"):
        status, h, data = self.get(route, headers, method)
        require(status == expected, f"HTTP status differs: {route}")
        require("access-control-allow-origin" not in h, f"unexpected CORS: {route}")
        if immutable:
            require("immutable" in h.get("cache-control", ""), f"final read not immutable: {route}")
        return decode_json(data, route)

    def frames(self, route, count, headers=None, until=None):
        conn, response = self.open(route, headers)
        out, frame = [], {}
        total = 0
        try:
            require(response.status == 200, f"SSE HTTP status differs: {route}")
            require("text/event-stream" in response.getheader("Content-Type", ""), "not an SSE response")
            while len(out) < count:
                raw = response.readline(MAX_LINE + 1)
                if not raw:
                    break
                total += len(raw)
                require(len(raw) <= MAX_LINE and total <= MAX_HTTP, "SSE exceeds prototype check bound")
                raw = raw.rstrip(b"\r\n")
                if not raw:
                    if "data" in frame:
                        out.append((frame.get("id"), frame.get("event"), decode_json(frame["data"], "SSE data")))
                        if until and until(out[-1][2]):
                            break
                    frame = {}
                elif not raw.startswith(b":"):
                    key, sep, value = raw.partition(b":")
                    require(bool(sep), "invalid SSE field")
                    frame[key.decode("ascii")] = value.lstrip(b" ")
            require(
                len(out) == count or bool(out and until and until(out[-1][2])),
                f"SSE ended before expected frames: {route}",
            )
            return [(i.decode() if i else None, k.decode() if k else None, v) for i, k, v in out]
        finally:
            conn.close()


def get_events(cli, prefix, expected):
    out = []
    while True:
        status, headers, raw = cli.get(f"{prefix}/events?since={len(out)}")
        require(status == 200, "events page did not succeed")
        require("immutable" in headers.get("cache-control", ""), "events page not immutable")
        page = lines(raw, "events page")
        require(
            page and page[0].get("schema") == SCHEMA and page[0].get("head") == len(expected),
            "events page header differs",
        )
        require(len(page) <= 5001, "events page exceeded 5000 events")
        got = page[1:]
        require(got == expected[len(out) : len(out) + len(got)], "API events differ from collector record")
        out.extend(got)
        if len(out) == len(expected):
            return out
        require(bool(got) and len(out) < len(expected), "events page ended before head")


def check_coverage(run, plan, agents, events, snapshot):
    required = {
        "run.plan",
        "run.sealed",
        "world.open",
        "world.closed",
        "world.stats",
        "model.call",
        "edge.request",
        "probe",
        "svc.state",
    }
    require(required <= {e.get("kind") for e in events}, "API lacks required event kinds")
    require([e["seq"] for e in events] == list(range(1, len(events) + 1)), "event sequence is not gapless")
    require(events[0]["kind"] == "run.plan" and events[-1]["kind"] == "run.sealed", "plan/seal event boundaries differ")
    require(events[-1].get("verdict", {}).get("match") is True, "API verdict did not match")
    require(snapshot.get("verdict", {}).get("match") is True, "snapshot verdict did not match")
    envelope = {"seq", "kind", "rid", "host", "t", "via", "claimed_origin"}
    require(all(envelope <= e.keys() for e in events), "incomplete event envelope")
    require(
        all("requestBody" not in e and "responseBody" not in e for e in events),
        "call bodies leaked into event envelopes",
    )
    require(
        all(e.get("agent") in agents for e in events if e.get("agent") is not None), "API contains an unplanned agent"
    )
    for agent in sorted(agents):
        own = [e for e in events if e.get("agent") == agent]
        states = {e.get("state") for e in own if e["kind"] == "vm.state"}
        require(
            {"starting", "booted", "ready", "running", "stopped"} <= states and "failed" not in states,
            f"lifecycle incomplete: {agent}",
        )
        episodes = [e for e in own if e["kind"] == "agent.episode"]
        require({"started", "ended"} <= {e.get("state") for e in episodes}, f"episode data incomplete: {agent}")
        require(any(e["kind"] == "agent.done" for e in own), f"done missing: {agent}")
        require(
            any(e["kind"] == "agent.survivors" and e.get("n") == 0 for e in own), f"zero survivors missing: {agent}"
        )
        require(any(e["kind"] == "probe" for e in own), f"probe data missing: {agent}")
    for service in plan.get("services", []):
        states = {e.get("state") for e in events if e["kind"] == "svc.state" and e.get("svc") == service}
        require("up" in states and bool(states & {"exited", "failed"}), f"service lifecycle incomplete: {service}")
    inputs = read_lines(run, "inputs.jsonl")
    acts = sum(row.get("k") == "act" for row in inputs)
    require(
        acts > 0 and snapshot.get("totals", {}).get("acts") == acts, "snapshot action total differs from raw inputs"
    )
    facts = read_lines(run, "facts.jsonl")
    guest_facts = [f for f in facts if f.get("k") not in ("facts", "host") and f.get("origin") != "host"]
    require(
        guest_facts and all(type(f.get("up")) is int and type(f.get("guestT")) is int for f in guest_facts),
        "guest facts lack clock telemetry",
    )
    check_episodes(agents, facts, events)
    timings = read_lines(run, "timings.jsonl")
    phases = {t.get("phase") for t in timings if t.get("source") == "host" and not t.get("agent")}
    require({"open", "close", "replay", "seal", "record"} <= phases, "host phase timings incomplete")
    stats = read_lines(run, "stats.jsonl")
    require(
        stats and any({"actP50Ms", "actP95Ms", "loopLagP95Ms", "loopLagMaxMs"} <= s.keys() for s in stats),
        "world latency telemetry incomplete",
    )
    metrics = read_lines(run, "live/metrics.jsonl")
    require(
        metrics and all({"appendedAt", "seqFrom", "seqTo", "catchUp", "lagMs"} <= m.keys() for m in metrics),
        "collector telemetry incomplete",
    )


def check_episodes(agents, facts, events):
    """Every prototype launch survives normalization, including its output byte counts."""
    mapping = {
        "n": "n",
        "launch": "launch",
        "state": "state",
        "exit": "exit_code",
        "signal": "signal",
        "ms": "ms",
        "stdoutBytes": "stdout_bytes",
        "stderrBytes": "stderr_bytes",
        "truncated": "truncated",
        "agentProcs": "agent_procs",
        "up": "up",
        "guestT": "guestT",
    }
    for agent in sorted(agents):
        raw = [f for f in facts if f.get("k") == "prototype-episode" and short_agent(f.get("agent")) == agent]
        results = [e for e in events if e.get("kind") == "agent.episode.result" and e.get("agent") == agent]
        require(raw and len(raw) == len(results), f"individual episode results incomplete: {agent}")
        for index, fact in enumerate(raw):
            result = results[index]
            require(
                all(result.get(api) == fact.get(key) for api, key in mapping.items()),
                f"individual episode result differs: {agent}",
            )
            require(
                result.get("claimed_origin") == "guest" and result.get("resourceScope") == "container",
                f"episode result provenance differs: {agent}",
            )
            require(
                "cpuUs" not in result and "peakMemB" not in result and "memoryPeakBytes" not in result,
                f"prototype result claims per-episode cgroup measurements: {agent}",
            )
        summaries = [
            e
            for e in events
            if e.get("kind") == "agent.episode" and e.get("agent") == agent and e.get("state") == "ended"
        ]
        require(len(summaries) == 1, f"runner episode summary missing or duplicated: {agent}")
        summary = summaries[0]
        require(
            summary.get("scope") == "runner" and summary.get("episodes") == len(raw),
            f"runner episode count differs: {agent}",
        )
        for api, key in (("ms", "ms"), ("stdoutBytes", "stdout_bytes"), ("stderrBytes", "stderr_bytes")):
            require(summary.get(api) == sum(f[key] for f in raw), f"runner episode totals differ: {agent}: {api}")
        require(
            summary.get("truncated") is any(f["truncated"] for f in raw), f"runner truncation summary differs: {agent}"
        )
        for api, key in (("exit", "exit_code"), ("signal", "signal"), ("agentProcs", "agent_procs")):
            require(summary.get(api) == raw[-1].get(key), f"runner final result differs: {agent}: {api}")
        require(
            summary.get("resourceScope") == "container"
            and "cpuUs" not in summary
            and "peakMemB" not in summary
            and "memoryPeakBytes" not in summary,
            f"runner resource scope differs: {agent}",
        )


def check_calls(run, cli, prefix, plan, events):
    raw = read_bytes(run, "bodies.jsonl")
    bodies = lines(raw, "bodies.jsonl")
    require(
        bodies and all(type(b.get("call")) is int for b in bodies), "no complete call body data or recorder stopped"
    )
    require(len({b["call"] for b in bodies}) == len(bodies), "duplicate call bodies")
    spend = read_lines(run, "spend.jsonl")
    admitted = {s["call"]: s for s in spend if type(s.get("call")) is int and s.get("basis") != "refused"}
    require(set(admitted) == {b["call"] for b in bodies}, "settled calls and recorded bodies differ")
    calls_path = run / "calls.jsonl"
    dispatch = read_lines(run, "calls.jsonl") if calls_path.exists() else []
    if plan.get("gateway", {}).get("mode") != "mock":
        require({d.get("call") for d in dispatch} == set(admitted), "dispatched and settled calls differ")
    settled = {
        e["call"]: e
        for e in events
        if e.get("kind") == "model.call" and e.get("phase") == "settled" and type(e.get("call")) is int
    }
    require(set(settled) == set(admitted), "API model calls differ from settled record")
    raw_lines = raw.splitlines()
    for index, body in enumerate(bodies):
        raw_line = raw_lines[index]
        n = body["call"]
        s, e = admitted[n], settled[n]
        require(body.get("truncated") == {"request": False, "response": False}, f"call {n} was truncated")
        require("requestBody" in body and "responseBody" in body, f"call {n} lacks bodies")
        require(body.get("t") == s.get("at_ms"), f"call {n} admission time differs")
        require(
            all(body.get(k) == s.get(k) for k in ("agent", "request", "model", "route", "status")),
            f"call {n} record join differs",
        )
        require(e.get("agent") == short_agent(s.get("agent")), f"call {n} API identity differs")
        for api, key in (
            ("tokensIn", "input_tokens"),
            ("tokensOut", "output_tokens"),
            ("cached", "cached_tokens"),
            ("status", "status"),
            ("ms", "ms"),
        ):
            require(e.get(api) == s.get(key), f"call {n} API telemetry differs: {api}")
        status, h, served = cli.get(f"{prefix}/calls/{n}")
        require(status == 200 and served == raw_line + b"\n", f"call {n} API body bytes differ")
        require("immutable" in h.get("cache-control", ""), f"call {n} not immutable")
    for bad in ("01", "-1", "+1", "nope"):
        cli.json(f"{prefix}/calls/{bad}", expected=400)
    absent = max(admitted) + 1
    missing = cli.json(f"{prefix}/calls/{absent}", expected=404)
    require(missing.get("error") == "not yet", "unknown call error differs")
    return len(bodies)


def check_bundle(run, cli, prefix, manifest, plan, events, snapshot, run_digest):
    status, headers, raw = cli.get(prefix + "/bundle")
    require(status == 200 and headers.get("etag", "").strip('"') == run_digest, "bundle status or ETag differs")
    require("immutable" in headers.get("cache-control", ""), "bundle not immutable")
    members = {}
    try:
        with tarfile.open(fileobj=io.BytesIO(raw), mode="r:") as archive:
            for m in archive:
                require(m.isfile() and m.name not in members, "bundle has a link or duplicate member")
                require(m.size <= MAX_FILE, "bundle member exceeds prototype check bound")
                members[m.name] = archive.extractfile(m).read()
    except tarfile.TarError:
        raise CheckError("bundle is not a valid tar") from None
    required = {"bundle.json", "plan.json", "stream.jsonl", "row.json", "snapshot.json", "records/bodies.jsonl"}
    require(required <= members.keys(), "bundle misses required sanitized members")
    table = decode_json(members["bundle.json"], "bundle table")
    require(
        table.get("schema") == "openswarm.bundle/1" and table.get("digest") == run_digest,
        "bundle table identity differs",
    )
    require(not table.get("missing"), "bundle reports missing members")
    listed = table.get("members", [])
    require({m["name"] for m in listed} == members.keys() - {"bundle.json"}, "bundle member table differs")
    for m in listed:
        data = members[m["name"]]
        require(m["size"] == len(data) and m["sha256"] == digest(data), "bundle member hash differs")
    require(decode_json(members["plan.json"], "bundle plan") == plan, "bundle plan differs")
    require(lines(members["stream.jsonl"], "bundle stream") == events, "bundle events differ")
    require(decode_json(members["snapshot.json"], "bundle snapshot") == snapshot, "bundle snapshot differs")
    require(members["records/bodies.jsonl"] == read_bytes(run, "bodies.jsonl"), "bundle body bytes differ")
    record_table = {m["name"]: m["sha256"] for m in table.get("records", [])}
    require(record_table == manifest["files"], "bundle producer digest table differs")
    status, h, partial = cli.get(prefix + "/bundle", {"Range": "bytes=10-19"})
    require(
        status == 206 and partial == raw[10:20] and h.get("content-range") == f"bytes 10-19/{len(raw)}",
        "bundle range differs",
    )
    return sorted(name for name in manifest["files"] if "records/" + name not in members)


def perf_oracle(name):
    """Load the independent, existing Python reference without creating bytecode files."""
    path = Path(__file__).resolve().parent / "perf" / (name + ".py")
    spec = importlib.util.spec_from_file_location("docker_data_perf_" + name, path)
    require(spec is not None and spec.loader is not None, "performance oracle is unavailable")
    module = importlib.util.module_from_spec(spec)
    previous = sys.dont_write_bytecode
    try:
        sys.dont_write_bytecode = True
        spec.loader.exec_module(module)
    finally:
        sys.dont_write_bytecode = previous
    return module, digest(path.read_bytes())


def check_performance(run, cli):
    extract, extract_sha = perf_oracle("extract")
    summarize, summary_sha = perf_oracle("summarize")
    # The oracle's optional inputs still obey this checker's file, framing and link bounds.
    for name in (
        "manifest.json",
        "plan.json",
        "live/row.json",
        "live/cursor.json",
        "final.json",
        "timings.jsonl",
        "access.jsonl",
        "spend.jsonl",
        "calls.jsonl",
        "stats.jsonl",
        "live/metrics.jsonl",
        "live/stream.jsonl",
    ):
        path = run / name
        if path.exists() or path.is_symlink():
            (read_lines if name.endswith(".jsonl") else read_json)(run, name)
    for matrix in run.parent.glob("matrix-*.json"):
        read_json(run.parent, matrix.name)
    notes = io.StringIO()
    with redirect_stderr(notes):
        expected = extract.Run(str(run)).extract()
    require(not notes.getvalue(), "performance extraction reported missing or malformed evidence")
    require(0 < len(expected) <= MAX_PERF_SAMPLES, "performance sample count outside prototype check bound")

    catalogue = cli.json("/v1/perf/metrics")
    require(
        set(catalogue) == {"schema", "metrics"} and catalogue.get("schema") == "openswarm.perf-metrics/1",
        "performance catalogue schema differs",
    )
    metrics = catalogue.get("metrics")
    require(isinstance(metrics, list), "performance catalogue is missing")
    found = {}
    for metric in metrics:
        require(isinstance(metric, dict), "performance catalogue entry is not an object")
        require(
            set(metric) == {"component", "metric", "unit", "from", "meaning"}
            and all(isinstance(v, str) and v for v in metric.values()),
            "performance catalogue metadata is invalid",
        )
        key = metric["component"], metric["metric"]
        require(key not in found, "duplicate performance catalogue entry")
        found[key] = metric["unit"]
    require(found == PERF_UNITS, "performance catalogue names or units differ from the published contract")

    query = "run=" + quote(run.name, safe="")
    samples = cli.json(f"/v1/perf/samples?{query}&limit={MAX_PERF_SAMPLES}")
    require(
        set(samples) == {"samples", "truncated"} and samples.get("truncated") is False,
        "performance samples are truncated or their envelope differs",
    )
    rows = samples["samples"]
    require(isinstance(rows, list), "performance samples are not a list")
    for sample in rows:
        require(isinstance(sample, dict), "performance sample is not an object")
        key = sample.get("component"), sample.get("metric")
        require(
            key in PERF_UNITS and sample.get("unit") == PERF_UNITS[key], "performance sample metric or unit differs"
        )
        for field in ("value", "t"):
            value = sample.get(field)
            require(
                field == "t" and value is None or type(value) is int or type(value) is float and math.isfinite(value),
                "performance sample has a non-finite or non-numeric measurement",
            )
    # Compare every field, sample and emission position: missing values, duplicate rows, invented
    # resource/price fields and data from another run all fail even if their counts look right.
    require(rows == expected, "performance samples differ from the independent extraction oracle")
    for by in ("experiment", "run", "agents"):
        summary, groups = summarize.summarize(expected, by, False)
        want = {
            "schema": "openswarm.perf-summary/1",
            "by": by,
            "groups": groups,
            "percentiles": "nearest-rank, exact over sorted samples",
            "metrics": summary,
        }
        require(
            cli.json(f"/v1/perf/summary?{query}&by={by}") == want,
            f"performance summary differs from the independent oracle: {by}",
        )
    # Catalogue is queryless. Only samples and summary define and validate query parameters.
    for which in ("samples", "summary"):
        for invalid in (
            "limit=0",
            "limit=200001",
            "limit=invalid",
            "since=yesterday",
            "component=unknown",
            "component=vm&metric=model_rtt_ms",
            "by=world",
        ):
            cli.json(f"/v1/perf/{which}?{query}&{invalid}", expected=400)
    for which in ("samples", "summary", "metrics"):
        cli.json(f"/v1/perf/{which}", expected=405, method="POST")
    return {
        "samples": len(rows),
        "catalogueMetrics": len(metrics),
        "summaryGroups": ["experiment", "run", "agents"],
        "extractOracleSha256": extract_sha,
        "summaryOracleSha256": summary_sha,
    }


def check_api(run, cli):
    manifest, plan, agents, run_digest = check_seal(run)
    rid = run.name
    require(manifest.get("run") == rid, "run directory and manifest identity differ")
    prefix = "/v1/runs/" + quote(rid, safe="")
    host = cli.json("/v1/host")
    require(host.get("securityAccepted") is not True, "Docker prototype host claims accepted security")
    service = host.get("service", {})
    require({"uptimeMs", "watchers", "lagP50Ms", "lagP95Ms"} <= service.keys(), "host delivery telemetry incomplete")
    for key in ("lagP50Ms", "lagP95Ms"):
        n = service[key]
        require(n is None or isinstance(n, (int, float)) and math.isfinite(n), "invalid provider delivery lag")
    row = cli.json(prefix, immutable=True)
    require(
        row.get("rid") == rid
        and row.get("state") == "sealed"
        and row.get("ok") is True
        and row.get("digest") == run_digest,
        "API run row differs from successful seal",
    )
    snapshot = row.get("snapshot", {})
    watched = cli.frames("/v1/watch?state=sealed,failed", MAX_EVENTS, until=lambda r: r.get("rid") == rid)
    watch_row = watched[-1][2]
    require(
        watched[-1][1] == "row"
        and all(watch_row.get(k) == row.get(k) for k in ("rid", "state", "rev", "digest", "ok")),
        "watch row differs from run route",
    )
    require(cli.json(prefix + "/plan", immutable=True) == plan, "API plan differs from written plan")
    require(snapshot.get("plan") == plan, "snapshot plan differs")
    disk = read_lines(run, "live/stream.jsonl")
    require(0 < len(disk) <= MAX_EVENTS, "event count outside prototype check bound")
    require(read_json(run, "live/cursor.json").get("seq") == len(disk), "collector has not committed the full stream")
    events = get_events(cli, prefix, disk)
    require(snapshot == read_json(run, "live/snapshot.json"), "API snapshot differs from collector snapshot")
    check_coverage(run, plan, agents, events, snapshot)
    n_calls = check_calls(run, cli, prefix, plan, events)
    local_only = check_bundle(run, cli, prefix, manifest, plan, events, snapshot, run_digest)
    performance = check_performance(run, cli)
    initial = cli.frames(prefix + "/stream?snapshot=1", 2)
    require(initial[0][1] == "hello" and initial[0][2].get("schema") == SCHEMA, "SSE hello differs")
    require(initial[1] == (str(len(events)), "snapshot", snapshot), "SSE initial snapshot differs")
    cut = max(0, len(events) - 3)
    resumed = cli.frames(prefix + "/stream?snapshot=1", 1 + len(events) - cut, {"Last-Event-ID": str(cut)})
    require(
        resumed[0][1] == "hello" and [f[2] for f in resumed[1:]] == events[cut:],
        "SSE resume differs or repeated snapshot",
    )
    for route in ("/v1/host", prefix, prefix + "/plan", prefix + "/events?since=0", prefix + "/bundle"):
        cli.json(route, expected=405, method="POST")
    cli.json("/v1/host", expected=400, headers={"Host": "foreign.invalid"})
    oracle = {"status": "not run", "reason": "pass --oracle for independent viewer reduction and full resume checks"}
    return {
        "ok": True,
        "rid": rid,
        "sandbox": "docker",
        "digest": run_digest,
        "agents": len(agents),
        "events": len(events),
        "recordedCalls": n_calls,
        "gatewayMode": plan.get("gateway", {}).get("mode"),
        "performance": performance,
        "oracle": oracle,
        "scope": "finished-run record/API parity; not kernel isolation or live delivery latency",
        "localOnlyRecords": local_only,
        "rawLogExport": "not part of the current sanitized API bundle contract",
    }


def main():
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("--run", required=True, type=Path)
    parser.add_argument("--url", required=True)
    parser.add_argument("--oracle", type=Path, help="independent openswarm-viz test_conformance.py")
    args = parser.parse_args()
    try:
        result = check_api(args.run.resolve(strict=True), Client(args.url))
        if args.oracle:
            oracle = args.oracle.expanduser().resolve(strict=True)
            proc = subprocess.run(
                [sys.executable, "-IB", str(oracle), "--url", args.url, "--only", args.run.name],
                capture_output=True,
                timeout=180,
                env={**os.environ, "PYTHONDONTWRITEBYTECODE": "1"},
            )
            require(proc.returncode == 0, "independent viewer oracle failed (rerun it directly for diagnostics)")
            result["oracle"] = {"status": "passed", "sourceSha256": digest(oracle.read_bytes())}
    except (
        CheckError,
        OSError,
        ValueError,
        KeyError,
        TypeError,
        http.client.HTTPException,
        subprocess.TimeoutExpired,
    ) as exc:
        # Never echo exception text from a server, JSON parser, or child process: it may
        # contain record body data. Only our own fixed-message assertions are printable.
        why = str(exc) if isinstance(exc, CheckError) else type(exc).__name__
        print(json.dumps({"ok": False, "error": why}))
        return 1
    print(json.dumps(result, indent=2))
    return 0


if __name__ == "__main__":
    sys.exit(main())
