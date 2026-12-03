"""Journeys: `openswarm run` end to end through the release binary (T10, docs/RUNNING.md).

- rehearsal: 50 scripted agents as host processes; the run completes, replay matches, every agent acted, nothing
  survived.
- apple market-8: 8 microVMs; every probe ok, replay matches, every agent acted, start -> ready recorded.
- preflight blocks: a guest told to fail a probe; the world never opens and the run fails, with the reason recorded.
- mock gateway: 4 `command` agents call /v1/responses and `swarm view` through the edge; raw usage is recorded.

Evidence: `output/e2e/<test>/<stamp>/` (command, stdout, stderr, summary.json, and the run directory under runs/).
"""

from __future__ import annotations

import json
from collections.abc import Callable
from pathlib import Path

import pytest
from conftest import ROOT, Run, apple_ready, write_summary


def acted(fin: dict) -> list[str]:
    return sorted(a for a, n in fin["actionsUsed"].items() if n > 0)


def test_rehearsal(run_spec: Callable[..., Run], evidence: Path) -> None:
    run = run_spec(ROOT / "examples" / "rehearsal-50.toml")
    fin = run.json("final.json")
    replay = run.json("replay.json")
    survivors = {f["agent"]: f["n"] for f in run.facts("survivors")}
    write_summary(
        evidence,
        run=run.dir,
        exit=run.returncode,
        summary=run.stdout.splitlines()[1:],
        close=fin["closeReason"],
        replay=replay,
        acted=len(acted(fin)),
        survivors=sum(survivors.values()),
    )
    assert run.returncode == 0, run.stdout + run.stderr[-3000:]
    assert replay["match"] is True and replay["events"] > 100, replay
    assert (run.dir / "report.md").is_file() and "**Replay:** match" in (run.dir / "report.md").read_text()
    assert len(acted(fin)) == 50, fin["actionsUsed"]
    assert len(survivors) == 50 and sum(survivors.values()) == 0, survivors
    for f in ("spec.toml", "config.json", "inputs.jsonl", "events.jsonl", "access.jsonl", "manifest.json"):
        assert (run.dir / f).is_file(), f
    manifest = run.json("manifest.json")
    assert manifest["outcome"]["ok"] is True and manifest["sandbox"]["kind"] == "process", manifest["outcome"]
    assert set(manifest["files"]) >= {"events.jsonl", "inputs.jsonl", "replay.json"}, manifest["files"].keys()


def test_preflight_blocks(run_spec: Callable[..., Run], evidence: Path) -> None:
    spec = evidence / "preflight.toml"
    spec.write_text(
        'name = "preflight"\n[world]\nname = "market"\nseed = 4\nduration_s = 30\n'
        '[agents]\ncount = 3\nclient = "scripted"\n'
        '[sandbox]\nkind = "process"\nreason = "test: the preflight path"\n'
    )
    run = run_spec(
        spec, env={"OPENSWARM_TEST_FAIL_PROBE": "agent/no-iface", "OPENSWARM_TEST_HARNESS": "1"}, timeout=300
    )
    fin = run.json("final.json")
    inputs = run.jsonl("inputs.jsonl")
    report = (run.dir / "report.md").read_text()
    manifest = run.json("manifest.json")
    write_summary(
        evidence,
        run=run.dir,
        exit=run.returncode,
        summary=run.stdout.splitlines()[1:],
        close=fin["closeReason"],
        inputs=inputs,
        events=len(run.jsonl("events.jsonl")),
        outcome=manifest["outcome"],
    )
    assert run.returncode != 0
    assert fin["closeReason"] == "preflight failed" and fin["state"] == "closed", fin
    assert not any(i["k"] == "open" for i in inputs), "the world never opened"
    assert run.jsonl("events.jsonl") == [], "nothing happened in the world"
    assert sum(fin["actionsUsed"].values()) == 0
    assert manifest["outcome"]["phase"] == "preflight" and manifest["outcome"]["opened"] is False, manifest["outcome"]
    assert "agent/no-iface" in manifest["outcome"]["why"], manifest["outcome"]
    assert "FAILED in preflight" in report and "agent/no-iface" in report, report
    assert run.json("replay.json")["match"] is True
    failed = [p for p in run.jsonl("probes.jsonl") if not p["ok"]]
    assert {p["name"] for p in failed} == {"agent/no-iface"}, failed


def test_fail_probe_ignored_without_harness(run_spec: Callable[..., Run], evidence: Path) -> None:
    """The release binary ignores the tests-only hook without the harness flag: the run opens and completes."""
    spec = evidence / "no-harness.toml"
    spec.write_text(
        'name = "no-harness"\n[world]\nname = "market"\nseed = 4\nduration_s = 10\n'
        '[agents]\ncount = 2\nclient = "scripted"\n'
        '[sandbox]\nkind = "process"\nreason = "test: the hook is ignored"\n'
    )
    run = run_spec(spec, env={"OPENSWARM_TEST_FAIL_PROBE": "agent/no-iface"}, timeout=300)
    write_summary(evidence, run=run.dir, exit=run.returncode, summary=run.stdout.splitlines()[1:])
    assert run.returncode == 0, run.stdout + run.stderr[-3000:]
    assert "ignoring OPENSWARM_TEST_FAIL_PROBE" in run.stderr
    assert all(p["ok"] for p in run.jsonl("probes.jsonl"))
    assert any(i["k"] == "open" for i in run.jsonl("inputs.jsonl")), "the world opened"


def test_mock_gateway(run_spec: Callable[..., Run], evidence: Path, openswarm_bin: Path) -> None:
    # Process guests have a restricted PATH. Invoke the same pinned swarm binary as their runner;
    # a real world call also proves that these clients satisfy the first-episode activity check.
    script = (
        'curl -fsS --max-time 20 -X POST "$0/responses" -H "content-type: application/json" '
        """-d '{"model":"mock","input":"go"}' && "$1" view"""
    )
    spec = evidence / "mock-4.toml"
    spec.write_text(
        'name = "mock-4"\n[world]\nname = "market"\nseed = 2\nduration_s = 20\n'
        '[agents]\ncount = 4\nclient = "command"\nepisodes = 1\nepisode_timeout_s = 30\n'
        f"command = {json.dumps(['/bin/sh', '-c', script, '{base_url}', str(openswarm_bin.with_name('swarm'))])}\n"
        '[sandbox]\nkind = "process"\nreason = "test: curl and swarm as the client"\n'
        '[gateway]\nmode = "mock"\n'
    )
    run = run_spec(spec, timeout=300)
    spend = run.jsonl("spend.jsonl")
    model = [s for s in spend if s["route"] == "/v1/responses"]
    access = [a for a in run.jsonl("access.jsonl") if a["path"] == "/v1/responses"]
    write_summary(evidence, run=run.dir, exit=run.returncode, summary=run.stdout.splitlines()[1:], spend=spend)
    assert run.returncode == 0, run.stdout + run.stderr[-3000:]
    agents = {f"local/agent-{i}" for i in range(1, 5)}
    assert {s["agent"] for s in model} == agents, model
    assert all(s["basis"] == "mock" and s["status"] == 200 and "usd" not in s and "nusd" not in s for s in model), model
    # through the edge: each call arrived on its agent's own listener
    assert {a["agent"] for a in access if a["status"] == 200} == agents, access
    # the host's probe 9: an untagged request at the gateway's socket is refused (and booked as refused)
    probe = [p for p in run.jsonl("probes.jsonl") if p["name"] == "host/gateway-untagged-refused"]
    assert probe and probe[0]["ok"] is True and "401" in probe[0]["detail"], probe
    report = (run.dir / "report.md").read_text()
    assert "basis: 4 mock" in report
    assert "## Model usage" in report and "tokens in" in report and "tokens out" in report
    assert "| usd |" not in report and "$" not in report
    ledger = run.json("ledger-detail.json")
    assert ledger["formatVersion"] == 2 and ledger["complete"] is True
    assert ledger["calls"] == 4 and ledger["heldReservations"] == 0
    assert "heldNusd" not in ledger and "spentNusd" not in ledger
    assert all("heldNusd" not in agent and "spentNusd" not in agent and agent["open"] == 0
               for agent in ledger["agents"].values())
    assert run.json("replay.json")["match"] is True
    # the only refusal is probe 9's untagged request: an edge-tagging regression would show up as more
    refused = [s for s in spend if s["basis"] == "refused"]
    assert [(s["agent"], s["route"], s["status"]) for s in refused] == [("", "/v1/models", 401)], refused


def test_model_and_action(run_spec: Callable[..., Run], evidence: Path, openswarm_bin: Path) -> None:
    """One client calls the model and submits an action the world accepts: edge -> gateway and edge -> world,
    an accepted act end to end (the echo world accepts every well-formed ping)."""
    script = (
        'curl -fsS --max-time 20 -X POST "$0/responses" -H "content-type: application/json" '
        """-d '{"model":"mock","input":"go"}' && """
        """"$1" act '{"a":"ping","x":7}'"""
    )
    spec = evidence / "model-act.toml"
    spec.write_text(
        'name = "model-act"\n[world]\nname = "echo"\nseed = 5\nduration_s = 20\n'
        '[agents]\ncount = 2\nclient = "command"\nepisodes = 1\nepisode_timeout_s = 30\n'
        f"command = {json.dumps(['/bin/sh', '-c', script, '{base_url}', str(openswarm_bin.with_name('swarm'))])}\n"
        '[sandbox]\nkind = "process"\nreason = "test: curl and swarm as the client"\n'
        '[gateway]\nmode = "mock"\n'
    )
    run = run_spec(spec, timeout=300)
    spend = run.jsonl("spend.jsonl")
    fin = run.json("final.json")
    acts = [i for i in run.jsonl("inputs.jsonl") if i["k"] == "act"]
    pings = [e for e in run.jsonl("events.jsonl") if e.get("kind") == "task.ping"]
    access = run.jsonl("access.jsonl")
    write_summary(
        evidence, run=run.dir, exit=run.returncode, summary=run.stdout.splitlines()[1:], spend=spend, acts=acts
    )
    assert run.returncode == 0, run.stdout + run.stderr[-3000:]
    agents = {"local/agent-1", "local/agent-2"}
    assert {s["agent"] for s in spend if s["basis"] == "mock" and s["status"] == 200} == agents, spend
    assert [s for s in spend if s["basis"] == "refused" and s["agent"]] == [], spend
    assert sorted(i["agent"] for i in acts) == ["agent-1", "agent-2"], acts
    assert all(i["body"] == {"a": "ping", "x": 7} for i in acts), acts
    # the action was accepted, not refused: both agents scored a ping and the engine emitted it
    assert sorted(a for a, n in fin["actionsUsed"].items() if n > 0) == ["agent-1", "agent-2"], fin["actionsUsed"]
    assert {e["actor"] for e in pings} == {"agent-1", "agent-2"}, pings
    for path in ("/v1/responses", "/world/act"):
        assert {a["agent"] for a in access if a["path"] == path} == agents, (path, access)
    assert run.json("replay.json")["match"] is True


@pytest.mark.skipif(not apple_ready(), reason="needs macOS 26+ with Apple container running")
def test_apple_market8(run_spec: Callable[..., Run], evidence: Path, guest_image: str) -> None:
    run = run_spec(ROOT / "examples" / "market-8.toml", "--image", guest_image)
    fin = run.json("final.json")
    replay = run.json("replay.json")
    probes = [p for p in run.jsonl("probes.jsonl") if p["agent"] != "host"]
    ready = sorted(t["ms"] for t in run.jsonl("timings.jsonl") if t["source"] == "host" and t["phase"] == "ready")
    report = (run.dir / "report.md").read_text()
    write_summary(
        evidence,
        run=run.dir,
        exit=run.returncode,
        summary=run.stdout.splitlines()[1:],
        image=guest_image,
        probes_ok=sum(p["ok"] for p in probes),
        probes=len(probes),
        start_to_ready_ms=ready,
        replay=replay,
        acted=acted(fin),
    )
    assert run.returncode == 0, run.stdout + run.stderr[-3000:]
    # every guest runs the same probe list (swarm-init's, docs/GUEST.md); its length is not pinned here
    names = {a: sorted(p["name"] for p in probes if p["agent"] == a) for a in {p["agent"] for p in probes}}
    assert len(names) == 8 and len({tuple(n) for n in names.values()}) == 1 and names["agent-1"], names
    assert all(p["ok"] for p in probes), [p for p in probes if not p["ok"]]
    assert not any(p["detail"].startswith("skipped") for p in probes), "a VM runs every probe"
    # each guest reported its whole required set (openswarm_proto::probes): the host counts none missing
    assert "0 failed, 0 missing: opening the world" in run.stderr, run.stderr[-3000:]
    assert ", 0 failed, 0 missing\n" in report, report
    assert replay["match"] is True, replay
    assert len(acted(fin)) == 8, fin["actionsUsed"]
    assert len(ready) == 8 and "start → ready: p50" in report, report
    assert sum(f["n"] for f in run.facts("survivors")) == 0
    manifest = run.json("manifest.json")
    assert manifest["sandbox"]["image"]["digest_of"] == "manifest", manifest["sandbox"]
    assert all(any("not found" in c for c in s["checks"]) for s in manifest["stops"]), manifest["stops"]
