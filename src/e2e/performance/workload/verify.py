"""Exact-work checks against retained world/gateway records, never guest stdout.

This is a workload check, not the PF-06 performance eligibility or security verifier.
The temporary model-order adapter needs full gateway bodies. A14 decision evidence will
replace it for the baseline that disables optional body recording.
"""

from __future__ import annotations

import json
from collections import Counter, defaultdict
from pathlib import Path
import sys

sys.path.insert(0, str(Path(__file__).resolve().parents[2]))
from performance.contract.recipe import canonical, expected_request  # noqa: E402
from performance.contract.responses_decoder import check_echo_profile, DecodeError, EchoProfileError  # noqa: E402


class WorkloadError(ValueError):
    pass


def _unique(pairs):
    out = {}
    for key, value in pairs:
        if key in out:
            raise WorkloadError(f"duplicate JSON key: {key}")
        out[key] = value
    return out


def _read(path: Path, lines=False):
    if path.stat().st_size > 128 * 1024 * 1024:
        raise WorkloadError(f"input exceeds fixture reader bound: {path.name}")
    raw = path.read_text()
    if lines:
        return [json.loads(line, object_pairs_hook=_unique) for line in raw.splitlines() if line.strip()]
    return json.loads(raw, object_pairs_hook=_unique)


def _require(ok, reason):
    if not ok:
        raise WorkloadError(reason)


def _ids(rows, key):
    ids = [row[key] for row in rows]
    _require(len(ids) == len(set(ids)), f"duplicate {key} record")


def _claim(meta, key, lower, upper):
    value = meta.get(key)
    _require(type(value) is str and value in {str(n) for n in range(lower, upper + 1)},
             f"invalid canonical {key} claim")
    return int(value)


def _order(response):
    if not isinstance(response, dict) or response.get("status") != "completed":
        return None
    texts = []
    for row in response.get("output", []):
        if row.get("type") == "reasoning":
            continue
        if row.get("type") != "message":
            return None
        for part in row.get("content", []):
            if part.get("type") != "output_text" or not isinstance(part.get("text"), str):
                return None
            texts.append(part["text"])
    if len(texts) != 1:
        return None
    try:
        value = json.loads(texts[0], object_pairs_hook=_unique)
    except ValueError:
        return None
    if not isinstance(value, dict) or set(value) != {"order"}:
        return None
    order = value["order"]
    if not isinstance(order, list) or any(type(n) is not int for n in order):
        return None
    return order if sorted(order) == list(range(10)) else None


def verify_run(run_dir: Path, agents: int = 100, *, expected_model: str) -> dict:
    """Require exact accepted work, message routing and model order in a finished run.

    expected_model comes from the caller's independently pinned execution manifest or fixture configuration, never
    from the evidence being checked. Raises WorkloadError (or a malformed/missing-file
    error). Native readiness, episodes, request latencies and A14 coverage are separate gates.
    """
    _require(type(agents) is int and 2 <= agents <= 100, "expected 2..100 agents")
    _require(isinstance(expected_model, str) and 0 < len(expected_model) <= 128,
             "an externally pinned expected model is required")
    inputs = _read(run_dir / "inputs.jsonl", True)
    events = _read(run_dir / "events.jsonl", True)
    spend = _read(run_dir / "spend.jsonl", True)
    bodies = _read(run_dir / "bodies.jsonl", True)
    final = _read(run_dir / "final.json")
    replay = _read(run_dir / "replay.json")
    ledger = _read(run_dir / "ledger-detail.json")
    _require(replay.get("match") is True, "world replay did not match")
    _require(ledger.get("complete") is True and ledger.get("heldReservations") == 0,
             "gateway accounting is incomplete")
    _require(final.get("task") == "echo" and final.get("state") == "closed", "not a finished Echo run")
    _ids(inputs, "seq")
    _ids(events, "n")
    names = {f"agent-{n}" for n in range(1, agents + 1)}
    pings = defaultdict(list)
    messages = []
    for row in inputs:
        if row["k"] != "act":
            continue
        actor, body = row["agent"], row["body"]
        _require(actor in names, "action from unexpected agent")
        if body.get("a") == "ping":
            _require(set(body) == {"a", "x"} and type(body["x"]) is int, "invalid task action")
            pings[actor].append((row["seq"], body["x"]))
        elif body.get("a") == "say":
            _require(set(body) == {"a", "to", "text"}, "invalid message action")
            messages.append((row["seq"], actor, body["to"], body["text"]))
        else:
            raise WorkloadError("unexpected task action")
    expected_messages = set()
    for agent in range(1, agents + 1):
        name = f"agent-{agent}"
        got = [item for _, item in pings[name]]
        expected = set(range((agent - 1) * 300, agent * 300))
        _require(len(got) == 300 and set(got) == expected, f"missing or duplicated work: {name}")
        for episode in range(1, 4):
            for ordinal in (1, 2):
                expected_messages.add((name, "public", f"perf-a{agent}-e{episode}-broadcast-{ordinal}"))
                recipient = agent % agents + 1 if ordinal == 1 else (agent + agents - 2) % agents + 1
                expected_messages.add((name, f"agent-{recipient}", f"perf-a{agent}-e{episode}-direct-{ordinal}"))
    got_messages = [(actor, to, text) for _, actor, to, text in messages]
    _require(len(got_messages) == agents * 12 and set(got_messages) == expected_messages,
             "missing, duplicated or misrouted messages")
    lifecycle = Counter()
    for event in events:
        kind, data = event["kind"], event["data"]
        if kind == "task.ping" or (kind == "task.post" and data.get("type") == "msg"):
            continue
        if kind == "score":
            _require(event["actor"] in names, "score from unexpected agent")
            continue
        _require(kind == "task.post" and data.get("type") in ("open", "close") and
                 event["actor"] == "arena", "unexpected Echo event")
        lifecycle[data["type"]] += 1
    _require(lifecycle == {"open": 1, "close": 1}, "wrong Echo lifecycle event census")
    task_events = [e for e in events if e["kind"] == "task.ping" or (e["kind"] == "task.post" and e["data"].get("type") == "msg")]
    accepted = {}
    for event in task_events:
        _require(event["seq"] not in accepted, "duplicate task acknowledgement")
        accepted[event["seq"]] = event
    _require(set(accepted) == {seq for rows in pings.values() for seq, _ in rows} | {r[0] for r in messages},
             "task input/event coverage differs")
    for actor, rows in pings.items():
        for seq, x in rows:
            event = accepted[seq]
            _require(event["actor"] == actor and event["kind"] == "task.ping" and
                     event["data"].get("x") == x, "accepted ping differs from input")
    for seq, actor, to, text in messages:
        event = accepted[seq]
        expected_to = sorted(names - {actor}) if to == "public" else [to]
        recorded_to = event["data"].get("to")
        matches = sorted(recorded_to) == expected_to if isinstance(recorded_to, list) else recorded_to == {"count": len(expected_to)}
        _require(event["actor"] == actor and event["data"].get("text") == text and matches,
                 "accepted message recipients differ")
    for field, expected in (("actionsUsed", 300), ("actionsRefused", 0), ("messagesSent", 12),
                            ("messagesDelivered", 6 * agents), ("messagesEvicted", 0)):
        _require(final.get(field) == dict.fromkeys(names, expected), f"wrong final {field}")
    _require(final.get("task_final", {}).get("pings") == agents * 300, "wrong final ping count")

    calls = [s for s in spend if s.get("route") == "/v1/responses" and s.get("call") is not None]
    _ids(calls, "call")
    _ids(calls, "request")
    _ids(bodies, "call")
    _require(all(type(c["call"]) is int and c["call"] > 0 for c in calls), "invalid gateway call number")
    _require(len(calls) == len(bodies) == ledger.get("calls"), "gateway call/body coverage differs")
    booked = {c["call"]: c for c in calls}
    orders = {}
    attempts = Counter()
    sequences = defaultdict(list)
    for body in bodies:
        call = booked.get(body["call"])
        _require(call is not None and call["agent"] == body["agent"], "body has no matching gateway call")
        _require(isinstance(call.get("request"), str) and bool(call["request"]) and
                 call["request"] == body.get("request"), "gateway request identity differs")
        _require(call.get("route") == body.get("route") == "/v1/responses", "gateway route differs")
        _require(call.get("model") == body.get("model") == expected_model, "gateway model differs from pin")
        _require(body.get("truncated") == {"request": False, "response": False}, "truncated model evidence")
        _require(body.get("status") == 200 and call.get("status") == 200, "model HTTP call failed")
        request, response = body["requestBody"], body["responseBody"]
        meta = request.get("metadata", {})
        actor = body["agent"].rsplit("/", 1)[-1]
        _require(actor in names and meta.get("agent") == actor and meta.get("fixture") == "openswarm-perf-echo-v1",
                 "model decision identity differs")
        episode = _claim(meta, "episode", 1, 3)
        decision = _claim(meta, "index", 1, 10)
        retry = _claim(meta, "retry", 0, 11)
        _require(canonical(request) == canonical(expected_request(expected_model, int(actor.removeprefix("agent-")),
                                                                 episode, decision, retry)), "request recipe differs")
        try:
            check_echo_profile(canonical(response))
        except (DecodeError, EchoProfileError):
            raise WorkloadError("returned model profile differs or is missing") from None
        attempts[(actor, episode)] += 1
        _require(response.get("model") == request.get("model") == expected_model, "unplanned served model")
        order = _order(response)
        sequences[(actor, episode)].append((call["call"], decision, retry, order is not None))
        if order is not None:
            key = actor, episode, decision
            _require(key not in orders, "duplicate valid model decision")
            orders[key] = order
    _require(len(orders) == agents * 30, "missing valid model decisions")
    _require(len(attempts) == agents * 3 and all(n <= 12 for n in attempts.values()), "attempt cap exceeded")
    for rows in sequences.values():
        index, retry = 1, 0
        # Ledger call order supplies admission order; completion-file order may
        # interleave agents. Each rejected decision consumes one logical retry.
        for _, claimed_index, claimed_retry, valid in sorted(rows):
            _require((claimed_index, claimed_retry) == (index, retry),
                     "model logical index/retry sequence differs")
            if valid:
                index, retry = index + 1, 0
            else:
                retry += 1
        _require((index, retry) == (11, 0), "incomplete model logical sequence")
    for actor, rows in pings.items():
        agent = int(actor.removeprefix("agent-"))
        expected_order = []
        for episode in range(1, 4):
            for decision in range(1, 11):
                base = (((agent - 1) * 3 + episode - 1) * 10 + decision - 1) * 10
                expected_order.extend(base + item for item in orders[(actor, episode, decision)])
        _require([item for _, item in rows] == expected_order, f"actions do not follow model order: {actor}")
    return {
        "workload": "openswarm-perf-echo-v1", "agents": agents,
        "logicalDecisions": len(orders), "upstreamAttempts": len(calls),
        "taskActions": agents * 300, "messages": agents * 12, "deliveries": agents * agents * 6,
        "exactWork": True, "modelOrderProven": True, "replayMatch": True,
        "nativeEpisodeFactsChecked": False, "parkSpansChecked": False,
        "performanceEligible": False,
        "scope": "world/gateway records only; native facts and A14 observations remain separate gates",
    }
