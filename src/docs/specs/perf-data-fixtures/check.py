#!/usr/bin/env python3
"""Checks the PERF_DATA.md conformance fixtures, or any file given, against the rules of that page.

    python3 -I src/docs/specs/perf-data-fixtures/check.py            # every fixture in index.json
    python3 -I src/docs/specs/perf-data-fixtures/check.py FILE...    # these files; the type comes from the name

A fixture listed under `valid` must produce no finding; one listed under `invalid` must produce at least one
finding of the rule the index names. Each finding is `<file>:<line>: <rule>: <detail>`. The rules are the
mechanical ones of PERF_DATA.md §3 to §10: key fields, types and duplicates (`key`), incarnations, segment
sequencing, line bounds, string bounds, enumerations, id formats, `src` and clock-domain shapes, durations against
their endpoints, scope consistency, final-line count reconciliation, local markers, claimed versus row identity,
schema strings, finite measured clock offsets, the Echo profile and request recipe of §9.2 (`profile`,
`recipe`), and the decoder of §9.1 (`decoder`): the checker imports the performance work's
`responses_decoder.py` by path and replays its raw-byte corpus, keeping no decoder of its own. Semantics beyond that (which operations exist, whether a trace is complete, whether coverage reconciles
with the record) stay with the collector and the performance work's evaluator. Exit status 1 when any check fails.
"""
from __future__ import annotations

import hashlib
import json
import math
import re
import sys
from pathlib import Path

HERE = Path(__file__).resolve().parent
SCHEMAS = {
    "entities": "openswarm.perf-entities/1",
    "coverage": "openswarm.perf-coverage/1",
    "benchmark": "openswarm.benchmark/1",
}
DECODER = "openswarm.responses-decoder/1"
OUTCOMES = {"ok", "failed", "cancelled", "timeout", "refused", "unknown"}
OBS_OUTCOMES = OUTCOMES | {"unsent"}
MISSING = {"not-recorded", "dropped", "sampled-out", "cap", "reset"}
SCOPES = {"guest-caller", "host-edge", "gateway-attempt"}
LINK_KINDS = {"guest-claimed", "connection", "retry-of", "follows"}
DROP_REASONS = {"queue-full", "cap-bytes", "cap-records", "write-error"}
DIAG_KINDS = {"sample", "span", "entity", "obs", "clock", "drop", "close"}
CLOCK_METHODS = {"anchor", "exchange", "none"}
ACCOUNTING_SCOPES = {"cgroup", "process", "thread", "task"}
STATES = {"running", "stopped", "failed"}
ROLES = {"baseline", "candidate", "calibration", "diagnostic"}
DOWNSTREAM = {"written", "failed", "none"}
WHY = {"no-body", "refused", "transport", "incomplete", "outputs", "model", "json", "size", "depth", "schema", "duplicate"}
CAPTURE = {"complete", "interrupted", "none"}
ECHO_PROFILE = "openswarm.echo-model-profile/1"
VERDICTS = {"match", "mismatch", "unavailable"}
FIELD_STATES = {"value", "missing", "invalid", "unavailable"}
SERVED_TIERS = {"default", "auto", "priority", "flex", "scale"}
EFFORTS = {"none", "minimal", "low", "medium", "high", "xhigh"}
RECIPE_WHY = {"request-mismatch": "mismatch", "claims-invalid": "mismatch", "no-post-policy-request": "unavailable"}
# the shared response stage's reasons (§9.1 precedence up to the envelope); only these make a profile unavailable
STAGE_WHY = {"transport", "no-body", "refused", "model", "json", "size", "depth", "duplicate", "schema", "incomplete"}
# reasons only the shared stage gives; `refused`, `json`, `size`, `depth`, `duplicate` and `schema` also come from the
# decision text after it, where the profile is still computed
STAGE_ONLY_WHY = {"transport", "no-body", "model", "incomplete"}
MAX_SAFE_INT = 2**53 - 1
DESCRIPTOR_MAX = 65536
MARKERS = {"requested", "started", "ready_durable", "exec", "hello", "api_usable", "warm_bind", "first_work",
           "completed", "stopped"}
STAGES = ("scheduled", "offered", "sent", "edge_admitted", "terminal", "response_delivered", "unsent", "inflight")
PARTS = ("ok", "failed", "cancelled", "timeout", "refused", "unknown")
STRING_BOUNDS = {"cgroup": 256, "rule": 256, "note": 256}
DIGEST = re.compile(r"^sha256:[0-9a-f]{64}$")
HEX16 = re.compile(r"^[0-9a-f]{16}$")
HEX32 = re.compile(r"^[0-9a-f]{32}$")
CLOCK = re.compile(r"^(host|guest:[a-z]+:[a-z0-9-]+(:[0-9]+)?#[0-9]+)$")
RID = re.compile(r"^([0-9A-HJKMNP-TV-Z]{26}|imp-[0-9a-f]+)$")
AGENT = re.compile(r"^agent-[0-9]+$")
REQ = re.compile(r"^agent-[0-9]+-[0-9]+$")
ENTITY = re.compile(r"^[a-z]+(:[a-z0-9-]+(:[0-9]+)?)?$")
LINE_MAX = 4096
DECISION_MAX = 4096
NULL = type(None)


class Findings:
    def __init__(self, file: str) -> None:
        self.file = file
        self.out: list[tuple[str, str]] = []

    def add(self, line: int, rule: str, detail: str) -> None:
        self.out.append((rule, f"{self.file}:{line}: {rule}: {detail}"))


def kind_of(path: Path) -> str:
    stem = path.name.split(".")[0]
    for k in ("diag", "samples", "observations", "entities", "spans", "coverage", "decisions", "benchmark"):
        if stem == k or stem.startswith(k + "-"):
            return k
    raise SystemExit(f"{path}: cannot tell the record type from the name")


def check_types(f: Findings, line: int, o: dict, spec: dict[str, tuple], rule: str = "key") -> bool:
    """`spec` maps a field to (types, required). Reports missing required fields and wrong types."""
    ok = True
    for field, (types, required) in spec.items():
        if field not in o:
            if required:
                f.add(line, rule, f"missing `{field}`")
                ok = False
            continue
        v = o[field]
        if v is None and NULL in types:
            continue
        if not isinstance(v, types) or (isinstance(v, bool) and bool not in types):
            f.add(line, rule, f"`{field}` is {type(v).__name__}, expected {'/'.join(t.__name__ for t in types)}")
            ok = False
    return ok


def check_strings(f: Findings, line: int, o, path: str = "") -> None:
    """Rule string-64 with the bounded exceptions of §3; `decision`, `execution` and `body` have their own bounds."""
    if isinstance(o, dict):
        for k, v in o.items():
            if k in ("decision", "execution", "body"):
                continue
            check_strings(f, line, v, k)
    elif isinstance(o, list):
        for v in o:
            check_strings(f, line, v, path)
    elif isinstance(o, str):
        if DIGEST.match(o):
            return
        bound = STRING_BOUNDS.get(path, 64)
        if len(o.encode()) > bound:
            f.add(line, "string-64", f"`{path}` is {len(o.encode())} bytes, bound {bound}")


def check_src(f: Findings, line: int, src) -> None:
    if not isinstance(src, dict) or not isinstance(src.get("file"), str):
        f.add(line, "src", "`src` must be an object with `file`")
        return
    file = src["file"]
    if file.startswith("/") or ".." in file:
        f.add(line, "src", f"`src.file` {file!r} is not relative to the run directory")
    if "diag/" in file:
        if not isinstance(src.get("incarnation"), int) or not isinstance(src.get("seq"), int):
            f.add(line, "src", "a diagnostic pointer needs `incarnation` and `seq`")
    elif not (isinstance(src.get("seq"), int) or isinstance(src.get("line"), int)):
        f.add(line, "src", "a pointer needs `seq` or `line`")


def check_clock(f: Findings, line: int, clock) -> None:
    if not isinstance(clock, str) or not CLOCK.match(clock):
        f.add(line, "clock", f"clock domain {clock!r} is not `host` or `guest:<entity>#<incarnation>`")


def check_ref(f: Findings, line: int, ref, name: str) -> None:
    if ref is None:
        return
    if not isinstance(ref, dict) or not isinstance(ref.get("entity"), str) or not isinstance(ref.get("incarnation"), int):
        f.add(line, "incarnation", f"`{name}` must be {{entity, incarnation}}")


def check_hex(f: Findings, line: int, o: dict, field: str, pat: re.Pattern, nullable: bool = False) -> None:
    v = o.get(field)
    if v is None and nullable:
        return
    if not isinstance(v, str) or not pat.match(v) or set(v) == {"0"}:
        f.add(line, "hex-id", f"`{field}` {v!r} is not lowercase hex of the right length, or is all zero")


def check_enum(f: Findings, line: int, o: dict, field: str, allowed: set, required: bool) -> None:
    if field not in o:
        if required:
            f.add(line, "key", f"missing `{field}`")
        return
    if o[field] not in allowed:
        f.add(line, "scope" if field == "scope" else "enum", f"`{field}` {o[field]!r} not in {sorted(allowed)}")


def check_clock_line(f: Findings, n: int, o: dict, rule: str = "enum") -> None:
    """A `clock` line or a coverage mapping: method `none` carries null offset and uncertainty, present; anything
    else is a measurement with a finite numeric offset and a finite uncertainty of 0 or more. Python's `json`
    reads `NaN`, `Infinity` and an overflowing literal such as `1e999` as nonfinite floats, so finiteness is
    checked here and never left to the parser."""
    check_enum(f, n, o, "method", CLOCK_METHODS, True)
    if not check_types(f, n, o, {"offset_ms": ((int, float, NULL), True), "uncertainty_ms": ((int, float, NULL), True)}, rule):
        return
    if o.get("method") == "none" and (o.get("offset_ms") is not None or o.get("uncertainty_ms") is not None):
        f.add(n, rule, "method none carries null offset and uncertainty")
    if o.get("method") in ("anchor", "exchange"):
        if o.get("offset_ms") is None or o.get("uncertainty_ms") is None:
            f.add(n, rule, f"method {o['method']} needs offset_ms and uncertainty_ms")
        else:
            if not math.isfinite(o["offset_ms"]):
                f.add(n, rule, f"offset_ms {o['offset_ms']!r} is not finite")
            if not (math.isfinite(o["uncertainty_ms"]) and o["uncertainty_ms"] >= 0):
                f.add(n, rule, "uncertainty_ms is finite and 0 or more")


# ---- the decoder of §9.1: the performance work's module, imported by path ----

def load_decoder(path: Path):
    """Imports src/e2e/performance/contract/responses_decoder.py without touching sys.path."""
    import importlib.util
    spec = importlib.util.spec_from_file_location("responses_decoder", path)
    module = importlib.util.module_from_spec(spec)
    sys.modules[spec.name] = module  # dataclasses resolve annotations through sys.modules
    spec.loader.exec_module(module)
    return module


def run_corpus(decoder, corpus: Path) -> list[str]:
    """Replays the shared raw-byte corpus through the module, the way its own tests do."""
    failures = []
    n = 0
    for line in corpus.read_bytes().splitlines():
        if not line:
            continue
        n += 1
        case = json.loads(line)
        body = bytes.fromhex(case["body_hex"]) + b" " * case["append_spaces"]
        kwargs = dict(outcome=case["outcome"], status=case["status"],
                      body=body if case["outcome"] == "complete" else None,
                      requested_model=case["requested_model"], pins=decoder.Pins(**case["pins"]))
        try:
            decision = decoder.decode(**kwargs)
        except decoder.DecodeError as e:
            got = {"reason": e.reason.value}
        else:
            got = {"order": list(decision.order), "canonical_hex": decision.canonical_bytes().hex(),
                   "decision_sha256": decision.sha256()}
        if got != case["expected"]:
            failures.append(f"{corpus}:{n}: decoder: {case['name']}: got {got}, expected {case['expected']}")
    return failures


# ---- per record type ----

def check_diag(f: Findings, lines: list[tuple[int, dict, int]]) -> None:
    if not lines:
        f.add(1, "header", "empty file")
        return
    line_max = LINE_MAX
    expect_seq = None
    seen: set[tuple[int, int]] = set()
    inc = -1
    for n, o, size in lines:
        if o.get("k") == "diag":
            caps = o.get("caps") if isinstance(o.get("caps"), dict) else {}
            line_max = caps.get("line_max", LINE_MAX) if isinstance(caps.get("line_max", LINE_MAX), int) else LINE_MAX
            if size > line_max:
                f.add(n, "line-max", f"header is {size} bytes, bound {line_max}; the segment is header_ok false")
            if check_types(f, n, o, {"v": ((int,), True), "rid": ((str,), True), "service": ((str,), True),
                                      "entity": ((str,), True), "incarnation": ((int,), True), "clock": ((str,), True),
                                      "anchor": ((dict,), True), "caps": ((dict,), True)}, "header"):
                if o["v"] != 1:
                    f.add(n, "schema", f"diag header v {o['v']}, expected 1")
                if not RID.match(o["rid"]):
                    f.add(n, "key", f"rid {o['rid']!r} is not a ULID")
                if o["clock"] != "host":
                    f.add(n, "clock", "a diagnostic writer's own domain is host")
                if o["incarnation"] <= inc:
                    f.add(n, "incarnation", f"segment incarnation {o['incarnation']} does not rise after {inc}")
                inc = o["incarnation"]
            expect_seq = 1
            continue
        if expect_seq is None:
            f.add(n, "header", "first line is not a diag header")
            expect_seq = 1
        if size > line_max:
            f.add(n, "line-max", f"{size} bytes, bound {line_max}")
        if not check_types(f, n, o, {"k": ((str,), True), "seq": ((int,), True), "mono_ns": ((int,), True)}):
            continue
        if o["k"] not in DIAG_KINDS:
            f.add(n, "enum", f"unknown line kind {o['k']!r}")
        if (inc, o["seq"]) in seen or o["seq"] != expect_seq:
            f.add(n, "seq-collision", f"seq {o['seq']} in segment {inc}, expected {expect_seq}")
        seen.add((inc, o["seq"]))
        expect_seq = o["seq"] + 1
        for forbidden in ("rid", "ev", "row", "src", "t", "recv_t", "phase"):
            if forbidden in o and o["k"] != "clock":
                f.add(n, "key", f"`{forbidden}` is collector-added and never written by a probe")
        if "clock" in o:
            check_clock(f, n, o["clock"])
        if o.get("origin") == "guest":
            if not str(o.get("clock", "")).startswith("guest:"):
                f.add(n, "clock", "a guest-origin line needs a guest clock domain")
            if not isinstance(o.get("recv_mono_ns"), int):
                f.add(n, "key", "a relayed line carries recv_mono_ns")
        k = o["k"]
        if k == "span":
            check_span_fields(f, n, o)
        elif k == "obs":
            check_obs_fields(f, n, o)
        elif k == "sample":
            check_sample_fields(f, n, o)
        elif k == "entity":
            check_entity_fields(f, n, o, derived=False)
        elif k == "clock":
            check_types(f, n, o, {"clock": ((str,), True), "anchor": ((dict,), True)})
            check_clock_line(f, n, o)
        elif k == "drop":
            check_types(f, n, o, {"lost": ((int,), True), "kinds": ((dict,), True), "reason": ((str,), True),
                                  "detected_mono_ns": ((int,), True), "from_mono_ns": ((int, NULL), True),
                                  "to_mono_ns": ((int,), True)})
            check_enum(f, n, o, "reason", DROP_REASONS, True)
            if isinstance(o.get("from_mono_ns"), int) and isinstance(o.get("to_mono_ns"), int) and o["from_mono_ns"] > o["to_mono_ns"]:
                f.add(n, "duration", "loss interval ends before it starts")
        elif k == "close":
            check_types(f, n, o, {"written": ((int,), True), "lost": ((int,), True), "queued_unwritten": ((int,), True)})
        check_strings(f, n, o)


def derived_common(f: Findings, n: int, o: dict, with_ev: bool, with_recv: bool = False) -> None:
    spec = {"rid": ((str,), True), "src": ((dict,), True), "t": ((int, NULL), True), "phase": ((str,), True)}
    if with_ev:
        spec.update({"ev": ((int,), True), "row": ((int,), True)})
    if with_recv:
        spec["recv_t"] = ((int, NULL), True)
    if check_types(f, n, o, spec) and not RID.match(o["rid"]):
        f.add(n, "key", f"rid {o['rid']!r} is not a ULID")
    if "src" in o:
        check_src(f, n, o["src"])
    if with_recv and o.get("origin") == "guest" and o.get("recv_t") is None:
        f.add(n, "key", "a guest row carries recv_t")


def check_sample_fields(f: Findings, n: int, o: dict) -> None:
    check_types(f, n, o, {"entity": ((str,), True), "incarnation": ((int,), True), "component": ((str,), True),
                          "metric": ((str,), True), "unit": ((str,), True), "value": ((int, float, NULL), True),
                          "clock": ((str,), True), "interval_ms": ((int,), True), "count": ((int,), True)})
    if "incarnation" not in o:
        f.add(n, "incarnation", "sample without `incarnation`")
    if "clock" in o:
        check_clock(f, n, o["clock"])
    if "value" in o and o["value"] is None:
        check_enum(f, n, o, "missing", MISSING, True)
    elif "missing" in o:
        f.add(n, "enum", "`missing` present with a non-null value")
    check_enum(f, n, o, "outcome", OUTCOMES, False)
    if o.get("req") is not None and "req" in o and not REQ.match(str(o["req"])):
        f.add(n, "key", f"req {o['req']!r} is not `agent-N-K`")


def check_samples(f: Findings, lines) -> None:
    seen = set()
    for n, o, size in lines:
        if size > LINE_MAX:
            f.add(n, "line-max", f"{size} bytes, bound {LINE_MAX}")
        derived_common(f, n, o, with_ev=True)
        check_sample_fields(f, n, o)
        key = (o.get("rid"), o.get("ev"), o.get("row"))
        if key in seen:
            f.add(n, "key", f"duplicate sample {key}")
        seen.add(key)
        check_strings(f, n, o)


def check_obs_fields(f: Findings, n: int, o: dict) -> None:
    check_enum(f, n, o, "scope", SCOPES, True)
    check_types(f, n, o, {"op": ((str,), True), "agent": ((str,), True), "req": ((str, NULL), True),
                          "origin": ((str,), True), "clock": ((str,), True), "precision": ((str,), True),
                          "dur_us": ((int,), True), "outcome": ((str,), True)})
    check_enum(f, n, o, "outcome", OBS_OUTCOMES, True)
    check_enum(f, n, o, "precision", {"ns", "ms"}, True)
    check_enum(f, n, o, "origin", {"host", "guest"}, True)
    if "clock" in o:
        check_clock(f, n, o["clock"])
    if o.get("req") is not None and not REQ.match(str(o["req"])):
        f.add(n, "key", f"req {o['req']!r} is not `agent-N-K`")
    if o.get("precision") == "ns" and check_types(f, n, o, {"start_ns": ((int,), True), "end_ns": ((int,), True)}):
        if o["end_ns"] < o["start_ns"]:
            f.add(n, "duration", "end_ns before start_ns")
        elif isinstance(o.get("dur_us"), int) and abs(o["dur_us"] - (o["end_ns"] - o["start_ns"]) // 1000) > 1:
            f.add(n, "duration", f"dur_us {o['dur_us']} disagrees with the endpoints")
    scope = o.get("scope")
    guest_side = o.get("origin") == "guest" or str(o.get("clock", "")).startswith("guest:")
    if scope == "guest-caller":
        check_types(f, n, o, {"episode": ((int,), True), "index": ((int,), True), "retry": ((int,), True)})
        if o.get("origin") != "guest" or not str(o.get("clock", "")).startswith("guest:"):
            f.add(n, "scope", "guest-caller rows have origin guest and a guest clock")
    elif scope in ("host-edge", "gateway-attempt"):
        if guest_side:
            f.add(n, "scope", f"{scope} rows have origin host and the host clock")
        if scope == "gateway-attempt":
            check_types(f, n, o, {"call": ((int, NULL), True), "attempt": ((int,), True)})
            if o.get("call") is None and o.get("attempt") != 0:
                f.add(n, "key", "a pre-admission refusal has call null and attempt 0")
        elif o.get("outcome") != "unsent" and o.get("req") is None:
            f.add(n, "key", "a host-edge row needs `req`")


def obs_key(o: dict):
    scope = o.get("scope")
    if scope == "guest-caller":
        return (scope, o.get("agent"), o.get("episode"), o.get("op"), o.get("index"), o.get("retry"))
    if scope == "host-edge":
        return (scope, o.get("req"))
    return (scope, o.get("req"), o.get("call"), o.get("attempt"))


def check_counts(f: Findings, n: int, o: dict) -> None:
    check_enum(f, n, o, "scope", SCOPES, True)
    spec = {"rid": ((str,), True), "op": ((str,), True), "clock": ((str, NULL), True), "phase": ((str,), True),
            "t": ((int, NULL), True), "window_ms": ((int, NULL), True)}
    for s in STAGES:
        spec[s] = ((int, NULL), True)
    for s in PARTS:
        spec[s] = ((int,), True)
    if not check_types(f, n, o, spec):
        return
    if o["clock"] is not None:
        check_clock(f, n, o["clock"])
    parts = sum(o[s] for s in PARTS)
    if o["terminal"] is not None and parts != o["terminal"]:
        f.add(n, "counts", f"outcomes sum to {parts}, terminal is {o['terminal']}")
    final = o["window_ms"] is None
    if final:
        if o.get("final") is not True or o["t"] is not None or o["clock"] is not None:
            f.add(n, "counts", "a final line has window_ms, t and clock null and final: true")
        g = o.get
        if g("scheduled") is not None and g("offered") is not None and g("unsent") is not None \
                and g("scheduled") != g("offered") + g("unsent"):
            f.add(n, "counts", "final: scheduled != offered + unsent")
        if g("offered") is not None and g("terminal") is not None and g("inflight") is not None \
                and g("offered") != g("terminal") + g("inflight"):
            f.add(n, "counts", "final: offered != terminal + inflight")
        if g("sent") is not None and g("offered") is not None and g("sent") > g("offered"):
            f.add(n, "counts", "final: sent > offered")
        if g("response_delivered") is not None and g("terminal") is not None and g("response_delivered") > g("terminal"):
            f.add(n, "counts", "final: response_delivered > terminal")
    else:
        if o.get("final"):
            f.add(n, "counts", "a window line is not final")
        if o["inflight"] is not None:
            f.add(n, "counts", "inflight is null on a window line")
        if o["t"] is None or o["clock"] is None:
            f.add(n, "counts", "a window line has t and clock")


def check_observations(f: Findings, lines) -> None:
    seen_obs = set()
    seen_counts = set()
    for n, o, size in lines:
        if size > LINE_MAX:
            f.add(n, "line-max", f"{size} bytes, bound {LINE_MAX}")
        k = o.get("k")
        if k == "obs":
            derived_common(f, n, o, with_ev=False, with_recv=True)
            check_obs_fields(f, n, o)
            key = obs_key(o)
            if key in seen_obs:
                f.add(n, "key", f"duplicate observation {key}")
            seen_obs.add(key)
        elif k == "counts":
            check_counts(f, n, o)
            key = (o.get("scope"), o.get("op"), o.get("clock"), o.get("t"), o.get("window_ms"))
            if key in seen_counts:
                f.add(n, "key", f"duplicate counts line {key}")
            seen_counts.add(key)
        else:
            f.add(n, "enum", f"unknown line kind {k!r}")
        check_strings(f, n, o)


def check_marker(f: Findings, n: int, name: str, m) -> None:
    if m is None:
        return
    if not isinstance(m, dict):
        f.add(n, "marker", f"marker {name!r} is not a local {{clock, mono_ns, src, t_host, uncertainty_ms}} object")
        return
    if check_types(f, n, m, {"clock": ((str,), True), "mono_ns": ((int,), True), "src": ((dict,), True),
                             "t_host": ((int, NULL), True), "uncertainty_ms": ((int, float, NULL), True)}, "marker"):
        check_clock(f, n, m["clock"])
        check_src(f, n, m["src"])
        if (m["t_host"] is None) != (m["uncertainty_ms"] is None):
            f.add(n, "marker", f"marker {name!r}: t_host and uncertainty_ms are both set or both null")


def check_entity_fields(f: Findings, n: int, o: dict, derived: bool) -> None:
    ok = check_types(f, n, o, {"entity": ((str,), True), "incarnation": ((int,), True), "role": ((str,), True),
                               "owner": ((dict, NULL), True), "accounting": ((dict,), True),
                               "vm": ((str, NULL), True), "agent": ((str, NULL), True),
                               "episode": ((int, NULL), True), "process": ((dict, NULL), True),
                               "quotas": ((dict,), True), "host_memory_limit_bytes": ((int, NULL), True),
                               "clock": ((str,), True), "markers": ((dict,), True), "markers_na": ((list,), True),
                               "state": ((str,), True)})
    if "incarnation" not in o:
        f.add(n, "incarnation", "entity without `incarnation`")
    if not ok:
        return
    if not ENTITY.match(o["entity"]) or o["role"] != o["entity"].split(":")[0]:
        f.add(n, "key", f"entity {o['entity']!r} is not `<role>[:<name>]` with role {o['role']!r}")
    check_ref(f, n, o["owner"], "owner")
    acc = o["accounting"]
    check_enum(f, n, acc, "scope", ACCOUNTING_SCOPES, True)
    if "shared_with" in acc:
        check_ref(f, n, acc["shared_with"], "accounting.shared_with")
    if acc.get("scope") in ("thread", "task") and acc.get("shared_with") is None:
        f.add(n, "incarnation", "a thread or task entity names the owner it shares accounting with")
    if o["process"] is not None:
        check_types(f, n, o["process"], {"pid": ((int,), True), "start_id": ((str,), True), "name": ((str,), True)})
    check_clock(f, n, o["clock"])
    check_enum(f, n, o, "state", STATES, True)
    unknown = set(o["markers"]) - MARKERS
    if unknown:
        f.add(n, "enum", f"unknown markers {sorted(unknown)}")
    for name, m in o["markers"].items():
        check_marker(f, n, name, m)
    for m in o["markers_na"]:
        if m not in MARKERS:
            f.add(n, "enum", f"unknown marker {m!r} in markers_na")
        elif o["markers"].get(m) is not None:
            f.add(n, "enum", f"marker {m!r} is both not applicable and set")
    if derived:
        check_src(f, n, o.get("src"))


def check_entities(f: Findings, d: dict) -> None:
    if d.get("schema") != SCHEMAS["entities"]:
        f.add(1, "schema", f"schema {d.get('schema')!r}, expected {SCHEMAS['entities']}")
    check_types(f, 1, d, {"rid": ((str,), True), "ev": ((int,), True), "entities": ((list,), True)})
    seen = set()
    for i, e in enumerate(d.get("entities", []), 1):
        if not isinstance(e, dict):
            f.add(i, "key", "entity entry is not an object")
            continue
        check_entity_fields(f, i, e, derived=True)
        key = (e.get("entity"), e.get("incarnation"))
        if key in seen:
            f.add(i, "key", f"duplicate entity {key}")
        seen.add(key)
        check_strings(f, i, e)


def check_span_fields(f: Findings, n: int, o: dict) -> None:
    check_types(f, n, o, {"trace_id": ((str,), True), "span_id": ((str,), True), "parent_id": ((str, NULL), True),
                          "entity": ((str,), True), "incarnation": ((int,), True), "op": ((str,), True),
                          "clock": ((str,), True), "start_ns": ((int,), True), "end_ns": ((int,), True),
                          "origin": ((str,), True), "outcome": ((str,), True), "trace_sampled": ((bool,), True)})
    if "incarnation" not in o:
        f.add(n, "incarnation", "span without `incarnation`")
    check_hex(f, n, o, "trace_id", HEX32)
    check_hex(f, n, o, "span_id", HEX16)
    check_hex(f, n, o, "parent_id", HEX16, nullable=True)
    check_enum(f, n, o, "outcome", OUTCOMES, True)
    check_enum(f, n, o, "origin", {"host", "guest"}, True)
    if "clock" in o:
        check_clock(f, n, o["clock"])
    if o.get("origin") == "guest" and not str(o.get("clock", "")).startswith("guest:"):
        f.add(n, "clock", "a guest span has a guest clock domain")
    if isinstance(o.get("start_ns"), int) and isinstance(o.get("end_ns"), int) and o["end_ns"] < o["start_ns"]:
        f.add(n, "duration", "end_ns before start_ns")
    for link in o.get("links", []) or []:
        if not isinstance(link, dict):
            f.add(n, "key", "link is not an object")
            continue
        check_hex(f, n, link, "trace_id", HEX32)
        check_hex(f, n, link, "span_id", HEX16)
        check_enum(f, n, link, "kind", LINK_KINDS, True)
    attrs = o.get("attrs")
    if attrs is not None and (not isinstance(attrs, dict) or len(attrs) > 8):
        f.add(n, "key", "`attrs` is an object of at most 8 keys")


def check_spans(f: Findings, lines) -> None:
    seen = set()
    for n, o, size in lines:
        if size > LINE_MAX:
            f.add(n, "line-max", f"{size} bytes, bound {LINE_MAX}")
        derived_common(f, n, o, with_ev=False)
        check_span_fields(f, n, o)
        key = (o.get("trace_id"), o.get("span_id"))
        if key in seen:
            f.add(n, "key", f"duplicate span {key}")
        seen.add(key)
        check_strings(f, n, o)


def check_coverage(f: Findings, d: dict) -> None:
    if d.get("schema") != SCHEMAS["coverage"]:
        f.add(1, "schema", f"schema {d.get('schema')!r}, expected {SCHEMAS['coverage']}")
    check_types(f, 1, d, {"rid": ((str,), True), "ev": ((int,), True), "sealed": ((bool,), True),
                          "partial": ((bool,), True), "schemas": ((dict,), True), "caps": ((dict,), True),
                          "ops": ((list,), True), "sources": ((list,), True), "samples": ((dict,), True),
                          "spans": ((dict,), True), "observations": ((dict,), True), "entities": ((dict,), True),
                          "decisions": ((dict, NULL), True), "clocks": ((list,), True), "trial": ((dict, NULL), True)})
    for i, s in enumerate(d.get("sources", []), 1):
        if check_types(f, i, s, {"name": ((str,), True), "expected": ((bool,), True), "present": ((bool,), True),
                                 "segments": ((list,), True)}):
            for seg in s["segments"]:
                if check_types(f, i, seg, {"incarnation": ((int,), True), "header_ok": ((bool,), True),
                                           "lines": ((int,), True), "truncated": ((bool,), True),
                                           "lost_unknown": ((bool,), True), "queued_unwritten": ((int, NULL), True),
                                           "drops": ((list,), True)}, "incarnation"):
                    for dr in seg["drops"]:
                        if check_types(f, i, dr, {"seq": ((int,), True), "lost": ((int,), True),
                                                  "from_mono_ns": ((int, NULL), True), "to_mono_ns": ((int,), True),
                                                  "localized": ((bool,), True)}) \
                                and dr["localized"] != (dr["from_mono_ns"] is not None):
                            f.add(i, "enum", "a drop is localized exactly when from_mono_ns is set")
    for i, c in enumerate(d.get("clocks", []), 1):
        if check_types(f, i, c, {"id": ((str,), True), "mappings": ((list,), True)}):
            check_clock(f, i, c["id"])
            last: dict[tuple, tuple] = {}
            for m in c["mappings"]:
                if not check_types(f, i, m, {"file": ((str,), True), "incarnation": ((int,), True),
                                             "from_seq": ((int,), True), "to_seq": ((int, NULL), True),
                                             "wall_ms": ((int,), True), "mono_ns": ((int,), True),
                                             "method": ((str,), True), "src": ((dict,), True)}, "mapping"):
                    continue
                line = {"method": m["method"]}
                for k, src_k in (("offset_ms", "offset_to_host_ms"), ("uncertainty_ms", "uncertainty_ms")):
                    if src_k in m:
                        line[k] = m[src_k]
                check_clock_line(f, i, line, "mapping")
                check_src(f, i, m["src"])
                if m["to_seq"] is not None and m["to_seq"] < m["from_seq"]:
                    f.add(i, "mapping", f"range {m['from_seq']}..{m['to_seq']} runs backwards")
                seg = (c["id"], m["file"], m["incarnation"])
                prev = last.get(seg)
                if prev is not None and (prev[1] is None or prev[1] >= m["from_seq"]):
                    f.add(i, "mapping", f"ranges of {m['file']}#{m['incarnation']} overlap or are out of order at seq {m['from_seq']}")
                last[seg] = (m["from_seq"], m["to_seq"])
    for scope in d.get("observations", {}).get("scopes", {}):
        if scope not in SCOPES:
            f.add(1, "scope", f"unknown scope {scope!r} in coverage.observations")
    check_strings(f, 1, d)


def check_recipe(f: Findings, n: int, o: dict) -> None:
    """§9.2 `request_recipe`: a fixed verdict and code, never request text."""
    r = o["request_recipe"]
    if not check_types(f, n, r, {"descriptor_sha256": ((str,), True), "verdict": ((str,), True),
                                 "why": ((str, NULL), True)}, "recipe"):
        return
    if not DIGEST.match(r["descriptor_sha256"]):
        f.add(n, "recipe", "`descriptor_sha256` is not sha256:<64 hex>")
    if r["verdict"] not in VERDICTS:
        f.add(n, "recipe", f"verdict {r['verdict']!r} not in {sorted(VERDICTS)}")
    elif (r["why"] is None) != (r["verdict"] == "match") or (r["why"] is not None and RECIPE_WHY.get(r["why"]) != r["verdict"]):
        f.add(n, "recipe", f"verdict {r['verdict']!r} with why {r['why']!r}; why is null exactly for match, else a fixed code of that verdict")
    if o["call"] is None and r["verdict"] != "unavailable":
        f.add(n, "recipe", "a pre-admission refusal has no post-policy request: verdict unavailable")


def check_observed(f: Findings, n: int, name: str, v, allowed) -> str | None:
    """One observed field: `{state, value}`, a value only in state `value`, from the agreed enum or range."""
    if not isinstance(v, dict) or set(v) != {"state", "value"}:
        f.add(n, "profile", f"`{name}` is not a {{state, value}} object")
        return None
    state, value = v["state"], v["value"]
    if state not in FIELD_STATES:
        f.add(n, "profile", f"`{name}.state` {state!r} not in {sorted(FIELD_STATES)}")
        return None
    if state != "value":
        if value is not None:
            f.add(n, "profile", f"`{name}` in state {state} carries a value; missing is never zero")
        return state
    if allowed is int:
        if type(value) is not int or not 0 <= value <= MAX_SAFE_INT:
            f.add(n, "profile", f"`{name}.value` {value!r} is not an exact integer from 0 to 2^53-1")
    elif value not in allowed:
        f.add(n, "profile", f"`{name}.value` {value!r} not in {sorted(allowed)}")
    return state


def check_profile(f: Findings, n: int, o: dict) -> None:
    """§9.2 `response_profile`: field states, the verdict they imply, and the shared stage's precedence."""
    p = o["response_profile"]
    if not check_types(f, n, p, {"id": ((str,), True), "verdict": ((str,), True), "why": ((str, NULL), True),
                                 "served_tier": ((dict,), True), "reasoning_tokens": ((dict,), True),
                                 "effort_echo": ((dict,), True)}, "profile"):
        return
    if p["id"] != ECHO_PROFILE:
        f.add(n, "schema", f"profile {p['id']!r}, expected {ECHO_PROFILE}")
    tier = check_observed(f, n, "served_tier", p["served_tier"], SERVED_TIERS)
    count = check_observed(f, n, "reasoning_tokens", p["reasoning_tokens"], int)
    effort = check_observed(f, n, "effort_echo", p["effort_echo"], EFFORTS)
    states = (tier, count, effort)
    verdict = p["verdict"]
    if verdict not in VERDICTS:
        f.add(n, "profile", f"verdict {verdict!r} not in {sorted(VERDICTS)}")
        return
    if verdict == "unavailable":
        if any(s not in (None, "unavailable") for s in states):
            f.add(n, "profile", "an unavailable profile has every field unavailable")
        if p["why"] not in STAGE_WHY or p["why"] != o.get("why") or o["valid"]:
            f.add(n, "profile", "an unavailable profile carries the row's own shared-stage `why`")
        return
    if "unavailable" in states:
        f.add(n, "profile", "a field is unavailable only when the whole profile is")
    if o["capture"] != "complete":
        f.add(n, "profile", f"capture {o['capture']} has no trusted envelope: verdict unavailable")
    if o.get("why") in STAGE_ONLY_WHY:
        f.add(n, "profile", f"why {o['why']} fails the shared stage: verdict unavailable")
    matches = (p["served_tier"] == {"state": "value", "value": "default"}
               and p["reasoning_tokens"] == {"state": "value", "value": 0}
               and type(p["reasoning_tokens"]["value"]) is int
               and p["effort_echo"] in ({"state": "missing", "value": None}, {"state": "value", "value": "none"}))
    if (verdict == "match") != matches:
        f.add(n, "profile", f"verdict {verdict} disagrees with the fields; match is default tier, integer 0, effort missing or none")
    if p["why"] != (None if verdict == "match" else "model-profile"):
        f.add(n, "profile", f"why {p['why']!r}; null for match, model-profile for mismatch")


def check_decisions(f: Findings, lines) -> None:
    if not lines or lines[0][1].get("k") != "decisions":
        f.add(1, "header", "first line is not a decisions header")
    seen = set()
    pinned: set[bool] = set()
    descriptors: set[str] = set()
    for n, o, size in lines:
        if o.get("k") == "decisions":
            check_types(f, n, o, {"v": ((int,), True), "rid": ((str,), True), "caps": ((dict,), True)}, "header")
            continue
        if o.get("k") == "stopped":
            check_types(f, n, o, {"why": ((str,), True), "t": ((int,), True)})
            continue
        if size > DECISION_MAX + 1024:
            f.add(n, "line-max", f"{size} bytes, bound {DECISION_MAX + 1024}")
        ok = check_types(f, n, o, {"rid": ((str,), True), "agent": ((str,), True), "episode": ((int,), True),
                                   "index": ((int,), True), "retry": ((int,), True), "claimed": ((dict,), True),
                                   "req": ((str,), True), "call": ((int, NULL), True), "attempt": ((int,), True),
                                   "t": ((int,), True), "capture": ((str,), True), "downstream": ((str,), True),
                                   "decoder": ((str,), True),
                                   "requested_model": ((str,), True), "served_model": ((str, NULL), True),
                                   "decision": ((dict, NULL), True), "valid": ((bool,), True), "hash": ((str,), True),
                                   "bytes": ((int,), True), "src": ((dict,), True)})
        if not ok:
            continue
        if not AGENT.match(o["agent"]) or not REQ.match(o["req"]):
            f.add(n, "key", "agent or req spelling")
        check_enum(f, n, o, "downstream", DOWNSTREAM, True)
        check_enum(f, n, o, "capture", CAPTURE, True)
        if (o.get("why") == "transport") != (o.get("capture") == "interrupted"):
            f.add(n, "capture", "why transport and capture interrupted go together")
        if o.get("capture") == "interrupted" and o["valid"]:
            f.add(n, "capture", "an interrupted attempt is never valid")
        if o.get("capture") == "none" and o["bytes"] != 0:
            f.add(n, "capture", "capture none has no bytes")
        if o["decoder"] != DECODER:
            f.add(n, "schema", f"decoder {o['decoder']!r}, expected {DECODER}")
        if o["call"] is None and o["attempt"] != 0:
            f.add(n, "key", "a pre-admission refusal has call null and attempt 0")
        if not o["valid"]:
            if o.get("why") not in WHY:
                f.add(n, "key", "an invalid decision names a known `why`")
            if o["decision"] is not None:
                f.add(n, "decoder", "an invalid decision carries decision null")
        else:
            if "why" in o:
                f.add(n, "key", "a valid decision has no `why`")
            if o["served_model"] is None:
                f.add(n, "decoder", "a valid decision names the served model")
            dec = o["decision"]
            order = dec.get("order") if isinstance(dec, dict) else None
            if not isinstance(dec, dict) or set(dec) != {"order"} or not isinstance(order, list) \
                    or len(order) != 10 or any(type(x) is not int for x in order) or sorted(order) != list(range(10)):
                f.add(n, "decoder", "valid: true with a decision that is not a permutation of 0 to 9 as exact integers")
        for k in ("episode", "index", "retry"):
            if o["claimed"].get(k) != o[k]:
                f.add(n, "claimed", f"claimed.{k} {o['claimed'].get(k)!r} differs from the row's {o[k]!r}")
        if not DIGEST.match(o["hash"]):
            f.add(n, "hex-id", "`hash` is not sha256:<64 hex>")
        if o["decision"] is not None and len(json.dumps(o["decision"], separators=(",", ":")).encode()) > DECISION_MAX:
            f.add(n, "line-max", "`decision` over decision.max_bytes")
        check_src(f, n, o["src"])
        if "line" not in o["src"]:
            f.add(n, "src", "a decision points at an exact line")
        has = ("request_recipe" in o, "response_profile" in o)
        if has[0] != has[1]:
            f.add(n, "profile", "request_recipe and response_profile come together")
        pinned.add(has[0] or has[1])
        if has[0]:
            check_recipe(f, n, o)
            if isinstance(o["request_recipe"], dict):
                descriptors.add(o["request_recipe"].get("descriptor_sha256"))
        if has[1]:
            check_profile(f, n, o)
        key = (o["agent"], o["episode"], o["index"], o["retry"], o["attempt"])
        if key in seen:
            f.add(n, "key", f"duplicate decision {key}")
        seen.add(key)
        check_strings(f, n, o)
    if len(pinned) > 1:
        f.add(1, "profile", "a pinned trial gives every attempt row both profile objects; an unpinned one gives none")
    if len(descriptors) > 1:
        f.add(1, "recipe", "every row names the one admitted descriptor")


def check_descriptor(f: Findings, dec: dict) -> None:
    """§9.2: `profile`, `descriptor` and `descriptor_sha256` together, the digest reproducible from the sealed
    descriptor's canonical bytes (sorted keys, no whitespace, ASCII escapes). Whether the descriptor is the right
    recipe is the performance work's strict validation, not this checker's."""
    keys = [k in dec for k in ("profile", "descriptor", "descriptor_sha256")]
    if not any(keys):
        return
    if not all(keys):
        f.add(1, "recipe", "admitted.decision pins profile, descriptor and descriptor_sha256 together")
        return
    if dec["profile"] != ECHO_PROFILE:
        f.add(1, "schema", f"profile {dec['profile']!r}, expected {ECHO_PROFILE}")
    if not isinstance(dec["descriptor"], dict):
        f.add(1, "recipe", "descriptor is the canonical --describe object")
        return
    canon = json.dumps(dec["descriptor"], sort_keys=True, separators=(",", ":"), ensure_ascii=True).encode("ascii")
    if len(canon) > DESCRIPTOR_MAX:
        f.add(1, "line-max", f"descriptor is {len(canon)} canonical bytes, bound {DESCRIPTOR_MAX}")
    if dec["descriptor_sha256"] != "sha256:" + hashlib.sha256(canon).hexdigest():
        f.add(1, "recipe", "descriptor_sha256 is not the sha256 of the descriptor's canonical bytes")


def check_benchmark(f: Findings, d: dict) -> None:
    if d.get("schema") != SCHEMAS["benchmark"]:
        f.add(1, "schema", f"schema {d.get('schema')!r}, expected {SCHEMAS['benchmark']}")
    check_types(f, 1, d, {"campaign": ((str,), True), "trial": ((str,), True), "role": ((str,), True),
                          "execution": ((dict,), True), "pins": ((dict,), True)})
    check_enum(f, 1, d, "role", ROLES, True)
    ex = d.get("execution")
    if isinstance(ex, dict):
        if not isinstance(ex.get("schema"), str):
            f.add(1, "schema", "execution carries its own schema string")
        if len(json.dumps(ex).encode()) > 65536:
            f.add(1, "line-max", "execution over 64 KiB")
    adm = d.get("admitted")
    if adm is not None:
        if check_types(f, 1, adm, {"decision": ((dict,), True), "scored": ((dict,), True), "bounds": ((dict,), True),
                                   "inventory": ((dict,), True)}):
            if check_types(f, 1, adm["decision"], {"decoder": ((str,), True), "requested_model": ((str,), True),
                                                   "served_model": ((str,), True),
                                                   "max_decision_bytes": ((int,), True)}):
                if adm["decision"]["decoder"] != DECODER:
                    f.add(1, "schema", f"decoder {adm['decision']['decoder']!r}, expected {DECODER}")
                if not 1 <= adm["decision"]["max_decision_bytes"] <= 4096:
                    f.add(1, "line-max", "max_decision_bytes is 1 to 4,096; the 1 MiB raw bound is never a pin")
                check_descriptor(f, adm["decision"])
            if check_types(f, 1, adm["bounds"], {"workload": ((dict,), True), "retries": ((dict,), True),
                                                 "auxiliary": ((dict,), True), "root_probes": ((int,), True),
                                                 "observations": ((dict,), True)}):
                for scope in adm["bounds"]["observations"]:
                    if scope not in SCOPES:
                        f.add(1, "scope", f"unknown scope {scope!r} in admitted.bounds.observations")
            for e in adm["inventory"].get("entities", []):
                check_ref(f, 1, e, "inventory entity")
                for m in e.get("markers", []) if isinstance(e, dict) else []:
                    if m not in MARKERS:
                        f.add(1, "enum", f"unknown marker {m!r} in inventory")
    check_strings(f, 1, d)


# ---- driver ----

def exact_int(text: str) -> int:
    """`-0` is not an exact integer: a reader would see 0 where the producer wrote something else."""
    if text == "-0":
        raise ValueError("negative zero is not an exact integer")
    return int(text)


def check_file(path: Path) -> list[tuple[str, str]]:
    f = Findings(str(path))
    kind = kind_of(path)
    raw = path.read_bytes()
    if kind in ("entities", "coverage", "benchmark"):
        if len(raw) > (256 << 10):
            f.add(1, "line-max", f"document is {len(raw)} bytes, bound 262144")
        try:
            d = json.loads(raw, parse_int=exact_int)
        except ValueError as e:
            f.add(1, "json", str(e))
            return f.out
        if not isinstance(d, dict):
            f.add(1, "json", "document is not an object")
            return f.out
        {"entities": check_entities, "coverage": check_coverage, "benchmark": check_benchmark}[kind](f, d)
        return f.out
    lines: list[tuple[int, dict, int]] = []
    for n, line in enumerate(raw.split(b"\n"), 1):
        if not line:
            continue
        try:
            o = json.loads(line, parse_int=exact_int)
        except ValueError as e:
            f.add(n, "json", str(e))
            continue
        if not isinstance(o, dict):
            f.add(n, "json", "line is not an object")
            continue
        lines.append((n, o, len(line)))
    {"diag": check_diag, "samples": check_samples, "observations": check_observations, "spans": check_spans,
     "decisions": check_decisions}[kind](f, lines)
    return f.out


def main(argv: list[str]) -> int:
    if argv:
        findings = [msg for a in argv for _, msg in check_file(Path(a))]
        print("\n".join(findings) if findings else f"{len(argv)} file(s), no findings")
        return 1 if findings else 0
    index = json.loads((HERE / "index.json").read_text())
    failures = 0
    decoder = load_decoder((HERE / index["decoder"]).resolve())
    corpus = (HERE / index["corpus"]).resolve()
    corpus_failures = run_corpus(decoder, corpus)
    cases = sum(1 for line in corpus.read_bytes().splitlines() if line)
    if corpus_failures:
        failures += 1
        print(f"FAIL decoder corpus {corpus.name}: {len(corpus_failures)} of {cases} cases disagree")
        print("\n".join("  " + m for m in corpus_failures[:10]))
    else:
        print(f"ok   decoder corpus {corpus.name}: {cases} cases, {decoder.DECODER}")
    for name in index["valid"]:
        found = check_file(HERE / "valid" / name)
        if found:
            failures += 1
            print(f"FAIL valid/{name}: expected no finding")
            print("\n".join("  " + m for _, m in found))
        else:
            print(f"ok   valid/{name}")
    for name, rule in index["invalid"].items():
        found = check_file(HERE / "invalid" / name)
        if any(r == rule for r, _ in found):
            print(f"ok   invalid/{name}: {rule}")
        else:
            failures += 1
            print(f"FAIL invalid/{name}: expected a `{rule}` finding, got "
                  + (", ".join(sorted({r for r, _ in found})) or "none"))
    print(f"{len(index['valid'])} valid, {len(index['invalid'])} invalid, {cases} decoder cases, {failures} failure(s)")
    return 1 if failures else 0


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
