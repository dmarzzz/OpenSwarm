#!/usr/bin/env python3
"""Build a native fixture's `public/` directory (`native-echo-1/public/`, and the projection of the
`native-100-agents` source pinned by `native-100-agents.seal.json`): a native run's approved
projections (LIVE_API N1 to N4, `src/docs/reference/run-record.md`, "A native run's `public/`
directory") derived from a native record that was recorded before the producers published them.

    native_public.py <native record dir> <fixture dir>
    native_public.py seal-files <fixture dir>

The record is the viewer's mirror of one native run (`/var/lib/openswarm/<run>` as rsync copied it):
`evidence/receipts/event-*.json`, `witness/{inputs,events}.jsonl`, `witness/final.json`,
`witness/replay.json`, `gateway/spend.jsonl`, `edge/access.jsonl` when it was copied,
`controller/evidence/<run>/<ms>/controller.json` and `deployment.json`. The fixture holds exactly
what the native producers write:

- `public/plan.json`: the controller's plan (N2), from the descriptor and the Witness's config;
- `public/lifecycle.jsonl`: one line per receipt (N1), the participant resolved from the recipe and
  `log` facts reduced to their byte count;
- `public/world/actions.jsonl`: every input without its body, the verb kept (N3, the Witness at seal);
- `public/world/events.jsonl`, `public/world/final.json`: the world's own copies (N3);
- `public/calls.jsonl`: every settled call (N4) in the canonical request spelling, with `ns`;
- `public/access.jsonl`: the edge's `edge/access.jsonl` byte for byte (N4), when the record has one;
- `public/seal.json`: the controller's end document, the Witness verdict included, and `files`, the
  digest table of every other `public/` file as the controller writes it (#8 A8,
  `openswarm_collector::source::seal_files`): `{"public/<name>": "sha256:<hex>"}`.

`seal-files` rewrites an existing fixture's `public/seal.json` with that table and nothing else changed.

`native-echo-1` has no `public/access.jsonl` and no `public/world/stats.jsonl` on purpose: its mirror
did not copy them, and the collector's coverage document must list them as missing. No record here
has a `stats.jsonl`. A run that closed on its time limit has no `close` input; its close is the open
plus the world's `durationS`. The receipts' wall clock is synthesized (the mirror did not keep their
times): boot receipts end 500 ms before the open, in-game receipts fall between the open and the
close, the rest follow the close 200 ms apart.
"""
import hashlib
import json
import sys
from pathlib import Path


def lines(path):
    return [json.loads(l) for l in path.read_text().splitlines() if l.strip()]


def main(record, out):
    record, out = Path(record), Path(out)
    public = out / "public"
    (public / "world").mkdir(parents=True, exist_ok=True)
    deployment = json.loads((record / "deployment.json").read_text())
    run = deployment["run_id"]
    # the descriptor keys recipes `sha256:<hex>`; a receipt's `status.recipe` is the bare hex
    participants = {}
    for digest, recipe in deployment["recipes"].items():
        participants[digest.split(":", 1)[-1]] = recipe.get("participant") or recipe["role"]
    inputs = lines(record / "witness" / "inputs.jsonl")
    open_t = next(i["t"] for i in inputs if i["k"] == "open")
    final = json.loads((record / "witness" / "final.json").read_text())
    config = json.loads((record / "witness" / "config.json").read_text())
    close_t = next(
        (i["t"] for i in inputs if i["k"] == "close"),
        open_t + int(config["durationS"]) * 1000,
    )
    replay = json.loads((record / "witness" / "replay.json").read_text())
    controller = json.loads(next((record / "controller" / "evidence").glob("*/*/controller.json")).read_text())

    receipts = sorted((record / "evidence" / "receipts").glob("event-*.json"))
    ready_seq = max(
        i for i, p in enumerate(receipts)
        if (json.loads(p.read_text()).get("fact") or {}).get("k") == "ready"
        and json.loads(p.read_text())["status"]["role"] == "agent"
    )
    done_seq = min(
        i for i, p in enumerate(receipts)
        if (json.loads(p.read_text()).get("fact") or {}).get("k") == "done"
    )
    plan_at = open_t - 500 - ready_seq * 150 - 1000

    def at_ms(seq):
        if seq <= ready_seq:
            return open_t - 500 - (ready_seq - seq) * 150
        if seq < done_seq:
            span = max(done_seq - ready_seq, 1)
            return open_t + 100 + (close_t - open_t - 200) * (seq - ready_seq) // span
        return close_t + (seq - done_seq + 1) * 200

    with (public / "lifecycle.jsonl").open("w") as f:
        for p in receipts:
            r = json.loads(p.read_text())
            st = r["status"]
            fact = r.get("fact")
            if fact and fact.get("k") == "log":
                fact = {"k": "log", "bytes": len(fact.get("line", "").encode())}
            line = {
                "seq": r["sequence"],
                "atMs": at_ms(r["sequence"]),
                "participant": participants.get(st["recipe"], st["role"]),
                "role": st["role"],
                "state": st["state"],
                "failure": st.get("failure"),
                "fact": fact,
            }
            f.write(json.dumps(line, separators=(",", ":")) + "\n")

    agents = sorted(s["participant"] for s in deployment["edge_slots"])
    plan = {
        "schema": "openswarm.plan/1",
        "live": True,
        "name": run,
        "spec": run,
        "world": {"name": config.get("task"), "seed": config.get("seed"), "durationS": config.get("durationS")},
        "agents": [{"agent": a.rsplit("/", 1)[-1], "slot": i + 1} for i, a in enumerate(agents)],
        "services": ["edge", "world", "gateway", "witness"],
        "sandbox": {"kind": "firecracker", "runtime": "firecracker"},
        "image": {
            "reference": Path(deployment["artifacts"]["guest-image"]["path"]).name,
            "digest": deployment["artifacts"]["guest-image"]["sha256"],
        },
        "host": {"name": run, "os": "linux"},
        "atMs": plan_at,
    }
    (public / "plan.json").write_text(json.dumps(plan, separators=(",", ":")) + "\n")

    with (public / "world" / "actions.jsonl").open("w") as f:
        for i in inputs:
            line = {"k": i["k"], "seq": i["seq"], "t": i["t"]}
            if i["k"] == "act":
                line["agent"] = i["agent"]
                line["a"] = (i.get("body") or {}).get("a")
                if i.get("req"):
                    line["req"] = i["req"]
            if i.get("why"):
                line["why"] = i["why"]
            f.write(json.dumps(line, separators=(",", ":")) + "\n")
    (public / "world" / "events.jsonl").write_bytes((record / "witness" / "events.jsonl").read_bytes())
    (public / "world" / "final.json").write_bytes((record / "witness" / "final.json").read_bytes())
    access = record / "edge" / "access.jsonl"
    if access.is_file():
        (public / "access.jsonl").write_bytes(access.read_bytes())

    with (public / "calls.jsonl").open("w") as f:
        for s in lines(record / "gateway" / "spend.jsonl"):
            agent = s["agent"]
            ns = agent.rsplit("/", 1)[0] if "/" in agent else None
            line = {k: v for k, v in s.items() if k not in ("usd", "nusd")}
            line["request"] = s["request"].rsplit("/", 1)[-1]
            if ns:
                line["ns"] = ns
            line["phase"] = "refused" if s.get("basis") == "refused" else "settled"
            f.write(json.dumps(line, separators=(",", ":")) + "\n")

    seal_at = at_ms(len(receipts) - 1) + 1500
    seal = {
        "schema": "openswarm.seal/1",
        "atMs": seal_at,
        "outcome": {
            "ok": controller.get("outcome") == "completed",
            "phase": controller.get("outcome") if controller.get("outcome") == "completed" else controller["drive"].get("phase"),
            "why": None if controller.get("outcome") == "completed" else controller["drive"].get("failure"),
            "closeReason": final.get("closeReason"),
        },
        "wallMs": seal_at - plan_at,
        "verdict": {"match": replay.get("match"), "by": "witness"},
        "agents": controller.get("agents"),
    }
    seal["files"] = seal_files(public)
    (public / "seal.json").write_text(json.dumps(seal, separators=(",", ":")) + "\n")


def seal_files(public):
    """The seal's file table, as `seal_files` in the collector's `source.rs` builds it: every regular
    file of `public/` and one level below, but `seal.json` and dot files, named from the run directory,
    sorted by name."""
    table = {}
    for p in sorted(public.rglob("*")):
        rel = p.relative_to(public)
        if len(rel.parts) > 2 or any(part.startswith(".") for part in rel.parts):
            continue
        if p.is_symlink() or not p.is_file() or rel.as_posix() == "seal.json":
            continue
        table["public/" + rel.as_posix()] = "sha256:" + hashlib.sha256(p.read_bytes()).hexdigest()
    return dict(sorted(table.items()))


def reseal(out):
    seal_path = Path(out) / "public" / "seal.json"
    seal = json.loads(seal_path.read_text())
    seal["files"] = seal_files(Path(out) / "public")
    seal_path.write_text(json.dumps(seal, separators=(",", ":")) + "\n")


if __name__ == "__main__":
    if sys.argv[1] == "seal-files":
        reseal(sys.argv[2])
    else:
        main(*sys.argv[1:3])
