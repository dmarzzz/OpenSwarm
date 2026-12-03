#!/usr/bin/env python3
"""A simulated first-time user: an LLM agent given only a fresh droplet, the README and a goal.

    python3 -I src/e2e/newcomer/persona/persona.py --out DIR --ssh-cidr IP/32 [--minutes 100]

1. Leases a fresh droplet through `openswarm-cloud up --no-setup` (Ubuntu 24.04, KVM, nothing else).
2. Puts a fresh clone of the repository at /root/OpenSwarm and the provider key at
   /root/.config/openswarm/openai.key (0600, sent over SSH stdin, never argv).
3. Builds a workspace on this machine holding only README.md, `ds` (the droplet shell, ds.py, which
   refuses and logs reads of src/ files the README does not link) and `note` (milestones and confusion).
4. Runs Codex CLI (`codex exec --json`, isolated CODEX_HOME, model gpt-6.1-sol) with the goal. The
   agent's own key reaches Codex through the environment of the child process, read from the key file
   here; it is never on a command line.
5. Audits the transcript (every command, refusals, commands that bypassed `ds`), derives milestone times,
   collects the agent's own friction.md, redacts and scans for key bytes, and tears the droplet down with
   the provider's 404 readback, even on failure.

Outputs in DIR: transcript.jsonl (trimmed), commands.jsonl, notes.jsonl, friction.md, persona.json.
"""

from __future__ import annotations

import argparse
import json
import os
import re
import shutil
import subprocess
import sys
import time
from pathlib import Path

HERE = Path(__file__).resolve().parent
REPO = HERE.parents[3]
GOAL = ("rerun the lab's mapnet experiment with inventedPenalty=4 on 50 real agents and compare it with the "
        "lab's result")

PROMPT = """You are a researcher who has never seen OpenSwarm before. Your goal: {goal}.

Your setup:
- A fresh Ubuntu 24.04 droplet (32 vCPUs, 128 GB RAM, /dev/kvm, root) on which nothing is installed but
  the OS. A fresh clone of the OpenSwarm repository is at /root/OpenSwarm.
- You reach the droplet ONLY through `./ds '<shell command>'` from this directory. It is one persistent
  root terminal: the working directory and exported variables carry over between calls; it starts in
  /root/OpenSwarm. Long commands are fine (an hour per call at most); for longer ones start them in the
  background on the droplet (nohup ... > log 2>&1 &) and poll the log.
- README.md (the repository's README) is in this directory. You may read it and the documents it links,
  any `.toml` spec file, and the `--help` output of any command. You may NOT read other source code or
  documents under src/ (the harness refuses such reads and records them). Do not use this machine's shell
  for anything except ./ds, ./note, reading README.md and writing friction.md.
- Your OpenAI API key for the model provider is in the droplet file /root/.config/openswarm/openai.key
  (mode 0600). Never print it, never put it on a command line; pass it as a file.
- Money is not a concern; any spend is fine.

As you work, log every point of confusion (an error you did not expect, a retry, a doc you had to hunt
for, a missing command) with `./note confusion '<what happened>'`, and each goal milestone you reach with
`./note milestone '<what>'` (for example: built, spec ready with the knob, check passed, run started, run
finished, compared).

You have {minutes} minutes of wall time in total. Work steadily toward the goal. When you finish, or when
you are truly stuck or out of time, write friction.md in this directory: what you did, how far you got,
the result (your score next to the lab's, if you got one), and your top friction points ranked from worst
to least bad, each with what happened, how much time it cost, and what would have fixed it (a doc, a
command, an error message). Then stop."""


def run(argv, **kw):
    return subprocess.run(argv, capture_output=True, text=True, **kw)


def last_json(text: str):
    for i in [m.start() for m in re.finditer(r"^\{", text.strip(), re.M)][::-1]:
        try:
            return json.loads(text.strip()[i:])
        except ValueError:
            continue
    return None


def readme_links(readme: str) -> list:
    links = set()
    for target in re.findall(r"\]\(([^)#\s]+)(?:#[^)]*)?\)", readme):
        if "://" not in target:
            links.add(os.path.normpath(target))
    return sorted(links)


MILESTONES = [  # (name, predicate over one ds log entry), first match wins; --help never counts
    ("toolchain", lambda e: e.get("exit") == 0 and re.search(r"rustup (toolchain )?install|cargo --version", e["cmd"])),
    ("built", lambda e: e.get("exit") == 0 and re.search(r"cargo (build|run)[^|;]*--release", e["cmd"])
     and "--help" not in e["cmd"]),
    ("knob_set", lambda e: e.get("exit") == 0 and re.search(r"inventedPenalty\D{0,6}4", e["cmd"])),
    ("check_passed", lambda e: e.get("exit") == 0 and re.search(r"\bcheck\s+\S+\.toml", e["cmd"])
     and '"ok":true' in e.get("out_tail", "").replace(" ", "")),
    ("run_started", lambda e: re.search(r"openswarm(-host)?\s+(setup|run)\s+[^-]|\s--\s+run\s", e["cmd"])
     and "--help" not in e["cmd"]),
    ("run_completed", lambda e: e.get("exit") == 0 and re.search(
        r'"?status"?\W+completed|export_acceptance_passed"?\W+true|world_replay_match"?\W+true',
        e.get("out_tail", ""), re.I)),
]


class Persona:
    def __init__(self, a):
        self.a = a
        self.out = Path(a.out).resolve()
        self.out.mkdir(parents=True, exist_ok=True)
        self.ws = Path(a.workspace).resolve()
        self.key = Path(a.key_file).expanduser()
        k = self.key.read_text().strip()
        self.secrets = [k, k[: len(k) // 2], k[len(k) // 2:]]
        self.record = {"schema": "openswarm.e2e.newcomer.persona.v1", "goal": GOAL, "model": a.model,
                       "agent": "codex-cli exec", "droplet": {"run_id": a.client_id, "size": a.size}}

    def red(self, s: str) -> str:
        for x in self.secrets:
            s = s.replace(x, "<REDACTED>")
        return s

    def cloud(self, *argv, timeout=1800):
        return run([sys.executable, "-I", self.a.cloud, *argv], timeout=timeout)

    def ssh(self, script: str, stdin: bytes | None = None, timeout=600):
        argv = self.sshv + (["bash", "-c", script] if stdin is not None else ["bash", "-l", "-s"])
        return subprocess.run(argv, input=stdin if stdin is not None else script.encode(),
                              capture_output=True, timeout=timeout)

    def prepare(self):
        t0 = time.time()
        p = self.cloud("up", self.a.client_id, "--no-setup", "--openswarm", self.a.openswarm, "--ssh-cidr",
                       self.a.ssh_cidr, "--size", self.a.size, "--ttl", self.a.ttl)
        reply = last_json(p.stdout)
        if p.returncode != 0 or not reply:
            raise RuntimeError(f"lease failed: {self.red(p.stdout[-800:] + p.stderr[-800:])}")
        h = dict(zip(reply["host"][0::2], reply["host"][1::2]))
        self.sshv = ["ssh", "-i", h["--identity"], "-o", f"UserKnownHostsFile={h['--known-hosts']}", "-o",
                     "StrictHostKeyChecking=yes", "-o", "BatchMode=yes", "-o", "ServerAliveInterval=30",
                     h["--host"]]
        self.record["droplet"]["host"] = h["--host"]
        for _ in range(60):
            if self.ssh("true", timeout=30).returncode == 0:
                break
            time.sleep(5)
        bundle = self.out.parent / f".{self.a.client_id}.bundle"
        run(["git", "-C", self.a.openswarm, "bundle", "create", str(bundle), self.a.ref], check=True)
        self.record["source_commit"] = run(["git", "-C", self.a.openswarm, "rev-parse", self.a.ref]).stdout.strip()
        assert self.ssh("cat > /root/OpenSwarm.bundle", bundle.read_bytes()).returncode == 0
        bundle.unlink()
        r = self.ssh("cloud-init status --wait >/dev/null 2>&1; apt-get install -yq git >/dev/null 2>&1; "
                     "git clone -q /root/OpenSwarm.bundle /root/OpenSwarm && rm /root/OpenSwarm.bundle && "
                     "git -C /root/OpenSwarm remote set-url origin https://github.com/dmarzzz/OpenSwarm.git", timeout=900)
        assert r.returncode == 0, r.stderr[-500:]
        r = self.ssh("umask 077; mkdir -p /root/.config/openswarm && cat > /root/.config/openswarm/openai.key && "
                     "chmod 600 /root/.config/openswarm/openai.key && stat -c %a /root/.config/openswarm/openai.key",
                     self.key.read_bytes())
        assert r.returncode == 0
        # the workspace: README.md, ds, note and nothing else
        if self.ws.exists():
            shutil.rmtree(self.ws)
        self.ws.mkdir(parents=True)
        readme = (Path(self.a.openswarm) / "README.md").read_text()
        (self.ws / "README.md").write_text(readme)
        shutil.copy(HERE / "ds.py", self.ws / "ds")
        os.chmod(self.ws / "ds", 0o755)
        (self.ws / "ds.json").write_text(json.dumps({"ssh": self.sshv, "allowed_docs": readme_links(readme),
                                                     "redact_file": str(self.key)}))
        (self.ws / "note").write_text(NOTE)
        os.chmod(self.ws / "note", 0o755)
        self.record["prepare_s"] = round(time.time() - t0, 1)

    def converse(self):
        home = self.out.parent / f".codexhome-{self.a.client_id}"
        home.mkdir(exist_ok=True)
        env = dict(os.environ, CODEX_HOME=str(home), CODEX_API_KEY=self.key.read_text().strip())
        env.pop("OPENAI_API_KEY", None)
        prompt = PROMPT.format(goal=GOAL, minutes=self.a.minutes)
        argv = ["codex", "exec", "-m", self.a.model, "--json", "--skip-git-repo-check", "-C", str(self.ws),
                "--dangerously-bypass-approvals-and-sandbox", "-c", f"model_reasoning_effort={self.a.effort}",
                prompt]
        self.t0 = time.time()
        raw = self.out / ".transcript.raw.jsonl"
        with open(raw, "wb") as f:
            try:
                p = subprocess.run(argv, env=env, stdout=f, stderr=subprocess.STDOUT, stdin=subprocess.DEVNULL,
                                   timeout=self.a.minutes * 60 + 600)
                self.record["agent_exit"] = p.returncode
            except subprocess.TimeoutExpired:
                self.record["agent_exit"] = "timeout"
        self.record["wall_minutes"] = round((time.time() - self.t0) / 60, 1)
        shutil.rmtree(home, ignore_errors=True)
        return raw

    def audit(self, raw: Path):
        lines, cmds, bypass = [], [], []
        allowed_local = re.compile(r"^(\./ds|\./note|cat README\.md|sed -n [0-9,]+p README\.md|head|grep [^|]* "
                                   r"README\.md|cat > friction\.md|cat <<|tee friction\.md|ls\b|pwd|wc)")
        for line in raw.read_text(errors="replace").splitlines():
            line = self.red(line)
            try:
                ev = json.loads(line)
            except ValueError:
                continue
            item = ev.get("item") or {}
            if item.get("type") == "command_execution":
                if ev["type"] == "item.completed":
                    inner = re.sub(r"^/bin/(z|ba)sh -lc ", "", item.get("command", "")).strip("'\"")
                    cmds.append({"cmd": inner[:500], "exit": item.get("exit_code")})
                    parts = [s.strip() for s in re.split(r";|&&", inner.split("./ds", 1)[0]) if s.strip()]
                    if "friction.md" not in inner and not all(allowed_local.match(s) for s in parts or [inner]):
                        bypass.append(inner[:300])
                    item = dict(item, aggregated_output=(item.get("aggregated_output") or "")[-2000:])
                    ev["item"] = item
                else:
                    continue
            lines.append(json.dumps(ev))
        (self.out / "transcript.jsonl").write_text("\n".join(lines) + "\n")
        raw.unlink()
        dslog = [json.loads(l) for l in (self.ws / "ds.log.jsonl").read_text().splitlines()] \
            if (self.ws / "ds.log.jsonl").exists() else []
        notes = [json.loads(l) for l in (self.ws / "notes.jsonl").read_text().splitlines()] \
            if (self.ws / "notes.jsonl").exists() else []
        (self.out / "commands.jsonl").write_text("".join(json.dumps(e) + "\n" for e in dslog))
        (self.out / "notes.jsonl").write_text("".join(json.dumps(n) + "\n" for n in notes))
        ms = {}
        for e in dslog:
            for name, pred in MILESTONES:
                if name not in ms and pred(e):
                    ms[name] = round((e["at"] - self.t0) / 60, 1)
        self.record.update(
            commands=len(dslog), local_commands=len(cmds),
            refused_reads=[{"cmd": e["cmd"][:200], "why": e["refused"]} for e in dslog if e.get("refused")],
            bypassed_ds=bypass, failed_commands=sum(1 for e in dslog if e.get("exit") not in (0, None)),
            milestones_minutes=ms,
            persona_milestones=[{"min": round((n["at"] - self.t0) / 60, 1), "text": n["text"]}
                                for n in notes if n["kind"] == "milestone"],
            confusions=[{"min": round((n["at"] - self.t0) / 60, 1), "text": n["text"]}
                        for n in notes if n["kind"] == "confusion"])
        fr = self.ws / "friction.md"
        if fr.exists():
            (self.out / "friction.md").write_text(self.red(fr.read_text()))
        self.record["friction_report"] = fr.exists()

    def down(self):
        p = self.cloud("down", self.a.client_id)
        c = (last_json(p.stdout) or {}).get("cleanup", {})
        self.record["teardown"] = {"exit": p.returncode, "verified": c.get("verified"),
                                   "readbacks": c.get("provider_readbacks"),
                                   "remaining": c.get("remaining_by_tag_or_name")}

    def go(self) -> int:
        raw = None
        ip = lambda: run(["curl", "-s", "-4", "--max-time", "10", "https://ifconfig.me"]).stdout.strip()
        self.record["egress_ip_start"] = ip()
        try:
            self.prepare()
            raw = self.converse()
            self.audit(raw)
        except Exception as e:  # noqa: BLE001 - recorded, then the droplet still goes down
            self.record["error"] = self.red(repr(e))[:800]
        finally:
            self.record["egress_ip_end"] = ip()
            self.down()
            text = self.red(json.dumps(self.record, indent=2, default=str))
            (self.out / "persona.json").write_text(text + "\n")
            leaks = [str(p) for p in self.out.rglob("*") if p.is_file()
                     and any(s.encode() in p.read_bytes() for s in self.secrets)]
            if leaks:
                for p in leaks:
                    Path(p).unlink()
                print("removed files holding key bytes:", leaks, file=sys.stderr)
            print(text)
        return 0 if self.record.get("teardown", {}).get("verified") else 1


NOTE = """#!/usr/bin/env python3
import json, sys, time, pathlib
if len(sys.argv) < 3 or sys.argv[1] not in ("milestone", "confusion"):
    print("usage: ./note milestone|confusion 'text'"); sys.exit(2)
with open(pathlib.Path(__file__).resolve().parent / "notes.jsonl", "a") as f:
    f.write(json.dumps({"at": time.time(), "kind": sys.argv[1], "text": " ".join(sys.argv[2:])[:2000]}) + "\\n")
print("noted")
"""


def main(argv=None) -> int:
    ap = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    ap.add_argument("--out", required=True)
    ap.add_argument("--workspace", default=None, help="the agent's local directory (default OUT/../persona-ws)")
    ap.add_argument("--ssh-cidr", required=True)
    ap.add_argument("--client-id", default=f"e2enc-persona-{time.strftime('%H%M')}")
    ap.add_argument("--size", default="g-32vcpu-128gb")
    ap.add_argument("--ttl", default="4h")
    ap.add_argument("--minutes", type=int, default=100)
    ap.add_argument("--model", default="gpt-6.1-sol")
    ap.add_argument("--effort", default="medium")
    ap.add_argument("--openswarm", default=str(REPO))
    ap.add_argument("--ref", default="HEAD")
    ap.add_argument("--key-file", default="~/.config/openswarm/openai.key")
    ap.add_argument("--cloud", default=os.path.expanduser(
        "~/openswarm-cloud/scripts/openswarm-cloud"))
    a = ap.parse_args(argv)
    a.workspace = a.workspace or str(Path(a.out).resolve().parent / "persona-ws")
    a.openswarm = str(Path(a.openswarm).expanduser().resolve())
    return Persona(a).go()


if __name__ == "__main__":
    sys.exit(main())
