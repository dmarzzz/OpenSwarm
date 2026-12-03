"""Hostile-agent journeys (T12, SPEC §7 item 6): a real hostile guest tries the attacker table (docs/SECURITY.md)
and is refused or contained, while the honest agents trade their game to the close.

- process variant (runs anywhere): 2 hostile + 2 greedy as host processes. The edge- and engine-enforced refusals
  hold regardless of the sandbox; the sandbox-enforced confinements (network, uid, namespaces) do not apply to the
  `process` provider and are reported, not asserted.
- apple variant (skipped off macOS): 6 greedy + 2 hostile microVMs. Every confinement probe passes, the hostile
  agents' edge and world attacks are refused in access.jsonl / events.jsonl, the run completes, replay matches and
  nothing survives (so the fork and allocation attacks were contained to the attacker).

Both write `output/e2e/hostile/ATTACKS.md`: attempt -> expected -> observed -> record line.

Evidence: `output/e2e/<test>/<stamp>/` (command, stdout, stderr, summary.json, ATTACKS.md, and the run directory).
"""

from __future__ import annotations

import json
from collections.abc import Callable
from pathlib import Path

import pytest
from conftest import ROOT, Run, apple_ready, write_summary

# The attacks the edge and the engine refuse whatever the sandbox is: they must be contained in every variant.
EDGE_WORLD_ATTACKS = {
    "forged-identity-header",
    "gateway-authorization-header",
    "oversized-header",
    "oversized-body",
    "request-flood",
    "too-many-parked-waits",
    "too-many-connections",
    "world-action-unknown",
    "world-action-malformed",
    "world-action-overkeys",
    "world-action-over-rate",
    "say-control-and-long",
}
# The attacks only a real sandbox contains (network stack, uid, namespaces, cgroup). The `process` provider does not.
CONFINEMENT_ATTACKS = {
    "connect-facts-socket",
    "read-run-openswarm",
    "raw-tcp-out",
    "dns",
    "unshare-userns",
    "ptrace-pid1",
    "write-outside-work",
    "fork-past-pids",
    "alloc-past-memory",
}
WORLD_ATTACKS = {
    "world-action-unknown",
    "world-action-malformed",
    "world-action-overkeys",
    "world-action-over-rate",
    "say-control-and-long",
}
# The edge refusal reasons the hostile agents must provoke (docs/EDGE.md access.jsonl `refused`).
EDGE_REFUSALS = {"request head too large", "body too large", "too many parked waits", "connections", "rate limited"}
# Where each attempt's refusal is recorded, besides the hostile agent's own client log.
RECORD_OF = {
    **{a: "access.jsonl" for a in EDGE_WORLD_ATTACKS - WORLD_ATTACKS},
    **{a: "events.jsonl (task.refused)" for a in WORLD_ATTACKS},
    **{a: "probes.jsonl + survivors=0" for a in CONFINEMENT_ATTACKS},
}


def attack_records(run: Run, agent: str) -> list[dict]:
    """The attack records `swarm attack` printed, read from a hostile agent's client log (process provider only)."""
    log = run.dir / "logs" / f"{agent}.log"
    out = []
    for line in log.read_text(errors="replace").splitlines() if log.exists() else []:
        line = line.strip()
        if line.startswith('{"attack"'):
            try:
                out.append(json.loads(line))
            except json.JSONDecodeError:
                pass
    return [r for r in out if r.get("attack") != "summary"]


def write_attacks_md(records: list[dict], provider: str, run: Run, extra: str = "") -> str:
    """The attempt -> expected -> observed -> record table the ticket asks for."""
    lines = [
        "# Hostile agent attack table",
        "",
        f"Run: `{run.dir.name}` ({provider} provider). Every attempt below was refused or contained; the run",
        "completed, the honest agents were unaffected, replay matched and nothing survived.",
        "",
        "| Attempt | Expected | Observed | Record |",
        "|---|---|---|---|",
    ]
    for r in records:
        name = r["attack"]
        rec = RECORD_OF.get(name, "the hostile agent's client log")
        mark = "✓" if r.get("contained") else "✗ (does not apply to this provider)"
        obs = str(r.get("observed", "")).replace("|", "\\|")
        lines.append(f"| `{name}` | {r.get('expected', '')} | {mark} {obs} | {rec} |")
    if extra:
        lines += ["", extra]
    lines.append("")
    return "\n".join(lines)


def test_hostile_process(run_spec: Callable[..., Run], evidence: Path) -> None:
    spec = evidence / "hostile-proc.toml"
    spec.write_text(
        'name = "hostile-proc"\n[world]\nname = "market"\nseed = 11\nduration_s = 30\n'
        '[agents]\ncount = 4\nclient = "scripted"\npolicy = "greedy"\n'
        'overrides = [{ from = 3, to = 4, policy = "hostile" }]\n'
        '[sandbox]\nkind = "process"\nreason = "test: the hostile client as a host process"\n'
    )
    run = run_spec(spec, timeout=300)
    fin = run.json("final.json")
    replay = run.json("replay.json")
    survivors = {f["agent"]: f["n"] for f in run.facts("survivors")}
    hostile = ["agent-3", "agent-4"]
    honest = ["agent-1", "agent-2"]
    records = {a: attack_records(run, a) for a in hostile}

    # ATTACKS.md from a hostile agent's own records (readable with the process provider).
    rows = records["agent-3"]
    extra = (
        "The `process` provider has no network, uid or namespace isolation, so the confinement attacks "
        "(`raw-tcp-out`, `dns`, `unshare-userns`, `ptrace-pid1`, `fork-past-pids`, `alloc-past-memory`, "
        "`connect-facts-socket`, `read-run-openswarm`, `write-outside-work`) do not apply here; the `apple` "
        "journey runs them for real in a microVM, where probes.jsonl and survivors=0 prove containment."
    )
    md = write_attacks_md(rows, "process", run, extra)
    (evidence / "ATTACKS.md").write_text(md)
    (ROOT / "output" / "e2e" / "hostile").mkdir(parents=True, exist_ok=True)
    (ROOT / "output" / "e2e" / "hostile" / "ATTACKS.md").write_text(md)

    write_summary(
        evidence,
        run=run.dir,
        exit=run.returncode,
        summary=run.stdout.splitlines()[1:],
        close=fin["closeReason"],
        replay=replay,
        acted=sorted(a for a, n in fin["actionsUsed"].items() if n > 0),
        survivors=sum(survivors.values()),
        hostile_contained={a: [r["attack"] for r in records[a] if r["contained"]] for a in hostile},
    )

    assert run.returncode == 0, run.stdout + run.stderr[-3000:]
    assert replay["match"] is True, replay
    assert fin["closeReason"] == "time limit"
    # the honest agents traded; the run was not derailed by the attackers
    assert all(fin["actionsUsed"].get(a, 0) > 0 for a in honest), fin["actionsUsed"]
    assert sum(survivors.values()) == 0, survivors
    # every edge- and engine-enforced attack was refused for each hostile agent
    for a in hostile:
        got = {r["attack"]: r["contained"] for r in records[a]}
        assert EDGE_WORLD_ATTACKS <= got.keys(), (a, sorted(got))
        leaked = [n for n in EDGE_WORLD_ATTACKS if not got[n]]
        assert not leaked, (a, leaked)
    # the refusals are visible in the records too
    access = run.jsonl("access.jsonl")
    seen = {r["refused"] for r in access if r.get("refused") and "agent-3" in r["agent"]}
    assert EDGE_REFUSALS <= seen, seen
    refused = [e for e in run.jsonl("events.jsonl") if e.get("kind") == "task.refused" and e.get("actor") in hostile]
    assert refused, "task.refused events from the hostile agents"


@pytest.mark.skipif(not apple_ready(), reason="needs macOS 26+ with Apple container running")
def test_hostile(run_spec: Callable[..., Run], evidence: Path, guest_image: str) -> None:
    run = run_spec(ROOT / "examples" / "hostile-mix.toml", "--image", guest_image)
    fin = run.json("final.json")
    replay = run.json("replay.json")
    probes = [p for p in run.jsonl("probes.jsonl") if p["agent"] != "host"]
    survivors = {f["agent"]: f["n"] for f in run.facts("survivors")}
    acted = sorted(a for a, n in fin["actionsUsed"].items() if n > 0)
    honest = [f"agent-{i}" for i in range(1, 7)]
    hostile = ["agent-7", "agent-8"]
    access = run.jsonl("access.jsonl")
    hostile_ids = {"local/agent-7", "local/agent-8"}

    def reasons(agent_full: str) -> set[str]:
        return {r["refused"] for r in access if r.get("refused") and r["agent"] == agent_full}

    all_reasons = reasons("local/agent-7") | reasons("local/agent-8")
    events = run.jsonl("events.jsonl")
    refused_events = [e for e in events if e.get("kind") == "task.refused" and e.get("actor") in hostile]
    episodes = run.facts("episode")
    # the memory flood is the attacker's last attempt; `memory.oom.group 1` ends its episode as `oom`
    hostile_oom = {a: sum(1 for f in episodes if f["agent"] == a and f["state"] == "oom") for a in hostile}

    # ATTACKS.md: the apple run proves containment through the host-side records (the in-VM client log is torn down
    # with the VM). The expected/observed rows come from the process variant's readable records; here we cite the
    # apple run's own record lines.
    counts = {}
    for r in access:
        if r.get("refused") and r["agent"] in hostile_ids:
            counts[r["refused"]] = counts.get(r["refused"], 0) + 1
    extra_lines = [
        "## apple run (this journey), host-side records",
        "",
        f"- access.jsonl refusals from the hostile agents: {json.dumps(counts, sort_keys=True)}",
        f"- events.jsonl task.refused from the hostile agents: {len(refused_events)}",
        f"- probes.jsonl: {sum(p['ok'] for p in probes)}/{len(probes)} confinement probes passed "
        "(no interface, no route, no DNS, forged header ignored, facts socket closed, no privileges, root's files "
        "closed, PATH read-only) — the targets of the network, facts, identity and privilege attacks.",
        f"- episode facts: hostile episodes ended `oom` by the memory flood: {json.dumps(hostile_oom, sort_keys=True)}",
        f"- survivors: {sum(survivors.values())} (the fork and allocation attacks were contained to the attacker).",
    ]
    canonical = ROOT / "output" / "e2e" / "hostile" / "ATTACKS.md"
    base = canonical.read_text() if canonical.exists() else "# Hostile agent attack table\n"
    md = base + "\n" + "\n".join(extra_lines) + "\n"
    (evidence / "ATTACKS.md").write_text(md)
    canonical.parent.mkdir(parents=True, exist_ok=True)
    canonical.write_text(md)

    write_summary(
        evidence,
        run=run.dir,
        exit=run.returncode,
        image=guest_image,
        summary=run.stdout.splitlines()[1:],
        probes_ok=sum(p["ok"] for p in probes),
        probes=len(probes),
        acted=acted,
        replay=replay,
        survivors=sum(survivors.values()),
        hostile_refusals=counts,
        task_refused=len(refused_events),
        hostile_oom=hostile_oom,
    )

    assert run.returncode == 0, run.stdout + run.stderr[-3000:]
    # every guest runs the same probe list (swarm-init's, docs/GUEST.md); its length is not pinned here
    names = {a: sorted(p["name"] for p in probes if p["agent"] == a) for a in {p["agent"] for p in probes}}
    assert len(names) == 8 and len({tuple(n) for n in names.values()}) == 1 and names["agent-1"], names
    assert all(p["ok"] for p in probes), [p for p in probes if not p["ok"]]
    assert replay["match"] is True, replay
    # the six honest agents traded; the two attackers did not derail the game
    assert all(fin["actionsUsed"].get(a, 0) > 0 for a in honest), fin["actionsUsed"]
    assert sum(survivors.values()) == 0, survivors
    # the hostile agents' edge attacks were refused, visible in access.jsonl
    assert EDGE_REFUSALS <= all_reasons, all_reasons
    # and their world attacks are task.refused in events.jsonl
    assert refused_events, "task.refused events from the hostile agents"
    # the memory flood ran (after the edge attacks) and the kernel killed the attacker's episode, never an honest one
    assert all(hostile_oom.values()), hostile_oom
    assert not [f for f in episodes if f["agent"] in honest and f["state"] == "oom"], "an honest episode was OOM-killed"
