#!/usr/bin/env python3
"""The newcomer journey of src/docs/WORLD_UX.md, timed and asserted step by step.

    python3 -I src/e2e/newcomer/journey.py --mode contract         --out DIR [--agents 50]
    python3 -I src/e2e/newcomer/journey.py --mode baseline-current --out DIR [--agents 50]

From a clean machine (a fresh DigitalOcean droplet leased through `openswarm-cloud up --no-setup`,
nothing installed but Ubuntu 24.04) it does what the README tells a newcomer, then the journey:

    new road-trust --from-lab mapnet-topo-stack-m1 -> params -> edit inventedPenalty=4 -> check
    -> play -> key set -> run (N real agents) -> compare --lab

`contract` runs the v2 verbs exactly as WORLD_UX.md names them. A verb the binary does not know is a
NOT_IMPLEMENTED failure; the journey still runs to the end. `baseline-current` maps each step onto
today's commands (catalog spec + sweep.py, `openswarm check`, `openswarm world test`, and
`openswarm-cloud world` from the operator's machine for the run) so today's experience is measured
honestly. Statuses: PASS, FAIL, NOT_IMPLEMENTED, MANUAL (done today, but by a workaround with no
verb: it does not count as a pass of the contract), SKIPPED (an earlier step it needs failed).

Every step is timed against WORLD_UX's performance table, its output is captured (bounded) and the
provider key's bytes are redacted from everything written. The scorecard is printed and written to
OUT/scorecard.json; per-step logs go to OUT/steps/. Standard library only (Python 3.9+).
"""

from __future__ import annotations

import argparse
import json
import os
import re
import shlex
import subprocess
import sys
import time
from pathlib import Path

HERE = Path(__file__).resolve().parent
REPO = HERE.parents[2]
CAP = 64 * 1024  # bytes of stdout/stderr kept per step
# a lab experiment with lab runs (its measures ship as the catalog's fixture), so `compare --lab` has the lab's
# numbers to show beside the record's own; mapnet-v4-m1-r1 had none
LAB_ID = "mapnet-topo-stack-m1"
KNOB, KNOB_VALUE = "inventedPenalty", 4

# WORLD_UX.md "Performance budget" (seconds). install has no row: "a first run builds nothing" and the
# kit is prebuilt, so the contract budget is a binary download; 120 s is this test's assumption.
BUDGET = {"install": 120.0, "new": 0.2, "params": 0.05, "edit": None, "check": 1.0,
          "play": 5.0, "key": 1.0, "run_plan": 1.0, "run": 180.0, "compare": 1.0, "compare_play": 1.0}
# WORLD_UX.md "Build order" slice that owns each step.
SLICE = {"install": "M6/M7 release (prebuilt binary + kit, 'Kits and world drives')",
         "new": "2 projects and play", "params": "1 knobs", "edit": "1 knobs ('Kinds of change')",
         "check": "1 knobs (extended check)", "check_typo": "1 knobs (accept: nearest knob)",
         "check_range": "1 knobs (accept: out-of-range refused)", "play": "2 projects and play",
         "key": "verbs: key set", "run_plan": "4 run anywhere (--plan)",
         "run": "4 run anywhere + 5 target plugins (--on do)", "compare": "6 sweep, compare, repeat",
         "sweep": "6 sweep (played arms, matched seeds)", "sweep_invalid": "6 sweep (accept: invalid arm refused)",
         "compare_play": "6 compare (play records, no cloud)", "repeat": "6 repeat (by digest)",
         "mod": "7 code mods (flattened, built < 1 s)",
         "sweep_on": "6 sweep + 4 run anywhere (sweep --on: arms on one lease)",
         "journey": "final acceptance (5-minute journey)"}
UNKNOWN_VERB = re.compile(r"unrecognized subcommand|unexpected argument|invalid value .* for '<COMMAND>'|"
                          r"no such (sub)?command|unknown (sub)?command", re.I)


# ----------------------------------------------------------------------------------------------- utils
class Redactor:
    """Removes the provider key's bytes (and its base64-ish halves) from anything we keep."""

    def __init__(self, key_file: Path | None):
        self.secrets = []
        if key_file and key_file.is_file():
            k = key_file.read_text().strip()
            if k:
                self.secrets = [k, k[: len(k) // 2], k[len(k) // 2:]] if len(k) >= 24 else [k]

    def __call__(self, text: str) -> str:
        for s in self.secrets:
            text = text.replace(s, "<REDACTED-KEY>")
        return text

    def clean(self, path: Path) -> list:
        """Paths under `path` that still hold key bytes (must be empty before anything is filed)."""
        bad = []
        for p in path.rglob("*"):
            if p.is_file():
                data = p.read_bytes()
                if any(s.encode() in data for s in self.secrets if len(s) >= 12):
                    bad.append(str(p))
        return bad


def tail(text: str, n: int = CAP) -> str:
    return text if len(text) <= n else f"[... {len(text) - n} bytes cut ...]\n" + text[-n:]


class Host:
    """Somewhere to run the newcomer's shell: a leased droplet over SSH, or this machine."""

    def __init__(self, ssh: list | None):
        self.ssh = ssh

    def sh(self, script: str, timeout: float, stdin_data: bytes | None = None):
        if self.ssh:
            # the script goes in on stdin, never on argv; a file-carrying step uses stdin_data instead
            argv = self.ssh + (["bash", "-l", "-c", shlex.quote(script)] if stdin_data is not None
                               else ["bash", "-l", "-s"])
            data = stdin_data if stdin_data is not None else script.encode()
        else:
            argv, data = ["bash", "-c", script], stdin_data
        t0 = time.monotonic()
        try:
            p = subprocess.run(argv, input=data, capture_output=True, timeout=timeout)
            code, out, err = p.returncode, p.stdout.decode(errors="replace"), p.stderr.decode(errors="replace")
        except subprocess.TimeoutExpired as e:
            code, out = 124, (e.stdout or b"").decode(errors="replace")
            err = (e.stderr or b"").decode(errors="replace") + f"\n[timeout after {timeout:.0f} s]"
        return code, out, err, time.monotonic() - t0


def ssh_argv(host_args: list) -> list:
    """`--host root@IP --identity K --known-hosts KH` (openswarm-cloud's own target) -> ssh argv."""
    a = dict(zip(host_args[0::2], host_args[1::2]))
    return ["ssh", "-i", a["--identity"], "-o", f"UserKnownHostsFile={a['--known-hosts']}",
            "-o", "StrictHostKeyChecking=yes", "-o", "BatchMode=yes", "-o", "ConnectTimeout=20",
            "-o", "ServerAliveInterval=30", a["--host"]]


# ------------------------------------------------------------------------------------------- journey
class Journey:
    def __init__(self, args):
        self.args = args
        self.out = Path(args.out).resolve()
        (self.out / "steps").mkdir(parents=True, exist_ok=True)
        self.red = Redactor(Path(args.key_file).expanduser() if args.key_file else None)
        self.steps: list[dict] = []
        self.failed: set[str] = set()
        self.facts: dict = {}
        self.teardown: dict = {}
        self.host: Host | None = None
        self.t_start = time.time()
        # --client local: this machine, its environment (the `openswarm` on PATH, OPENSWARM_DEV_ROOT, the
        # operator's target allowlist) and a work directory under OUT
        local = getattr(args, "client", "droplet") == "local" or getattr(args, "no_cloud", False)
        self.env = "" if local else ENV
        self.work = str(self.out / "work") if local else "/root/work"
        self.repo = args.openswarm if local else "/root/OpenSwarm"

    # one step ---------------------------------------------------------------------------------
    def record(self, name, status, seconds, note="", code=None, out="", err="", cmd="", budget_key=None):
        budget = BUDGET.get(budget_key or name)
        net = None if seconds is None else max(0.0, seconds - getattr(self, "overhead", 0.0))
        over = budget is not None and net is not None and net > budget
        row = {"step": name, "slice": SLICE.get(name, ""), "status": status,
               "seconds": None if seconds is None else round(seconds, 3),
               "net_seconds": None if net is None else round(net, 3), "budget_s": budget,
               "within_budget": None if budget is None or seconds is None else not over,
               "exit": code, "note": self.red(note)[:600], "cmd": self.red(cmd)[:400]}
        self.steps.append(row)
        if status in ("FAIL", "NOT_IMPLEMENTED", "SKIPPED"):
            self.failed.add(name)
        (self.out / "steps" / f"{len(self.steps):02d}-{name}.log").write_text(
            f"$ {self.red(cmd)}\n# exit {code}  {row['seconds']} s  {status}\n# {self.red(note)}\n"
            f"--- stdout\n{self.red(tail(out))}\n--- stderr\n{self.red(tail(err))}\n")
        flag = "" if row["within_budget"] in (None, True) else f" (over {budget} s budget)"
        print(f"[{status:>15}] {name:<12} {row['seconds']}s{flag}  {row['note'][:140]}", flush=True)
        return row

    def needs(self, name, *deps) -> bool:
        missing = [d for d in deps if d in self.failed]
        if missing:
            self.record(name, "SKIPPED", None, f"needs {', '.join(missing)}")
            return False
        return True

    def run_verb(self, name, script, timeout=600.0, expect=(), budget_key=None, ok_status="PASS",
                 stdin_data=None, note=""):
        """Run `script` on the newcomer's host; classify unknown verbs as NOT_IMPLEMENTED."""
        code, out, err, secs = self.host.sh(script, timeout, stdin_data)
        both = out + err
        if code != 0 and UNKNOWN_VERB.search(both):
            return self.record(name, "NOT_IMPLEMENTED", secs, "not implemented: " + first_error(both),
                               code, out, err, script, budget_key)
        if code != 0:
            return self.record(name, "FAIL", secs, f"exit {code}: " + first_error(both), code, out, err,
                               script, budget_key)
        missing = [e for e in expect if not re.search(e, both, re.I | re.M)]
        if missing:
            return self.record(name, "FAIL", secs, "output lacks " + ", ".join(missing), code, out, err,
                               script, budget_key)
        return self.record(name, ok_status, secs, note, code, out, err, script, budget_key)

    # the client machine ------------------------------------------------------------------------
    def cloud(self, *argv, timeout=3600.0, log=None):
        cmd = [sys.executable, "-I", self.args.cloud, *argv]
        p = subprocess.run(cmd, capture_output=True, text=True, timeout=timeout)
        if log:
            Path(log).write_text(self.red(p.stdout + "\n--- stderr\n" + tail(p.stderr)))
        return p

    def lease_client(self):
        if self.args.client == "local":
            self.host = Host(None)
            self.record("lease", "PASS", 0.0, "client = this machine (--client local)")
            return
        t0 = time.monotonic()
        p = self.cloud("up", self.args.client_id, "--no-setup", "--openswarm", self.args.openswarm,
                       "--ssh-cidr", self.args.ssh_cidr, "--size", self.args.client_size,
                       "--ttl", self.args.ttl, timeout=1800, log=self.out / "steps" / "lease-cloud.log")
        reply = last_json(p.stdout)
        if p.returncode != 0 or not reply or "host" not in reply:
            self.record("lease", "FAIL", time.monotonic() - t0, f"openswarm-cloud up exit {p.returncode}",
                        p.returncode, p.stdout, p.stderr, "openswarm-cloud up --no-setup")
            raise SystemExit(self.finish())
        self.host = Host(ssh_argv(reply["host"]))
        for _ in range(60):  # a new droplet answers the provider before its sshd is up
            if self.host.sh("true", 30)[0] == 0:
                break
            time.sleep(5)
        # each remote step pays one SSH round trip; budgets are judged on the time net of it
        self.overhead = sorted(self.host.sh("true", 30)[3] for _ in range(5))[2]
        self.facts["ssh_round_trip_s"] = round(self.overhead, 3)
        self.facts["client"] = {"run_id": self.args.client_id, "size": self.args.client_size,
                                "host": reply["host"][1]}
        self.record("lease", "PASS", time.monotonic() - t0,
                    f"fresh {self.args.client_size} droplet {reply['host'][1]} (not part of the journey)")

    def down_client(self):
        if self.args.client == "local" or "client" not in self.facts:
            return
        p = self.cloud("down", self.args.client_id, timeout=1800, log=self.out / "steps" / "down-cloud.log")
        reply = last_json(p.stdout) or {}
        c = reply.get("cleanup", reply)
        self.teardown[self.args.client_id] = {"exit": p.returncode, "verified": c.get("verified"),
                                              "readbacks": c.get("provider_readbacks"),
                                              "remaining": c.get("remaining_by_tag_or_name")}

    # install -----------------------------------------------------------------------------------
    def install(self):
        """README "Quickstart": no published binaries, so build from source with rustup, uv and just."""
        ref = self.args.ref
        bundle = self.out / "openswarm.bundle"
        subprocess.run(["git", "-C", self.args.openswarm, "bundle", "create", str(bundle), ref],
                       check=True, capture_output=True)
        self.facts["source"] = {"ref": ref, "commit": subprocess.run(
            ["git", "-C", self.args.openswarm, "rev-parse", ref], capture_output=True, text=True).stdout.strip()}
        t0 = time.monotonic()
        code, out, err, _ = self.host.sh("cat > /root/OpenSwarm.bundle", 600, bundle.read_bytes())
        bundle.unlink()
        if code != 0:
            return self.record("install", "FAIL", time.monotonic() - t0, "could not copy the clone", code,
                               out, err, "copy bundle")
        if self.args.mode == "contract":
            # the contract: a published binary. There is none (README: "There are no published binaries").
            c2, o2, e2, s2 = self.host.sh(
                "curl -fsSL https://github.com/dmarzzz/OpenSwarm/releases/latest/download/openswarm-x86_64-linux "
                "-o /usr/local/bin/openswarm", 60)
            if c2 == 0:
                self.host.sh("chmod +x /usr/local/bin/openswarm", 30)
                return self.record("install", "PASS", s2 + (time.monotonic() - t0), "prebuilt binary", c2, o2, e2)
        script = INSTALL.format(agents=self.args.agents)
        code, out, err, secs = self.host.sh(script, 3600)
        secs = time.monotonic() - t0
        if code != 0:
            return self.record("install", "FAIL", secs, "build from source failed: " + first_error(out + err),
                               code, out, err, "README Quickstart (see INSTALL in journey.py)")
        if self.args.mode == "contract":
            return self.record("install", "FAIL", secs, "no published binary or kit (README: 'There are no "
                               "published binaries'); built from source instead so later steps can run",
                               code, out, err, "README Quickstart")
        return self.record("install", "MANUAL", secs, "built from source per README Quickstart (clone, "
                           "rustup, uv sync, cargo build --release)", code, out, err, "README Quickstart")

    def install_local(self):
        """--client local --install-from BINARY: the prebuilt `openswarm` copied into a fresh prefix, nothing else.
        Every later step runs with that prefix first on PATH, no OPENSWARM_DEV_ROOT and an empty cache, so the
        binary works from what it carries (host workflow, catalog, SDK, kit source), not from a checkout."""
        src = Path(self.args.install_from).expanduser().resolve()
        prefix = self.out / "newcomer"
        binary = prefix / "bin" / "openswarm"
        script = (f"rm -rf {shlex.quote(str(prefix))} && mkdir -p {shlex.quote(str(binary.parent))} && "
                  f"install -m 0755 {shlex.quote(str(src))} {shlex.quote(str(binary))} && export PATH={shlex.quote(str(prefix / 'bin'))}:$PATH && "
                  "unset OPENSWARM_DEV_ROOT && test \"$(command -v openswarm)\" = " + shlex.quote(str(binary)) +
                  " && openswarm --version")
        self.env = (f"export PATH={shlex.quote(str(prefix / 'bin'))}:$PATH "
                    f"OPENSWARM_CACHE={shlex.quote(str(prefix / 'cache'))}; unset OPENSWARM_DEV_ROOT; ")
        code, out, err, secs = self.host.sh(script, 120)
        self.facts["install"] = {"from": str(src), "sha256": sha256_of(src), "prefix": str(prefix),
                                 "no_checkout": "OPENSWARM_DEV_ROOT unset; the binary uses the tree it carries"}
        if code != 0:
            return self.record("install", "FAIL", secs, "exit %d: %s" % (code, first_error(out + err)), code, out,
                               err, script)
        return self.record("install", "PASS", secs, f"prebuilt binary {out.strip()[:80]} into {prefix}/bin, "
                           "nothing else (no checkout, no uv, no Rust)", code, out, err, script)

    # contract ----------------------------------------------------------------------------------
    def contract(self):
        """Every verb is probed on its own: if `new` is missing the test seeds the project from the
        catalog spec (recorded), so `params`, `check`, `play`, ... each report their own status."""
        A = self.args.agents
        W, E = self.work, self.env
        self.host.sh(f"mkdir -p {W}", 30)
        self.run_verb("new", f"{E}cd {W} && openswarm new road-trust --from-lab {LAB_ID} && "
                      "test -f road-trust/openswarm.toml && test -f road-trust/openswarm.lock")
        if "new" in self.failed:
            self.host.sh(f"mkdir -p {W}/road-trust && cp {self.repo}/src/worlds/mapnet/specs/"
                         f"v2-peers.toml {W}/road-trust/openswarm.toml", 30)
            self.facts["seeded_project"] = "new failed: road-trust/openswarm.toml seeded from v2-peers.toml"
        P = f"{E}cd {W}/road-trust && "
        self.run_verb("params", P + "openswarm params",
                      expect=(KNOB, r"\bint\b", r"\b(lab|default)\b", r"\bcurrent\b"))
        code, out, err, secs = self.host.sh(P + EDIT.format(knob=KNOB, value=KNOB_VALUE, agents=A), 30)
        self.record("edit", "PASS" if code == 0 else "FAIL", secs,
                    f"world.params.{KNOB} = {KNOB_VALUE}, agents.count = {A}" if code == 0
                    else first_error(out + err), code, out, err, "edit openswarm.toml (python)")
        self.run_verb("check", P + "openswarm check")
        # slice 1 acceptance: a typo names the nearest knob; an out-of-range value is refused
        self.negative("check_typo", P + "sed 's/inventedPenalty *=/inventedPenalt =/' openswarm.toml "
                      "> typo.toml && openswarm check typo.toml", r"inventedPenalty")
        self.negative("check_range", P + "sed 's/inventedPenalty *= *4/inventedPenalty = 100000/' "
                      "openswarm.toml > range.toml && openswarm check range.toml",
                      r"range|max|at most|<=|between")
        self.host.sh(P + "openswarm play >/dev/null 2>&1", 600)  # cold; the budget is warm
        self.run_verb("play", P + "openswarm play", timeout=600,
                      expect=(r"determinis", r"standing|rank|score", r"replay"))
        # slice 6 without a cloud: played arms with matched seeds, an invalid arm refused before
        # anything, the arms compared beside the lab, a record repeated by digest
        self.run_verb("sweep", P + f"openswarm sweep --play --vary 'world.params.{KNOB}=[1, {KNOB_VALUE}]'",
                      timeout=600, expect=(r"seeds matched", r"2 of 2 arms ok"))
        self.negative("sweep_invalid", P + f"openswarm sweep --play --vary 'agents.count=[{A}, {A + 1}]'",
                      r"sweep arm 2 .*invalid")
        self.run_verb("compare_play", P + "openswarm compare runs/sweeps/* --lab", timeout=120,
                      expect=(r"derived|lab-equivalent", r"\blab\b", r"scripted|mock|real", r"lab: \d+ runs"))
        self.run_verb("repeat", P + "openswarm repeat \"$(ls -d runs/sweeps/*/v1/play | head -n 1)\" --plan",
                      timeout=120, expect=(r"resolved by digest", r"replay"))
        # slice 7: a code mod, flattened with its base, built and played
        self.run_verb("mod", f"{E}cd {W} && openswarm new road-mod --from mapnet --code && cd road-mod && "
                      "openswarm build && openswarm play --host-dev --agents 8 --seconds 60", timeout=600,
                      expect=(r'"base":\{"bundle_sha256"|"base":\{"catalog"', r"determinism: PASS"))
        if getattr(self.args, "no_cloud", False):
            for name in ("key", "run_plan", "run", "compare"):
                self.record(name, "SKIPPED", None, "--no-cloud: needs a provider key and a run host")
            return
        kf = Path(self.args.key_file).expanduser()
        T = self.args.target
        self.run_verb("key", P + "openswarm key set openai", stdin_data=kf.read_bytes(), timeout=60,
                      expect=(r"stored",))
        self.run_verb("run_plan", P + f"openswarm run --on {T} --plan", timeout=120,
                      expect=(r"agents|cohort", r"mem|MiB|GiB", r"kit"))
        try:
            self.run_verb("run", P + f"openswarm run --on {T}", timeout=self.args.run_timeout,
                          expect=(r"completed", r"replay.*(match|ok)", r"refus\w*\W+0\b|0 refus"))
            self.run_verb("compare", P + "openswarm compare runs/ --lab", timeout=120,
                          expect=(r"derived|lab-equivalent", r"lab", r"real \(openai", r"lab: \d+ runs",
                                  r"replay\s+match"))
            if self.args.sweep_on:
                # slice 6 on a run host: two mock arms through run --on, one lease (the kit is already there)
                self.run_verb("sweep_on", P + f"openswarm sweep --on {T} --vary 'world.params.{KNOB}=[1, {KNOB_VALUE}]' "
                              "--set 'gateway.mode=\"mock\"' --set 'world.duration_s=120' && openswarm compare \"$(ls -td runs/sweeps/*/ | head -n 1)\"",
                              timeout=self.args.run_timeout, expect=(r"2 of 2 arms ok", r"native run|replay\s+match"))
        finally:
            # not a journey step: the run host always goes down, with the plugin's readback and OpenSwarm's re-probe
            code, out, err, secs = self.host.sh(P + f"openswarm down --on {T}", 1800)
            (self.out / "steps" / "down-target.log").write_text(self.red(out + "\n--- stderr\n" + tail(err)))
            reply = last_json(out) or {}
            self.teardown[f"target-{T}"] = {"exit": code, "state": reply.get("state"),
                                            "plugin_claim": reply.get("plugin_claim"), "reprobe": reply.get("reprobe")}

    def negative(self, name, script, must):
        code, out, err, secs = self.host.sh(script, 60)
        both = out + err
        if code == 0:
            return self.record(name, "FAIL", secs, "accepted a bad knob", code, out, err, script, "check")
        if not re.search(must, both, re.I):
            return self.record(name, "FAIL", secs, f"refused, but the message lacks /{must}/: "
                               + first_error(both), code, out, err, script, "check")
        return self.record(name, "PASS", secs, first_error(both), code, out, err, script, "check")

    # baseline-current --------------------------------------------------------------------------
    def baseline(self):
        A, R = self.args.agents, f"{ENV}cd /root/OpenSwarm && "
        # new: there is no verb. The catalog names no per-run spec; find the arms whose header cites v4.
        code, out, err, secs = self.host.sh(
            R + "mkdir -p /root/work/road-trust && grep -l 'v4-m' src/worlds/mapnet/specs/v2-*.toml && "
            "cp src/worlds/mapnet/specs/v2-peers.toml /root/work/road-trust/openswarm.toml", 60)
        self.record("new", "MANUAL" if code == 0 else "FAIL", secs,
                    f"no `new`; {LAB_ID} is not resolvable to one arm: the v2 arms' headers say 'v4-m*-r* "
                    "(identical game)'; took v2-peers (the arm native-luna-5 derives from)",
                    code, out, err, "grep + cp catalog spec")
        if self.needs("params", "new"):
            code, out, err, secs = self.host.sh(
                R + "sed -n '/^Parameters/,/^\"\"\"/p;/defaults *=/,/}/p' src/worlds/mapnet/world/task.py | head -80", 30)
            ok = code == 0 and KNOB in out
            self.record("params", "MANUAL" if ok else "FAIL", secs,
                        "no `params`; read the world source's docstring and defaults (lab value only, no "
                        "types, ranges or current value)" if ok else "knob not found in source",
                        code, out, err, "sed task.py")
        if self.needs("edit", "new"):
            sets = (f"--set world.params.{KNOB}={KNOB_VALUE} --set agents.count={A} --set "
                    f"world.teams='\"1x{A}\"' --set gateway.mode='\"openai\"'" + "".join(f" --set {shlex.quote(s)}" for s in self.args.set))
            code, out, err, secs = self.host.sh(
                R + f"rm -rf /tmp/sw && python3 src/worlds/sweep.py /root/work/road-trust/openswarm.toml {sets} "
                "--out /tmp/sw && cp /tmp/sw/*.toml src/worlds/mapnet/specs/e2e-road-trust.toml && "
                "cat src/worlds/mapnet/specs/e2e-road-trust.toml", 60)
            ok = code == 0 and re.search(rf"{KNOB}\s*=\s*{KNOB_VALUE}", out)
            self.record("edit", "MANUAL" if ok else "FAIL", secs,
                        "sweep.py --set (python 3.11+ needed; the spec must sit in specs/ for ../world)" if ok
                        else "sweep did not write the knob: " + first_error(out + err), code, out, err,
                        "sweep.py --set")
            if ok:
                self.spec_text = out
        if self.needs("check", "edit"):
            self.run_verb("check", R + "openswarm check src/worlds/mapnet/specs/e2e-road-trust.toml")
            for name, sub, must in (("check_typo", f"s/{KNOB} *=/inventedPenalt =/", KNOB),
                                    ("check_range", f"s/{KNOB} *= *4/{KNOB} = 100000/", r"range|max|at most")):
                self.negative(name, R + f"sed '{sub}' src/worlds/mapnet/specs/e2e-road-trust.toml > "
                              f"src/worlds/mapnet/specs/e2e-{name}.toml && openswarm check "
                              f"src/worlds/mapnet/specs/e2e-{name}.toml", must)
        if self.needs("play", "install"):
            wt = (R + "openswarm world test src/worlds/mapnet/world/task.py:MapNet --agents 50 --seconds 420")
            self.host.sh(wt + " >/dev/null 2>&1", 900)  # cold
            c1, o1, e1, s1 = self.host.sh(wt.replace("openswarm world", "PYTHONHASHSEED=1 openswarm world"), 900)
            c2, o2, e2, s2 = self.host.sh(wt.replace("openswarm world", "PYTHONHASHSEED=2 openswarm world"), 900)
            same = c1 == 0 and c2 == 0 and strip_timing(o1) == strip_timing(o2)
            if c1 != 0:
                self.record("play", "FAIL", s1, "world test failed: " + first_error(o1 + e1), c1, o1, e1, wt)
            else:
                self.record("play", "MANUAL", s1,
                            f"`world test` (no `play`): host process, not a guest; the edited knob cannot be "
                            f"passed; two hash seeds {'gave identical' if same else 'DIFFERED in'} output "
                            "(this test's own determinism check)", c1, o1, e1, wt)
        if self.needs("key", "install"):
            self.record("key", "MANUAL", 0.0, "no `key set`; the key file path is passed to "
                        "openswarm-cloud/openswarm-host (--key-file / --provider-key-file)")
        self.record("run_plan", "NOT_IMPLEMENTED", None, "not implemented: no --plan; the host size is chosen "
                    "by hand (--size) and admission is computed on the leased host during setup")
        if self.needs("run", "edit", "check"):
            self.baseline_run()
        if self.needs("compare", "run"):
            self.baseline_compare()

    def baseline_run(self):
        """Today's run: the operator's openswarm-cloud from this machine (build host + kit + run host)."""
        spec_rel = "src/worlds/mapnet/specs/e2e-road-trust.toml"
        # the newcomer's edited spec, copied from their machine into the committed checkout the tool uses
        dest = Path(self.args.openswarm) / spec_rel
        code, out, err, _ = self.host.sh(f"cat /root/OpenSwarm/{spec_rel}", 30)
        if code != 0:
            return self.record("run", "FAIL", None, "edited spec unreadable on the client", code, out, err)
        dest.write_text(out)
        argv = ["world", "mapnet", str(dest), "--key-file", str(Path(self.args.key_file).expanduser()),
                "--openswarm", self.args.openswarm, "--commit", self.args.ref, "--ssh-cidr", self.args.ssh_cidr,
                "--id", self.args.world_id, "--size", self.args.run_size, "--ttl", self.args.ttl]
        if self.args.kit:
            argv += ["--kit", self.args.kit, "--kit-digest", self.args.kit_digest]
        t0 = time.monotonic()
        p = self.cloud(*argv, timeout=self.args.run_timeout, log=self.out / "steps" / "run-cloud.log")
        secs = time.monotonic() - t0
        runs = Path(self.args.cloud).resolve().parents[1] / "tofu/environments/openswarm-cloud/runs"
        world = read_json(runs / self.args.world_id / "world.json") or last_json(p.stdout) or {}
        self.facts["world"] = {k: world.get(k) for k in ("ok", "refusal", "message", "all_hosts_down")}
        self.facts["world"]["kit"] = (world.get("phases", {}).get("build_kit") or {}).get("reply", {}).get("kit_digest") \
            or (world.get("phases", {}).get("build_kit") or {}).get("kit_digest")
        for name, t in (world.get("teardown") or {}).items():
            self.teardown[f"{self.args.world_id}-{name[0]}"] = t
        ev = self.evidence(runs / f"{self.args.world_id}-r" / "openswarm" / f"{self.args.world_id}-r" / "export")
        self.facts["run"] = ev
        problems = []
        if not world.get("ok"):
            problems.append(f"openswarm-cloud world: {world.get('refusal')}: {str(world.get('message'))[:300]}")
        if not ev.get("export_acceptance_passed"):
            problems.append("export not accepted")
        if ev.get("world_replay_match") is not True:
            problems.append("replay match not shown")
        if ev.get("edge_gateway_refusals"):
            problems.append(f"{ev['edge_gateway_refusals']} edge/gateway refusals")
        note = (f"{self.args.agents} agents, {self.args.run_size}; build+lease+setup+run+export "
                f"{secs / 60:.1f} min; first action {ev.get('first_action_s')} s after open; "
                f"calls {ev.get('gateway_calls')}")
        status = "FAIL" if problems else "MANUAL"
        self.record("run", status, secs, "; ".join(problems + [note]), p.returncode, p.stdout, p.stderr,
                    "openswarm-cloud " + " ".join(argv))

    def evidence(self, export: Path) -> dict:
        ev = {"export_dir": str(export)}
        acc = read_json(export / "acceptance.json") or {}
        ev.update({k: acc.get(k) for k in ("export_acceptance_passed", "agents", "agent_clean_episodes",
                                           "world_replay_match", "ledger_zero_held", "actions")})
        finals = list((export / "tree").glob("var/lib/openswarm/*/witness/final.json"))
        if finals:
            f = read_json(finals[0]) or {}
            fa = [v for v in (f.get("firstActionMs") or {}).values() if isinstance(v, (int, float))]
            ev["first_action_s"] = round(min(fa) / 1000, 1) if fa else None
            ev["agents_acted"] = len(fa)
            ev["close_reason"] = f.get("closeReason")
            ev["scores"] = f.get("scores") if isinstance(f.get("scores"), (int, float, str)) else \
                {k: f.get(k) for k in ("teamScores",)}
            ev["task_final"] = f.get("task_final")
        refusals, calls = 0, 0
        for p in (export / "tree").rglob("*.jsonl"):
            if p.name == "spend.jsonl" or p.name.startswith("access"):
                for line in p.read_text(errors="replace").splitlines():
                    try:
                        r = json.loads(line)
                    except ValueError:
                        continue
                    if p.name == "spend.jsonl":
                        calls += 1
                    st = r.get("status") or r.get("http_status")
                    if (isinstance(st, int) and st >= 400) or r.get("refused") or r.get("refusal") or r.get("basis") == "refused":
                        refusals += 1
        ev.update(edge_gateway_refusals=refusals, gateway_calls=calls)
        return ev

    def baseline_compare(self):
        lab = re.search(r"Lab result: combined score ([0-9.]+)", getattr(self, "spec_text", ""))
        tf = (self.facts.get("run") or {}).get("task_final")
        ours = find_number(tf, "combined")
        ok = lab is not None and ours is not None
        self.record("compare", "MANUAL" if ok else "FAIL", 0.0,
                    (f"no `compare`; by hand: lab {LAB_ID}-equivalent arm v2-peers combined {lab.group(1)} vs "
                     f"this run {ours} (derived: {KNOB}={KNOB_VALUE}, {self.args.agents} agents)") if ok
                    else f"no `compare`, and the numbers to compare by hand are missing (lab {lab and lab.group(1)}, "
                         f"run {ours})")

    # finish ------------------------------------------------------------------------------------
    def go(self):
        self.facts["egress_ip_start"] = egress_ip()
        if self.args.set:
            self.facts["workaround_sets"] = self.args.set
        try:
            self.lease_client()
            if getattr(self.args, "client", "droplet") == "local" and self.args.install_from:
                self.install_local()
            elif getattr(self.args, "client", "droplet") == "local":
                self.record("install", "SKIPPED", None, "--client local: the openswarm on PATH is the one tested")
            else:
                self.install()
            if "install" in self.failed and self.args.mode == "baseline-current":
                pass
            (self.contract if self.args.mode == "contract" else self.baseline)()
        finally:
            self.down_client()
        return self.finish()

    def finish(self) -> int:
        self.facts["egress_ip_end"] = egress_ip()
        if self.facts.get("egress_ip_start") != self.facts["egress_ip_end"]:
            self.facts["warning"] = ("this machine's egress IP changed during the test; droplet firewalls admit "
                                     "only --ssh-cidr, so SSH failures after the change are the harness's")
        journey = [s for s in self.steps if s["step"] not in ("lease",)]
        timed = sum(s.get("net_seconds") or 0 for s in journey)
        passed = sum(s["status"] == "PASS" for s in journey)
        verdict = "PASS" if passed == len(journey) and timed <= 300 else "FAIL"
        card = {
            "schema": "openswarm.e2e.newcomer.scorecard.v1", "mode": self.args.mode, "agents": self.args.agents,
            "lab_experiment": LAB_ID, "knob": {KNOB: KNOB_VALUE}, "started_utc": iso(self.t_start),
            "finished_utc": iso(time.time()), "journey_seconds": round(timed, 1),
            "journey_minutes": round(timed / 60, 2), "budget_seconds": 300, "verdict": verdict,
            "counts": {k: sum(s["status"] == k for s in journey)
                       for k in ("PASS", "MANUAL", "FAIL", "NOT_IMPLEMENTED", "SKIPPED")},
            "missing_slices": sorted({s["slice"] for s in journey if s["status"] in ("NOT_IMPLEMENTED",)}),
            "steps": self.steps, "facts": self.facts, "teardown": self.teardown}
        text = self.red(json.dumps(card, indent=2, default=str))
        (self.out / "scorecard.json").write_text(text + "\n")
        print("\n" + scorecard_table(card))
        leaks = self.red.clean(self.out)
        if leaks:
            print("KEY BYTES FOUND, refusing to leave them:", leaks, file=sys.stderr)
            for p in leaks:
                Path(p).unlink()
            return 3
        return 0 if verdict == "PASS" else 1


def scorecard_table(card: dict) -> str:
    rows = [f"newcomer journey, {card['mode']}, {card['agents']} agents, {card['lab_experiment']} "
            f"with {KNOB}={KNOB_VALUE}", f"{'step':<12} {'status':<16} {'net s':>9} {'budget':>8}  note (net s = wall minus one SSH round trip)"]
    for s in card["steps"]:
        sec = "-" if s.get("net_seconds") is None else f"{s['net_seconds']:.2f}"
        bud = "-" if s["budget_s"] is None else f"{s['budget_s']:g}"
        rows.append(f"{s['step']:<12} {s['status']:<16} {sec:>9} {bud:>8}  {s['note'][:110]}")
    rows.append(f"journey {card['journey_minutes']} min (target 5), verdict {card['verdict']}, "
                f"counts {card['counts']}")
    for rid, t in card["teardown"].items():
        if "plugin_claim" in t:  # `openswarm down --on TARGET`: the plugin's claim, then OpenSwarm's re-probe
            claim = t.get("plugin_claim") or {}
            rows.append(f"teardown {rid}: {t.get('state')}; plugin readbacks "
                        f"{[r.get('http_status') for r in (claim.get('readback') or [])]}; re-probe "
                        f"{(t.get('reprobe') or {}).get('reason')}")
            continue
        rows.append(f"teardown {rid}: verified={t.get('verified')} readbacks="
                    f"{[r.get('http_status') for r in (t.get('readbacks') or [])]}")
    return "\n".join(rows)


# ------------------------------------------------------------------------------------------- helpers
ENV = ("export CARGO_TARGET_DIR=/root/OpenSwarm/.build/rust/dev UV_PROJECT_ENVIRONMENT=/root/OpenSwarm/.venv-rust-sdk "
       "UV_CACHE_DIR=/root/OpenSwarm/.build/uv OPENSWARM_DEV_ROOT=/root/OpenSwarm/src/rust "
       "OPENSWARM_PYTHON=/root/OpenSwarm/.venv-rust-sdk/bin/python PYTHONDONTWRITEBYTECODE=1; "
       ". $HOME/.cargo/env 2>/dev/null; export PATH=$HOME/.local/bin:$PATH; ")

INSTALL = """set -euo pipefail
export DEBIAN_FRONTEND=noninteractive
cloud-init status --wait >/dev/null 2>&1 || true
for i in 1 2 3 4 5 6; do apt-get update -q >/dev/null && break || sleep 10; done
apt-get install -yq build-essential pkg-config git curl ca-certificates libssl-dev just python3 >/dev/null
curl -sSf https://sh.rustup.rs | sh -s -- -y --default-toolchain none --profile minimal >/dev/null
curl -LsSf https://astral.sh/uv/install.sh | sh >/dev/null
rm -rf /root/OpenSwarm && git clone -q /root/OpenSwarm.bundle /root/OpenSwarm
""" + ENV + """
cd /root/OpenSwarm/src/rust
uv sync --locked --all-packages
cargo build --release -p openswarm 2>&1 | tail -n 3
ln -sf $CARGO_TARGET_DIR/release/openswarm /usr/local/bin/openswarm
openswarm --version || openswarm --help | head -n 3
"""

EDIT = r"""python3 - <<'EOF'
import re, pathlib
p = pathlib.Path("openswarm.toml"); t = p.read_text()
if re.search(r"\b{knob}\s*=", t):
    t = re.sub(r"\b({knob}\s*=\s*)[0-9]+", r"\g<1>{value}", t)
elif re.search(r"^params\s*=\s*\{{", t, re.M):
    t = re.sub(r"^(params\s*=\s*\{{)", r"\g<1>{knob} = {value}, ", t, count=1, flags=re.M)
elif "[world.params]" in t:
    t = t.replace("[world.params]", "[world.params]\n{knob} = {value}", 1)
else:
    t += "\n[world.params]\n{knob} = {value}\n"
t = re.sub(r"^(\s*count\s*=\s*)\d+", r"\g<1>{agents}", t, flags=re.M)
t = re.sub(r'^(\s*teams\s*=\s*")\d+x\d+"', r'\g<1>1x{agents}"', t, flags=re.M)  # one team of everyone
p.write_text(t)
EOF"""


def sha256_of(path: Path) -> str:
    import hashlib
    return hashlib.sha256(path.read_bytes()).hexdigest()


def first_error(text: str) -> str:
    for line in text.splitlines():
        if re.search(r"error|refus|fail|not found|denied|panick", line, re.I):
            return line.strip()[:300]
    lines = [line for line in text.splitlines() if line.strip()]
    return lines[-1].strip()[:300] if lines else ""


def strip_timing(text: str) -> str:
    return re.sub(r"\d+(\.\d+)?\s*(ms|s)\b|elapsed\S*", "", text)


def find_number(obj, key):
    if isinstance(obj, dict):
        for k, v in obj.items():
            if key.lower() in str(k).lower() and isinstance(v, (int, float)):
                return v
            n = find_number(v, key)
            if n is not None:
                return n
    if isinstance(obj, list):
        for v in obj:
            n = find_number(v, key)
            if n is not None:
                return n
    return None


def last_json(text: str):
    """The last JSON object printed (openswarm-cloud prints its reply as indented JSON at the end)."""
    text = text.strip()
    for i in [m.start() for m in re.finditer(r"^\{", text, re.M)][::-1]:
        try:
            return json.loads(text[i:])
        except ValueError:
            continue
    return None


def read_json(path: Path):
    try:
        return json.loads(Path(path).read_text())
    except (OSError, ValueError):
        return None


def egress_ip() -> str:
    p = subprocess.run(["curl", "-s", "-4", "--max-time", "10", "https://ifconfig.me"], capture_output=True, text=True)
    return p.stdout.strip()


def iso(t: float) -> str:
    return time.strftime("%Y-%m-%dT%H:%M:%SZ", time.gmtime(t))


def main(argv=None) -> int:
    ap = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    ap.add_argument("--mode", choices=["contract", "baseline-current"], required=True)
    ap.add_argument("--out", required=True, help="scorecard.json and steps/ go here")
    ap.add_argument("--agents", type=int, default=50)
    ap.add_argument("--client", choices=["droplet", "local"], default="droplet")
    ap.add_argument("--client-id", default=None, help="openswarm-cloud run id for the newcomer's machine")
    ap.add_argument("--client-size", default="g-16vcpu-64gb")
    ap.add_argument("--world-id", default=None, help="openswarm-cloud world id prefix (baseline run)")
    ap.add_argument("--run-size", default="g-32vcpu-128gb")
    ap.add_argument("--ttl", default="4h")
    ap.add_argument("--openswarm", default=str(REPO), help="committed OpenSwarm checkout (cloned to the client)")
    ap.add_argument("--ref", default="HEAD")
    ap.add_argument("--cloud", default=os.path.expanduser(
        "~/openswarm-cloud/scripts/openswarm-cloud"))
    ap.add_argument("--key-file", default="~/.config/openswarm/openai.key", help="provider key (0600); file only")
    ap.add_argument("--ssh-cidr", default=None, help="this machine's IPv4 /32 (droplet firewall)")
    ap.add_argument("--kit", default=None)
    ap.add_argument("--kit-digest", default=None)
    ap.add_argument("--set", action="append", default=[], metavar="KEY=JSON",
                    help="baseline: extra sweep.py --set for a workaround the newcomer would need (recorded)")
    ap.add_argument("--run-timeout", type=float, default=3 * 3600)
    ap.add_argument("--target", default="do", help="contract: the `run --on` target (allowlisted on the client)")
    ap.add_argument("--install-from", default=None, metavar="BINARY",
                    help="--client local: install this prebuilt openswarm into OUT/newcomer/bin and run every step "
                         "with it alone (no OPENSWARM_DEV_ROOT, an empty cache)")
    ap.add_argument("--sweep-on", action="store_true",
                    help="contract: after compare, `sweep --on TARGET` two mock arms on the same lease")
    ap.add_argument("--no-cloud", action="store_true",
                    help="contract only, --client local: the verbs that need no provider key or run host, with the "
                         "openswarm on PATH and this environment (OPENSWARM_DEV_ROOT, uv)")
    args = ap.parse_args(argv)
    if args.no_cloud and (args.mode != "contract" or args.client != "local"):
        ap.error("--no-cloud takes --mode contract --client local")
    stamp = time.strftime("%H%M")
    args.client_id = args.client_id or f"e2enc-{args.mode[:4]}-c{stamp}"
    args.world_id = args.world_id or f"e2enc-w{stamp}"
    args.openswarm = str(Path(args.openswarm).expanduser().resolve())
    if args.client == "droplet" and not args.ssh_cidr:
        ap.error("--ssh-cidr is required for a droplet client")
    return Journey(args).go()


if __name__ == "__main__":
    sys.exit(main())
