#!/usr/bin/env python3
"""Read-only acceptance audit of a completed native CLI evidence export.

This supplements the typed native/Witness validators. Kernel absence and service
cleanup are a separate fresh worker observation, never inferred from this export.
"""
import argparse
import collections
import hashlib
import json
import re
from pathlib import Path


def require(ok, why):
    if not ok:
        raise ValueError(why)


def pairs(items):
    result = {}
    for key, value in items:
        require(key not in result, "duplicate JSON field: " + key)
        result[key] = value
    return result


def read(path, limit=128 * 1024):
    data = path.read_bytes()
    require(len(data) <= limit, "file exceeds bound: " + str(path))
    return json.loads(data, object_pairs_hook=pairs)


def sha(path):
    return "sha256:" + hashlib.sha256(path.read_bytes()).hexdigest()


def lines(path):
    data = path.read_bytes()
    require(len(data) <= 128 * 1024 * 1024, "log exceeds bound")
    require(not data or data.endswith(b"\n"), "unterminated record")
    result = []
    for line in data.splitlines():
        require(0 < len(line) <= 1024 * 1024, "invalid record line length")
        result.append(json.loads(line, object_pairs_hook=pairs))
    return result


def world_agent_names(guests):
    # Native edge participants are local/agent-N; AgentEndpoint::agent maps that
    # exact local prefix to the registered short world name before recording.
    names = []
    for guest in guests:
        if guest["role"] != "agent":
            continue
        full = guest["participant"]
        require(full.startswith("local/"), "unexpected native participant namespace")
        short = full.removeprefix("local/")
        require(short and "/" not in short, "invalid native short agent identity")
        names.append(short)
    require(len(set(names)) == len(names), "duplicate world agent identity")
    return set(names)


def start_timings(facts, selected):
    """Per role and stage, the guests' own `timing` facts (boot, ready, ...): count, min, median and max ms. A record
    for start-up work, not a check."""
    stages = collections.defaultdict(list)
    for handle, fs in facts.items():
        role = selected[handle]["role"]
        for f in fs:
            if f.get("k") == "timing":
                stages[f"{role}/{f['phase']}"].append(f["ms"])
    return {k: {"count": len(v), "min": min(v), "median": sorted(v)[len(v) // 2], "max": max(v)}
            for k, v in sorted(stages.items())}


def edge_refusals(access_path):
    """The edge's refusals in a run (`access.jsonl`): every 429 it made (connection, rate or parked-wait limit),
    and a count of every `refused` reason. A normal run has none: each is a client or edge bug, not tuning."""
    if not access_path.is_file():
        return None
    limits, reasons = 0, collections.Counter()
    for line in access_path.read_text().splitlines():
        row = json.loads(line)
        if row.get("status") == 429:
            limits += 1
        if row.get("refused"):
            reasons[row["refused"]] += 1
    return {"limit_refusals": limits, "reasons": dict(reasons)}


def gateway_refusals(spend_path):
    """Calls the gateway refused (`spend.jsonl` lines without a call), by status. Spend itself is never a reason."""
    if not spend_path.is_file():
        return None
    statuses = collections.Counter()
    for line in spend_path.read_text().splitlines():
        row = json.loads(line)
        if row.get("call") is None and row.get("basis") == "refused":
            statuses[str(row.get("status"))] += 1
    return dict(statuses)


def clean_ledger(ledger):
    """Check request completion; format 1 is read-only historical compatibility."""
    version = ledger.get("formatVersion")
    require(type(version) is int and version in (1, 2), "unsupported ledger format")
    require(all(ledger[k] is True for k in
                ("complete", "sealed", "spendReconciled")),
            "ledger not sealed/complete")
    require(ledger["blocked"] is False, "ledger blocked")
    # Unknown usage is reported, not refused: the gateway charged each such call at its
    # reservation. `reconciled` has to agree with the count.
    unknown = ledger["unknownSettlements"]
    require(type(unknown) is int and unknown >= 0 and ledger["reconciled"] is (unknown == 0),
            "ledger reconciled flag disagrees with unknown settlements")
    require(all(ledger[k] == 0 for k in ("heldReservations",
                "uncertainSettlements", "budgetViolations",
                "storageFailures")), "ledger unresolved/error accounting")
    require(all(a["open"] == 0
                for a in ledger["agents"].values()), "agent ledger holds remain")
    if version == 1:
        require(ledger["heldNusd"] == 0 and all(a["heldNusd"] == 0
                    for a in ledger["agents"].values()), "historical ledger holds remain")
    else:
        require(not ({"heldNusd", "spentNusd"} & ledger.keys())
                and all(not ({"heldNusd", "spentNusd"} & a.keys())
                        for a in ledger["agents"].values()), "monetary fields in usage-only ledger")


def clean_episode(fact, world_done=None, allow_truncated=False, last=True):
    """`last`: an agent's earlier episodes may end at their deadline or with any exit (the controller's rule: a
    later Exited(0) clears them; a real client that works a whole episode is stopped at its deadline); its last
    episode must exit 0. Cleanup, OOM and escape checks hold for every episode."""
    if world_done == "world stream closed by the host":
        require(fact["state"] in ("exited", "cancelled"), "world did not end on EOF")
        require((fact.get("exit_code") == 0 and fact.get("signal") is None)
                or (fact["state"] == "cancelled" and fact.get("signal") == 15),
                "world EOF did not exit or terminate cleanly")
    elif not last:
        require(fact["state"] in ("exited", "deadline", "cancelled"), "episode ended " + str(fact["state"]))
    else:
        require(fact["state"] == "exited" and fact.get("exit_code") == 0,
                "episode did not exit successfully")
        require(fact.get("signal") is None, "episode was signaled")
    require(fact["oom_kills"] == 0 and fact["escaped"] == 0,
            "episode OOM or escaped process")
    require(fact["cgroup_empty"] is True and fact["agent_procs"] == 0,
            "episode cleanup incomplete")
    # The guest keeps a bounded copy of a client's stdout. It is advisory, never evidence (the controller and the
    # Witness never read it), so a real client's long transcript may be cut; a scripted diagnostic's may not.
    require(allow_truncated or fact["truncated"] is False, "episode output was truncated")


def receipt_version(row, warm):
    status = row["status"]
    v1_roles = {"agent", "live_world", "replay_world"}
    v1_states = {"registered", "starting", "running", "stopping", "stopped", "failed"}
    v2_states = {"sealing", "publishing", "parked", "binding", "retiring"}
    protocol = row["protocol"]
    require(protocol in ("openswarm.lifecycle.receipt.v1", "openswarm.lifecycle.receipt.v2"),
            "unknown receipt protocol")
    if not warm or protocol.endswith(".v1"):
        require(protocol.endswith(".v1") and status["role"] in v1_roles
                and status["state"] in v1_states, "v2 value in cold/v1 receipt")
    else:
        require(status["role"] in v1_roles | {"template"}
                and status["state"] in v1_states | v2_states, "unknown v2 role/state")
    if not warm:
        require((row.get("fact") or {}).get("k") not in ("sealed", "restored", "bound"),
                "warm fact in cold acceptance")


def restored_identity(facts):
    require([f["k"] for f in facts[:4]] == ["facts", "restored", "bound", "launches"],
            "restored first-facts order differs")
    require(sum(f["k"] == "restored" for f in facts) == 1
            and sum(f["k"] == "bound" for f in facts) == 1
            and not any(f["k"] == "sealed" for f in facts), "duplicate or template clone facts")
    require(facts[1]["generation"] >= 1, "no actual VMGenID fork notification")
    bound = facts[2]
    require(re.fullmatch(r"[0-9a-f]{8}-[0-9a-f]{4}-4[0-9a-f]{3}-[89ab][0-9a-f]{3}-[0-9a-f]{12}",
                         bound["boot_id"]) is not None, "invalid restored boot UUID")
    require(re.fullmatch(r"[0-9a-f]{64}", bound["random_sample"]) is not None
            and bound["realtime_s"] > 0, "invalid restored entropy/clock fact")
    return dict(bound)


def episode_count_ok(numbers, role, episodes):
    """A world guest runs exactly one episode. An agent runs 1..`agents.episodes` in order: the cap
    is an upper bound, since an agent the world does not wake again runs no further episode (the
    echo diagnostic wakes every agent every time; mapnet's non-submitters are woken once)."""
    count = len(numbers)
    bounded = 1 <= count <= episodes if role == "agent" else count == 1
    return bounded and numbers == list(range(1, count + 1))


def world_opened_and_closed(inputs, final):
    """The world's first input is `open` and it ended `closed`: either by the host's `close` input,
    which must then be the last input, or by its own end (a world that closes itself at its time
    limit, as mapnet does, records no `close` input). The final state is replay-verified."""
    closes = [i for i, x in enumerate(inputs) if x["k"] == "close"]
    return (bool(inputs) and inputs[0]["k"] == "open" and closes in ([], [len(inputs) - 1])
            and final.get("state") == "closed")


def audit(controller, record, receipts, agents, episodes, actions, action="ping",
          warm=False, manifests=()):
    templates = []
    require(warm or not manifests, "template manifests supplied to cold audit")
    if warm:
        require(manifests, "warm audit requires actual root-published template manifests")
        for path in manifests:
            manifest = read(path)
            seal = manifest["sealed"]
            require(all(seal[k] is True for k in ("cohort_empty", "no_workload_started",
                        "vmgenid_bound", "facts_reset")), "template seal incomplete")
            require(manifest["vmm_version"].lstrip("v") == "1.17.0"
                    and manifest["guest_cid"] == 3 and manifest["build_record"],
                    "template lacks expected VMM/CID/build ownership")
            require(0 < manifest["state"]["bytes"] <= 16 * 1024 * 1024
                    and manifest["memory"]["bytes"] > 0, "template size bound")
            templates.append({"manifest_sha256": sha(path), "template_id": manifest["template_id"],
                              "build_record": manifest["build_record"], "sealed": seal})
    control = read(controller, 4 * 1024 * 1024)
    drive = control["drive"]
    require(control["outcome"] == "completed" and drive["completed"] is True
            and drive["failure"] is None, "native controller did not complete")
    guests = drive["guests"]
    require(len(guests) == agents + 2 and control["agents"] == agents,
            "wrong controller guest count")
    roles = collections.Counter(g["role"] for g in guests)
    require(roles == {"agent": agents, "world-live": 1, "world-replay": 1},
            "wrong controller roles")
    selected = {g["handle"]: g for g in guests}
    require(len(selected) == agents + 2 and None not in selected,
            "missing/duplicate VM handles")
    for guest in guests:
        require(guest["ready"] and not guest["failed_probes"]
                and guest["done"] is not None and guest["survivors"] == 0
                and guest["unclean_episodes"] == 0
                and guest["facts_end"] == "complete" and guest["stop_error"] is None,
                "controller guest evidence incomplete: " + guest["participant"])
        stop = guest["stop"]
        require(stop["host_cleanup_proven"] and stop["guest_facts_complete"]
                and len(stop["readback"]) == 8
                and all(x.endswith("=true") for x in stop["readback"]),
                "controller STOP incomplete")

    ledger = drive["ledger"]
    clean_ledger(ledger)
    # the edge's own per-agent limits (connections, parked waits, rate) refusing an agent's burst is the edge
    # working: a measure of the experiment, reported in the acceptance and by `run --on`, never a rejected record.
    # (It was a rejection while a vsock half-close leaked connection slots, 552b730; that leak is fixed.) A
    # nanocodex agent firing ten parallel acts got ten 429s in 100 ms on 2026-10-15 (r1015-015633).
    edge = edge_refusals(record.parent / "edge" / "access.jsonl")
    model_refusals = gateway_refusals(record.parent / "gateway" / "spend.jsonl")
    require(not (model_refusals or {}).get("429"), f"the gateway refused model calls with 429: {model_refusals}")

    verdict = read(record / "world-verdict.json")
    replay = read(record / "replay.json")
    require(drive["verdict"] == verdict and verdict["match"] is True,
            "world verdict absent/different/mismatch")
    require(replay["match"] is True and not replay.get("error")
            and not replay.get("refused") and not replay.get("firstMismatch"),
            "replay refused or mismatched")
    for name in ("inputs", "events", "final"):
        extension = ".json" if name == "final" else ".jsonl"
        require(verdict[name + "_sha256"] == sha(record / (name + extension)),
                name + " digest differs from verdict")

    inputs, events = lines(record / "inputs.jsonl"), lines(record / "events.jsonl")
    require([x["seq"] for x in inputs] == list(range(1, len(inputs) + 1)),
            "input sequence gap")
    require([x["n"] for x in events] == list(range(1, len(events) + 1)),
            "event sequence gap")
    require(replay["inputs"] == len(inputs) and replay["events"] == len(events),
            "replay counts differ")
    final = read(record / "final.json", 1024 * 1024)
    require(world_opened_and_closed(inputs, final), "world did not open and close")
    acts = [x for x in inputs if x["k"] == "act"]
    if actions is not None:
        require(len(acts) == actions, "wrong exact action count")
    if action != "any":
        require(all(x["body"].get("a") == action for x in acts), "wrong action kind")
    by_agent = collections.Counter(x["agent"] for x in acts)
    agent_names = world_agent_names(guests)
    require(set(by_agent) <= agent_names, "action names an unregistered agent")
    if action == "ping":
        require(set(by_agent) == agent_names and len(set(by_agent.values())) == 1,
                "pings missing or uneven by agent")
    require(final["state"] == "closed", "final world state is not closed")
    if action == "ping":
        require(final["actionsUsed"] == dict(by_agent)
                and all(x == 0 for x in final["actionsRefused"].values()),
                "final state does not prove exact accepted pings")

    files = sorted(receipts.glob("event-*.json"))
    require(0 < len(files) <= 100_000, "root receipt count outside bound")
    last, facts, startup, startup_profiles, stop_hash, binding = {}, {}, {}, {}, {}, {}
    run_config = None
    for sequence, path in enumerate(files):
        row = read(path)
        receipt_version(row, warm)
        require(row["sequence"] == sequence, "root receipt sequence")
        this_binding = (row["run"], row["config"])
        run_config = run_config or this_binding
        require(run_config == this_binding, "root run/config changed")
        status = row["status"]
        handle = status["handle"]
        require(handle in selected,
                "unexpected root handle: any extra template VM needs separate declared identity audit")
        guest = selected[handle]
        identity = (status["request_id"], status["recipe"], status["role"])
        root_role = {"agent": "agent", "world-live": "live_world",
                     "world-replay": "replay_world"}[guest["role"]]
        require(identity == (guest["start_id"], guest["recipe"].removeprefix("sha256:"),
                             root_role), "root guest binding differs")
        require(binding.setdefault(handle, identity) == identity, "root identity changed")
        if row["startup"] is not None:
            require(handle not in startup, "duplicate startup readback")
            encoded = json.dumps(row["startup"], ensure_ascii=False,
                                 separators=(",", ":")).encode()
            digest = hashlib.sha256(b"openswarm.lifecycle.startup.v1\0" + encoded).hexdigest()
            require(status["startup"] == digest, "startup digest mismatch")
            startup[handle] = digest
            startup_profiles[handle] = row["startup"]
        require(status["startup"] == startup.get(handle), "startup commitment changed")
        if row["fact"] is not None:
            facts.setdefault(handle, []).append(row["fact"])
        if (status["state"] == "stopped" and status["facts"] == "complete"
                and status["readback"] and all(status["readback"].values())):
            stop_hash.setdefault(handle, sha(path))
        last[handle] = status
    require(set(last) == set(selected) == set(startup), "missing root handles/startup")
    identities = {}
    agent_episodes = truncated = 0
    for handle, status in last.items():
        require(status["state"] == "stopped" and status["failure"] is None
                and status["facts"] == "complete" and len(status["readback"]) == 8
                and all(v is True for v in status["readback"].values()),
                "root STOP incomplete")
        fs = facts[handle]
        if warm and selected[handle]["role"] == "agent":
            identities[handle] = restored_identity(fs)
        else:
            require(not any(f["k"] in ("sealed", "restored", "bound") for f in fs),
                    "unexpected warm facts for a cold role")
        require(sum(f["k"] == "ready" for f in fs) == 1
                and [f["n"] for f in fs if f["k"] == "survivors"] == [0]
                and all(f["ok"] is True for f in fs if f["k"] == "probe"),
                "root readiness/probes/survivors failed")
        eps = [f for f in fs if f["k"] == "episode"]
        if selected[handle]["role"] == "agent":
            agent_episodes += len(eps)
        require(episode_count_ok([f["n"] for f in eps], selected[handle]["role"], episodes),
                "wrong root episode count/order")
        done = [f["why"] for f in fs if f["k"] == "done"]
        require(len(done) == 1, "missing/duplicate Done")
        # an agent's judged episode is its last one not cancelled (the controller's rule: the close cancels the
        # running episode, a neutral end; only an Exited(0) clears an earlier failure)
        judged = max((i for i, ep in enumerate(eps) if ep["state"] != "cancelled"), default=None)
        for i, ep in enumerate(eps):
            clean_episode(ep, done[0] if selected[handle]["role"] != "agent" else None,
                          last=i == judged or selected[handle]["role"] != "agent",
                          allow_truncated=action == "any" and selected[handle]["role"] == "agent")
            truncated += bool(ep.get("truncated"))
    if warm:
        require(len(identities) == agents
                and len({x["boot_id"] for x in identities.values()}) == agents
                and len({x["random_sample"] for x in identities.values()}) == agents,
                "restored identity/entropy repeats across clones")
        profiles = [startup_profiles[h] for h in identities]
        require(len({p["jailed_uid"] for p in profiles}) == agents
                and len({p["admitted"]["vmm"]["pid"] for p in profiles}) == agents
                and len({p["network_namespace_inode"] for p in profiles}) == agents,
                "restored clones reused host UID/PID/network namespace")
    for role in ("live", "replay"):
        ident = verdict[role]
        require(ident["handle"] in last and ident["survivors"] == 0
                and ident["stop_receipt_sha256"] == stop_hash[ident["handle"]],
                "Witness world STOP identity differs")
        guest = selected[ident["handle"]]
        require(guest["role"] == "world-" + role
                and ident["recipe"] == guest["recipe"].removeprefix("sha256:"),
                "Witness world role/recipe differs from registration")
    return {"export_acceptance_passed": True, "agents": agents,
            "truncated_agent_outputs": truncated,
            "start_timings_ms": start_timings(facts, selected),
            "edge_refusals": edge, "gateway_refusals": model_refusals,
            "agent_clean_episodes": agent_episodes, "world_clean_episodes": 2,
            "actions": len(acts), "expected_actions": actions,
            "action_kinds": dict(collections.Counter(x["body"].get("a") for x in acts)),
            "actions_by_agent": dict(by_agent), "accepted_by_agent": final["actionsUsed"],
            "refused_by_agent": final["actionsRefused"],
            "root_receipts": len(files), "all_root_stop_readbacks": True,
            "world_replay_match": True, "ledger_calls": ledger["calls"],
            "ledger_unknown_usage_calls": ledger["unknownSettlements"],
            "ledger_zero_held": True, "kernel_cleanup_requires_fresh_readback": True,
            "warm_restoration_observed": warm, "restored_identities": identities,
            "template_manifests": templates,
            "template_files_and_source_cleanup_require_worker_readback": warm,
            "reseed_elapsed_independently_measured": False,
            "bind_clock_independently_compared_to_sent_value": False}


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    for name in ("controller", "record", "receipts", "output"):
        parser.add_argument("--" + name, type=Path, required=True)
    for name in ("agents", "episodes"):
        parser.add_argument("--" + name, type=int, required=True)
    parser.add_argument("--actions", type=int)
    parser.add_argument("--action", default="ping", choices=("ping", "any"))
    parser.add_argument("--warm", action="store_true")
    parser.add_argument("--template-manifest", type=Path, action="append", default=[])
    args = parser.parse_args()
    require(args.action != "ping" or args.actions is not None,
            "echo acceptance requires an exact action count")
    result = audit(args.controller, args.record, args.receipts, args.agents,
                   args.episodes, args.actions, args.action, args.warm, args.template_manifest)
    with args.output.open("x") as destination:
        json.dump(result, destination, indent=2)
        destination.write("\n")
    print(json.dumps(result))
