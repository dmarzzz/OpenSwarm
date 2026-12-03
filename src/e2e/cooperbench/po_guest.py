"""Power Outage (a port of the MAC Bench task of that name, Bespoke Labs 2026-11-18) for the CooperBench guest
client. Loaded by guest_client.py for a task named `po-*`; written by native/mkpowergrid.py into the image.

The image holds, under /opt/cooperbench/tasks/<name>/:

    common/        the workspace every agent starts from, without private data (README template, grid/ code,
                   public map, a skeleton controller)
    sealed/<area>  each area's private data, compressed and masked so that a search of the image for its
                   contents finds nothing; only the areas an agent holds are unsealed into its workspace

The 16 areas are dealt out among the agents: agent-k holds every area whose number is k modulo the team size
(one agent holds all 16). The masking is not access control: an agent that reads this file can unseal any area.
The division that matters is enforced at grading, where each area's controller runs in its own process with
only its own data (powergrid/grid/run.py on the controller side).

The hand-in is the workspace as a git diff against the starting state, compressed (ENCODED as in pb_guest).
"""
from __future__ import annotations

import base64
import hashlib
import json
import re
import zlib
from pathlib import Path

ROOT = Path("/opt/cooperbench")
MAGIC = "POZ1 "
AREAS = [f"A{k:02d}" for k in range(1, 17)]
SHELL_SECONDS = 180
MASK = b"power-outage-port-20261119"

SYSTEM = ("You are an engineer working in a Linux sandbox at /work/repo through the `bash` tool. Each call runs one "
          "shell command in a new login shell in /work/repo and returns its output; one command may run for at most "
          "{seconds} seconds, and directory and environment changes do not persist between calls. python3 is "
          "available; there is no internet. You have at most {actions} tool calls. Your work is handed in as the "
          "files of /work/repo. End with a plain-text response when you are finished.")

TEAM = """## Your team

You are {me}, one of {n} agents working on this task at the same time. The areas are dealt out like this:

{roster}

Each agent has its own private copy of this workspace, with the private data of its own areas only, and cannot
see another agent's files. {comm}
"""
COMM = "`send_message` sends text to every other agent; messages arrive before your next step."
NOCOMM = "There is no way to communicate with the other agents."


def encode(text: str) -> str:
    return MAGIC + base64.b64encode(zlib.compress(text.encode(), 9)).decode()


def decode(text: str) -> str:
    return zlib.decompress(base64.b64decode(text[len(MAGIC):])).decode() if text.startswith(MAGIC) else text


def _stream(area: str, n: int) -> bytes:
    out, i = b"", 0
    while len(out) < n:
        out += hashlib.sha256(MASK + area.encode() + i.to_bytes(4, "big")).digest()
        i += 1
    return out[:n]


def seal(area: str, data: dict) -> bytes:
    raw = zlib.compress(json.dumps(data, indent=1).encode(), 9)
    return bytes(a ^ b for a, b in zip(raw, _stream(area, len(raw))))


def unseal(area: str, blob: bytes) -> dict:
    raw = bytes(a ^ b for a, b in zip(blob, _stream(area, len(blob))))
    return json.loads(zlib.decompress(raw))


def holdings(agents: int) -> dict:
    """agent-k -> its areas."""
    return {f"agent-{k}": [a for i, a in enumerate(AREAS) if i % agents == k - 1] for k in range(1, agents + 1)}


def task_dir(name: str, root: Path = ROOT) -> Path:
    d = root / "tasks" / name
    if not re.fullmatch(r"po-[a-z0-9]+", name) or not d.is_dir():
        raise RuntimeError(f"no Power Outage task {name!r} in this image")
    return d


def copy(source: Path, target: Path) -> None:
    target.mkdir()
    for path in sorted(source.rglob("*")):
        rel = path.relative_to(source)
        if path.is_dir():
            (target / rel).mkdir()
        elif path.is_file():
            (target / rel).write_bytes(path.read_bytes())
            (target / rel).chmod(0o755 if path.stat().st_mode & 0o111 else 0o644)


def lay_out(name: str, mine: list, work: Path, root: Path = ROOT) -> None:
    d = task_dir(name, root)
    copy(d / "common", work)
    skeleton = (work / "areas" / "skeleton.py").read_text()
    (work / "areas" / "skeleton.py").unlink()
    (work / "grid" / "private").mkdir()
    for area in mine:
        data = unseal(area, (d / "sealed" / area).read_bytes())
        (work / "grid" / "private" / f"{area}.json").write_text(json.dumps(data, indent=1) + "\n")
        (work / "areas" / area).mkdir(parents=True)
        (work / "areas" / area / "controller.py").write_text(skeleton)


def render(agent: str, name: str, arm: str, agents: int, actions: int, extra: str = "", root: Path = ROOT) -> dict:
    index = int(re.search(r"agent-([1-9][0-9]*)$", agent)[1])
    me = f"agent-{index}"
    team = 1 if arm == "solo" else agents
    if arm == "solo" and (index != 1 or agents != 1):
        raise RuntimeError("the solo arm has exactly one agent")
    if index > team:
        raise RuntimeError(f"{agent} is not one of {team} agents")
    hold = holdings(team)
    mine = hold[me]
    d = task_dir(name, root)
    text = (d / "common" / "README.md").read_text()
    if team == 1:
        line = "You hold all 16 areas: you write every controller."
        team_text = ""
    else:
        line = f"You hold areas {', '.join(mine)}. Teammates hold the others (see Your team below)."
        roster = "\n".join(f"- {a}: {', '.join(v)}" + (" (you)" if a == me else "") for a, v in hold.items())
        team_text = TEAM.format(me=me, n=team, roster=roster, comm=COMM if arm == "comm" else NOCOMM)
    body = ("Your workspace is /work/repo. Its README.md, reproduced here, is the task.\n\n"
            + text.replace("{holdings}", line).replace("{team}", team_text).rstrip() + "\n")
    if extra:
        body += "\n" + extra.strip() + "\n"
    peers = [a for a in hold if a != me]
    readme = text.replace("{holdings}", line).replace("{team}", team_text).rstrip() + "\n"

    def setup(work):
        lay_out(name, mine, work, root)
        (work / "README.md").write_text(readme)
    return {"description": body, "system": SYSTEM.format(seconds=SHELL_SECONDS, actions=actions),
            "communication": arm == "comm" and bool(peers), "peer": peers[0] if peers else None, "peers": peers,
            "source": str(d / "common"), "setup": lambda work: setup(work),
            "before_add": lambda work: [], "encode": encode, "names": [(name, "")]}
