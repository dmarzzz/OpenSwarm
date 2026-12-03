"""`openswarm run --on TARGET`, `ps`, `logs`, `stop`, `down` (WORLD_UX.md slices 4 and 5).

The `openswarm` binary hands these verbs to this module; nobody types `openswarm-host`. From a project directory
(`openswarm.toml` and `openswarm.lock`):

    openswarm run --on do --plan   # host size from the cohort, kit, world, models, sweep arms; no side effects
    openswarm run --on do          # the plan, then: host up (or reused), kit by digest, setup, run, export
    openswarm ps | logs RUN [-f] | stop RUN | down [--on do]

Everything a project leases or runs lives in this user's state, never in the project (a cloned project is
untrusted input and could ship planted state): `$OPENSWARM_STATE_DIR/projects/<name>-<hash of its path>/`,
default `~/.local/state/openswarm/`:

- `targets/<name>/target.json`: the target's host, lease and expiry, the host key first seen (TOFU) and its
  fingerprint, and every `down` with the plugin's claim beside OpenSwarm's own re-probe;
- `targets/<name>/root_ed25519`: the root identity OpenSwarm made for that lease (a plugin gets only the `.pub`);
- `targets/<name>/known_hosts`: the host key, written before the first connection;
- `targets/<name>/kits/`: the kit manifest of each kit built on that host;
- `host/<run>/`: the host workflow's run directory (receipts, evidence export; DEPLOY.md);
- `runs/<run>.json`: what `ps` shows;
- `progress/<run>.json`: the run phase, heartbeat and last progress summary, written only by `run`'s poller.

Inside the project only `runs/<run>/` (a link to the export and `run.json`) and the lock's `kit` and `targets`
pins are written. Values read back from the lock are validated before use (a kit digest is 64 hex digits).

The kit is pinned by digest in `openswarm.lock` (`kit`). The run host keeps every kit it built under
`/var/cache/openswarm/kits/<digest>`; a run whose pinned digest is there builds nothing. Otherwise the kit is
built on the run host from the commit this `openswarm` was built from (a git bundle the binary carries, so no
checkout is needed; `build-kit --keep-on-host`): the kit never crosses the controller's network. There are no prebuilt release kits yet (PRODUCT_ROADMAP S7), and `run` says so.
"""
from __future__ import annotations

import argparse
import fcntl
import json
import math
import os
import re
import shutil
import signal
import socket
import subprocess
import tempfile
import sys
import threading
import time
from pathlib import Path

from . import archive, buildkit, targets, workflow
from .core import Refusal, Run, mint_rid, probe_line, read_json, sha256_file, write_atomic
from .remote import Local, quote

HEX64 = re.compile(r"^[0-9a-f]{64}$")
HEX40 = re.compile(r"^[0-9a-f]{40}$")
RUN_ID = re.compile(r"^[a-z][a-z0-9-]{0,22}[a-z0-9]$")
SPEC = "openswarm.toml"
LOCK = "openswarm.lock"
HOST_KITS = "/var/cache/openswarm/kits"
DEFAULT_TTL_S = 3 * 3600
MIN_TTL_S, MAX_TTL_S = 15 * 60, 6 * 3600
GIB = 1 << 30
# What a one-host kit build needs on top of the run (the Nix image build and the Rust release build).
BUILD_NEED = {"vcpus": 8, "memory_mib": 16 * 1024, "disk_gib": 60}

# The lease a run needs (`lease_need`): each phase once, as an estimate from measured runs, then the export
# reserve and one deliberate safety margin. The phase figures are DigitalOcean g-32vcpu-128gb, sfo2, run
# r1022-025934 on main `10d5832` (100 agents, start_parallel 1, 2700 s, 2026-10-22), read from its 30 s `ps`
# samples and journey log. The controller's own wait (`workflow.run_budget_s`) is a deadline, not an estimate:
# 30 s per start and 30 min of endgame so a stuck run fails typed. The lease floor used to be that deadline plus
# another 30 min for export and down, two stacked worst cases, so every run needed at least 61 min of lease
# whatever its length (2026-10-22).
# A target plugin destroys its host at the TTL whatever runs on it (the DigitalOcean example's lease watcher has no
# archive gate), so a lease run never relies on these estimates alone: the controller's wait is cut to end
# `workflow.EXPORT_RESERVE_S` before the TTL (`workflow.controller_deadline_s`), and an overrun fails typed with its
# evidence exported, pushed and closed instead of losing the host mid-run.
LEASE_SETUP_S = 180  # preflight, connect, probe, admit, transfer, register, egress: 60 to 90 s measured
# Per serial guest start and the controller's endgame: workflow.py owns them (`execute` checks them before a
# launch on a lease), with their measurement and what they leave to LEASE_MARGIN_S.
LEASE_START_S = workflow.LEASE_START_S
LEASE_ENDGAME_S = workflow.LEASE_ENDGAME_S
LEASE_KIT_BUILD_S = 1800  # a kit built on the host: 367 s measured; 30 min is the plan's stated upper bound
# The one safety margin: the plugin's boot inside the lease (about 40 s on DigitalOcean), slow SSH, setup, starts
# or model calls at the close. An overrun past it is cut at the controller's lease deadline, never past the TTL.
LEASE_MARGIN_S = 300
TTL_HEADROOM_S = 15 * 60  # what a `lease-short` fix line adds to the need when it names a --ttl


def lease_need(summary: dict, build: bool) -> tuple[int, dict]:
    """Seconds of lease one run needs, and its parts: setup, the kit build when the host builds the kit, the
    guests' starts, the game, the controller's endgame, the export reserve and the safety margin, each once."""
    starts = math.ceil((int(summary["agents"]) + 1) / max(1, int(summary.get("start_parallel") or 1)))
    parts = {"setup": LEASE_SETUP_S, "kit build": LEASE_KIT_BUILD_S if build else 0,
             f"{starts} starts": starts * LEASE_START_S, "game": math.ceil(float(summary["duration_s"])),
             "endgame": LEASE_ENDGAME_S, "export reserve": workflow.EXPORT_RESERVE_S, "margin": LEASE_MARGIN_S}
    return sum(parts.values()), {k: v for k, v in parts.items() if v}


def need_min(seconds: float) -> int:
    """A lease need in whole minutes, rounded up: a need is never understated."""
    return math.ceil(seconds / 60)


def lease_short(need_s: float, have_s: float, have: str) -> str:
    """The refusal text: what the run needs (whole minutes, rounded up), what the lease or --ttl gives (`have`, with
    `{}` for its whole minutes, rounded down), and the difference of those two printed numbers."""
    need, got = need_min(need_s), int(max(0, have_s) // 60)
    return f"this run needs {need} min of lease and {have.format(got)} ({max(1, need - got)} min short)"


def say(text: str = "") -> None:
    print(text, file=sys.stderr, flush=True)


def duration(text: str) -> int:
    match = re.fullmatch(r"(\d+)([smh]?)", text or "")
    if not match:
        raise Refusal("bad-input", f"--ttl {text!r}: durations look like 90m, 3h or 5400")
    seconds = int(match.group(1)) * {"": 1, "s": 1, "m": 60, "h": 3600}[match.group(2)]
    if not MIN_TTL_S <= seconds <= MAX_TTL_S:
        raise Refusal("bad-input", f"--ttl must be 15m..6h, got {text}")
    return seconds


# `pid_identity`'s clock: `ps` prints `lstart` in the caller's TZ and locale, so a record written in one shell read
# from another (another TZ, a daylight-saving change) would read `process gone` for a live run. Records that carry
# `pid_identity_tz` were written under this fixed environment; older ones under the shell's own.
IDENTITY_TZ = "UTC0"


def identity_of(pid: int, tz: str | None = IDENTITY_TZ) -> str:
    """The process's start time (read in `tz`; None: the shell's own zone) and command, `(process gone)` protection
    against pid reuse."""
    env = dict(os.environ, TZ=tz, LC_ALL="C") if tz else None
    out = subprocess.run(["ps", "-p", str(pid), "-o", "lstart=", "-o", "command="], capture_output=True, text=True,
                         env=env)
    return out.stdout.strip()


# --------------------------------------------------------------------------------------------- project


class Project:
    """A project directory. `home` (a sweep arm's: `openswarm sweep --on`) is the project whose host, kit pin and
    state the run uses, so every arm of a sweep runs on the one lease; the arm's own directory keeps its spec, its
    lock's lineage and its runs/."""

    def __init__(self, spec: Path, home: Path | None = None):
        spec = Path(spec).resolve()
        if not spec.is_file():
            raise Refusal("missing-prerequisite", f"{spec} does not exist. Run this in a project directory "
                          "(`openswarm new NAME --from mapnet`, then cd NAME), or name the spec")
        self.spec = spec
        self.dir = spec.parent
        self.home = Path(home).resolve() if home else self.dir
        if home and (self.home == self.dir or not (self.home / LOCK).is_file()):
            raise Refusal("bad-input", f"--home {home}: a sweep arm's home is the project directory above it "
                          "(an absolute path holding openswarm.lock), not the arm")
        self.state = state_dir(self.home)
        for sub in ("targets", "host", "runs"):
            (self.state / sub).mkdir(parents=True, exist_ok=True, mode=0o700)

    def pinned_kit(self) -> dict:
        """The lock's kit pin, validated: the lock is project input and its values reach remote commands."""
        kit = (read_json(self.home / LOCK) if self.home != self.dir else self.lock()).get("kit") or {}
        if not isinstance(kit, dict):
            raise Refusal("bad-input", "openswarm.lock: kit must be an object")
        if kit.get("digest") is not None and not HEX64.match(str(kit["digest"])):
            raise Refusal("bad-input", "openswarm.lock: kit.digest must be 64 hex digits; `--rekit` pins a new one")
        if kit.get("commit") is not None and not HEX40.match(str(kit["commit"])):
            raise Refusal("bad-input", "openswarm.lock: kit.commit must be a 40-hex commit")
        if kit.get("source") is not None and not HEX64.match(str(kit["source"])):
            raise Refusal("bad-input", "openswarm.lock: kit.source must be a 64-hex kit source id")
        if kit.get("world") is not None and not re.fullmatch(r"[a-z][a-z0-9-]{0,39}", str(kit["world"])):
            raise Refusal("bad-input", "openswarm.lock: kit.world must be a catalog world name")
        return kit

    @classmethod
    def here(cls, directory: str | None = None) -> "Project":
        return cls(Path(directory or ".") / SPEC)

    @property
    def lock_path(self) -> Path:
        return self.dir / LOCK

    def lock(self) -> dict:
        if not self.lock_path.is_file():
            raise Refusal("missing-prerequisite", f"{self.lock_path} is missing: `openswarm init` writes it")
        return read_json(self.lock_path)

    def update_lock(self, **fields) -> None:
        """Pin the kit and targets in this project's lock and, for a sweep arm, in its home's too."""
        for path in dict.fromkeys((self.lock_path, self.home / LOCK)):
            lock = read_json(path)
            for key, value in fields.items():
                if isinstance(value, dict) and isinstance(lock.get(key), dict) and key == "targets":
                    lock[key] = dict(lock[key], **value)
                else:
                    lock[key] = value
            path.write_text(json.dumps(lock, indent=2) + "\n")

    def run_record(self, run_id: str) -> Path:
        return self.state / "runs" / f"{run_id}.json"

    def runs(self) -> list:
        """The run records that parse; an unreadable one is left out. `down`'s archive gate uses `census()`."""
        return self.census()[0]

    def census(self) -> tuple[list, list]:
        """Every run record of the project: `(records, unreadable)`, the second the names of the files that do not
        parse to a JSON object. The archive gate refuses on an unreadable record instead of reading it as no run."""
        out, unreadable = [], []
        for path in sorted((self.state / "runs").glob("*.json")):
            try:
                record = read_json(path)
            except (ValueError, OSError, Refusal):
                unreadable.append(path.name)
                continue
            if isinstance(record, dict):
                out.append(record)
            else:
                unreadable.append(path.name)
        return out, unreadable

    def save_run(self, record: dict) -> None:
        write_atomic(self.run_record(record["id"]), record)


def state_dir(project_dir: Path) -> Path:
    import hashlib
    root = workflow.state_root()
    real = str(Path(project_dir).resolve())
    name = re.sub(r"[^A-Za-z0-9_-]", "-", Path(real).name)[:40] or "project"
    path = root / "projects" / f"{name}-{hashlib.sha256(real.encode()).hexdigest()[:16]}"
    path.mkdir(parents=True, exist_ok=True, mode=0o700)
    os.chmod(root, 0o700)
    return path


# --------------------------------------------------------------------------------------------- plan


def resolve_local(spec: Path) -> tuple[dict, dict]:
    """The Rust resolver on this machine (the `openswarm` that called us): the native plan and its summary."""
    binary = os.environ.get("OPENSWARM_BIN")
    plan, _ = workflow.resolve_spec(spec, binary)
    return plan, workflow.spec_summary(plan["spec"])


def sweep_arms(spec: Path) -> int:
    text = spec.read_text()
    if not re.search(r"^\s*\[\[sweep\]\]", text, re.M):
        return 1
    binary = os.environ.get("OPENSWARM_BIN") or "openswarm"
    out = subprocess.run([binary, "sweep", str(spec), "--plan"], capture_output=True, text=True, timeout=60)
    match = re.search(r"(\d+) arms?", out.stdout + out.stderr)
    return int(match.group(1)) if match else -1


def world_text(lock: dict) -> str:
    """The project's world as the lock records it. A kit carries no world: the run's drive does (WORLD_DRIVES.md)."""
    world, base = lock.get("world") or {}, lock.get("base") or {}
    kind = world.get("kind")
    digest = str(world.get("bundle_sha256") or "")[:12]
    if kind == "catalog" and base.get("catalog"):
        return f"{base['catalog']} (catalog, bundle {digest}; its own drive per run)"
    if kind == "builtin":
        return f"{world.get('name')} (built-in, no drive)"
    return f"{world.get('name')} ({kind}, bundle {digest}; its own drive per run)"


def world_drive(project: Project, out: Path) -> dict | None:
    """The run's world drive, built here by this binary (`openswarm world drive`: deterministic, the world never
    imported; a mod is flattened with its base), and its bundle checked against openswarm.lock's pin."""
    identity = workflow.build_world_drive(project.spec, os.environ.get("OPENSWARM_BIN"), out)
    if identity is None:
        return None
    world = project.lock().get("world") or {}
    want = world.get("bundle_sha256")
    if want and identity["bundle_sha256"] != want:
        # the author edited the world since the lock (play and run --on docker ran the edit already): this run
        # carries the edit, and the lock now pins what ran; the record names the bundle either way
        pinned = {k: v for k, v in world.items() if k != "bundle_bytes"}
        project.update_lock(world=dict(pinned, bundle_sha256=identity["bundle_sha256"]))
        say(f"world    your world changed since openswarm.lock: bundle {str(want)[:16]} -> "
            f"{identity['bundle_sha256'][:16]}; re-pinned in the lock")
    say(f"world    drive {identity['drive_sha256'][:16]} ({identity['bytes']} bytes), bundle "
        f"{identity['bundle_sha256'][:16]} = openswarm.lock's")
    return identity


def requirements(summary: dict, profile: dict, policy: dict, build: bool) -> dict:
    """Host size from the cohort: agents x VM size, the live and replay worlds, the services, the kernel."""
    agents, worlds = summary["agents"], 2

    def quota(text):
        n, d = (int(x) for x in str(text).split())
        return n / d
    caps = profile["caps"]
    agent_us = workflow.agent_cpu_us(profile)  # what the planner admits per agent VM (the profile's, or the override)
    overcommit = workflow.cpu_overcommit(policy)  # the planner charges the agents' caps divided by this
    vcpus = (agents * agent_us / 100000 / overcommit + worlds * quota(profile["world_limits"]["cpu_quota"])
             + sum(c["cpu_quota_percent"] / 100 for c in caps.values())
             + policy["kernel"]["cpu"]["quota_us"] / policy["kernel"]["cpu"]["period_us"])
    overhead = workflow.VMM_OVERHEAD_MIB  # the planner charges it per VM above the guest's RAM
    memory_mib = (agents * (summary["memory_mib"] + overhead) + worlds * (profile["world"]["memory_mib"] + overhead)
                  + sum(c["memory_max_mib"] for c in caps.values()) + policy["kernel"]["memory_bytes"] // (1 << 20))
    # jails bind-mount one sealed image (no per-agent copy); per agent only its console, facts and config files
    disk_gib = 20 + math.ceil(agents / 8) + (BUILD_NEED["disk_gib"] if build else 0)
    need = {"vcpus": math.ceil(vcpus), "memory_mib": int(memory_mib), "disk_gib": disk_gib, "arch": "x86_64",
            "kvm": True, "os": "ubuntu-24.04", "agents": agents,
            "breakdown": {"agents": f"{agents} x ({summary['cpus']} vCPU at "
                                    f"{agent_us / 1000:g}% of a core, {summary['memory_mib']} MiB; CPU "
                                    f"overcommit {overcommit}x)",
                          "worlds": f"live + replay x {profile['world']['memory_mib']} MiB",
                          "vmm": f"{agents + worlds} VMs x {overhead} MiB reserve",
                          "services": f"{len(caps)} capped services, "
                                      f"{sum(c['memory_max_mib'] for c in caps.values())} MiB",
                          "kernel": f"{policy['kernel']['memory_bytes'] >> 20} MiB reserved"}}
    if build:
        need["vcpus"] = max(need["vcpus"], BUILD_NEED["vcpus"])
        need["memory_mib"] = max(need["memory_mib"], BUILD_NEED["memory_mib"])
        need["build"] = True
    return need


def example_profile() -> tuple[dict, dict]:
    """The reviewed registration profile and admission policy a kit is built from (before any kit exists)."""
    profile = workflow.parse_spec((workflow.SRC / "native" / "registration.example.toml").read_text())
    policy = read_json(workflow.SRC / "native-fixture" / "policy.example.json")
    return profile, policy


def key_file(summary: dict) -> Path | None:
    if summary["gateway_mode"] == "mock":
        return None
    explicit = os.environ.get("OPENSWARM_KEY_FILE")
    path = Path(explicit).expanduser() if explicit else targets.config_dir() / "keys" / f"{summary['gateway_mode']}.key"
    if not path.is_file():
        raise Refusal("missing-prerequisite", f"gateway.mode = {summary['gateway_mode']!r} makes real model calls and "
                      f"no key is stored.\n  fix: openswarm key set {summary['gateway_mode']} < /path/to/key   "
                      "(or gateway.mode = \"mock\" for no provider)")
    workflow.check_key_file(str(path))
    return path


def git_head() -> str:
    carried = workflow.carried_source()
    if carried:
        return carried[0]
    out = subprocess.run(["git", "-C", str(workflow.REPO), "rev-parse", "HEAD"], capture_output=True, text=True)
    if out.returncode:
        raise Refusal("missing-prerequisite", "this openswarm carries no source to build a kit from (built without "
                      "git) and no checkout is here.\n  fix: install a release openswarm, or run --on a host that "
                      "already holds the kit openswarm.lock pins")
    return out.stdout.strip()


def git_dirty() -> bool:
    if workflow.carried_source():
        return os.environ.get("OPENSWARM_SOURCE_DIRTY") == "true"
    out = subprocess.run(["git", "-C", str(workflow.REPO), "status", "--porcelain", "--untracked-files=no"],
                         capture_output=True, text=True)
    return bool(out.stdout.strip())


def make_plan(project: Project, on: str, rekit: bool) -> dict:
    t0 = time.monotonic()
    lock = project.lock()
    arms = sweep_arms(project.spec)
    if arms != 1:
        raise Refusal("not-supported", f"{project.spec.name} declares {arms} sweep arms: `openswarm sweep` runs them "
                      "one after another (`openswarm sweep --on TARGET` on one lease); `run --on` takes one arm")
    plan, summary = resolve_local(project.spec)
    text = world_text(lock)
    pinned = project.pinned_kit() if not rekit else {}
    profile, policy = example_profile()
    target = targets.parse_target(on)
    state = TargetState(project, target)
    source = workflow.kit_source()
    kits = state.data.get("kits", {}) if state.live() else {}
    # the kit the live host already keeps: the pinned digest, else one recorded there for these kit sources
    on_host = pinned.get("digest") if pinned.get("digest") in kits else next(
        (d for d, k in kits.items() if isinstance(k, dict) and k.get("source") == source), None)
    cached = bool(on_host)
    # the lease this run needs: no kit build when the live host keeps the kit or its image was baked with it
    claim = (state.data.get("up_claim") or {}) if state.live() else {}
    baked = claim_has_kit(claim.get("kit"), source)
    min_left, lease_parts = lease_need(summary, build=not (cached or baked))
    # a live lease long enough for this run is reused (TargetState.ensure_plugin): its host is the one its own
    # `up` booted, not the one the plugin's plan describes, so the kit is resolved against that host
    reuse = None
    if state.reusable(min_left):
        reuse = {"lease": state.data.get("lease"), "image": claim.get("image"),
                 "kit": claim.get("kit") if isinstance(claim.get("kit"), dict) else {}}
    need = requirements(summary, profile, policy, build=not cached)
    # the kit this run wants, for a target that keeps prebuilt kits (a baked image): the pinned digest, else
    # the kit source id of this openswarm (what a kit is a function of; workflow.kit_source) and its commit
    need["kit"] = {"commit": git_head(), "source": source, "digest": pinned.get("digest") or None}
    return {"project": project.dir.name, "spec": str(project.spec), "summary": summary, "world": text,
            "target": target, "need": need, "arms": arms, "kit_pinned": pinned, "profile": (profile, policy),
            "kit_cached_on_host": cached, "kit_on_host": on_host, "kit_prebuilt": None, "reuse": reuse,
            "kit_reuse_miss": None, "min_left_s": min_left, "lease_parts": lease_parts, "target_state": state, "lock_world": lock.get("world"), "plan_ms": None,
            "resolved_ms": round((time.monotonic() - t0) * 1000)}


def adopt_prebuilt(p: dict, plugin_plan: dict | None) -> None:
    """A plugin whose `plan` names a prebuilt kit for this commit (or the pinned digest) makes the build floor
    moot: the host builds nothing, so size the host for the run alone and say so in the plan.

    A reused lease is the exception: its host booted the image its own `up` named, which may predate this
    openswarm's kit sources (2026-10-17, E2E-3 run C2: the plan named a new baked image, the reused lease ran
    the previous one, and the kit was built). Then the `up` claim decides, as `ensure_kit` will find it."""
    kit = (plugin_plan or {}).get("kit")
    reuse = p.get("reuse")
    if reuse is not None and not p.get("kit_cached_on_host"):
        claim = reuse.get("kit") or {}
        if not claim_has_kit(claim, p["need"]["kit"].get("source")):
            offered = kit.get("image") if isinstance(kit, dict) and kit.get("prebuilt") is True else None
            p["kit_reuse_miss"] = {"lease": reuse.get("lease"), "image": reuse.get("image"), "offered": offered}
            return
        kit = dict(claim, image=claim.get("image") or reuse.get("image"), reused=True)
    if not isinstance(kit, dict) or kit.get("prebuilt") is not True:
        return
    digest = kit.get("digest")
    if not isinstance(digest, str) or not re.fullmatch(r"[0-9a-f]{64}", digest):
        return
    pinned = p["kit_pinned"]
    if pinned.get("digest") and pinned["digest"] != digest and pinned.get("source") != p["need"]["kit"]["source"]:
        return  # a pin from other sources wins; ensure_kit refuses (--rekit) as before
    profile, policy = p["profile"]
    need = requirements(p["summary"], profile, policy, build=False)
    need["kit"] = p["need"]["kit"]
    p["need"], p["kit_prebuilt"] = need, {"digest": digest, "image": kit.get("image"), "source": kit.get("source"),
                                          "reused": bool(kit.get("reused"))}
    state = p.get("target_state")
    if reuse is None and not (state is not None and state.live()):
        # a fresh lease from a baked image builds nothing, so its lease need drops the build. A live lease that was
        # not reused keeps the need it was judged by: a lower one could make ensure_plugin reuse a host whose own
        # image lacks this kit
        p["min_left_s"], p["lease_parts"] = lease_need(p["summary"], build=False)


def claim_has_kit(claim, source) -> bool:
    """Whether a lease's `up` claim names a prebuilt kit for these kit sources (a 12 to 64 hex prefix of them)."""
    return (isinstance(claim, dict) and claim.get("prebuilt") is True and isinstance(claim.get("source"), str)
            and re.fullmatch(r"[0-9a-f]{12,64}", claim["source"]) is not None
            and str(source or "").startswith(claim["source"]))


def print_plan(p: dict, plugin_plan: dict | None, key: str) -> None:
    s, n = p["summary"], p["need"]
    pinned = p["kit_pinned"]
    if pinned.get("world"):
        kit = (f"{pinned['digest'][:16]} pinned, but built for one world before per-run drives: a current kit is "
               f"built on the host from commit {git_head()[:12]} and pinned instead")
    elif p["kit_cached_on_host"] and p.get("kit_on_host") == pinned.get("digest"):
        kit = f"{pinned['digest'][:16]} (pinned in openswarm.lock; on the leased host, nothing to build)"
    elif p["kit_cached_on_host"]:
        kit = (f"{str(p['kit_on_host'])[:16]} kept on the leased host for these kit sources; pinned in "
               "openswarm.lock; nothing to build")
    elif p.get("kit_prebuilt"):
        pre = p["kit_prebuilt"]
        where = (f"the reused lease's image {pre.get('image')}" if pre.get("reused")
                 else f"the target's image {pre.get('image')}")
        if pinned.get("digest") and pinned["digest"] != pre["digest"]:
            then = (f"; once the host's copy hashes to it, pinned in openswarm.lock in place of {pinned['digest'][:16]} "
                    "(same kit sources)")
        elif pinned.get("digest"):
            then = ""
        else:
            then = "; pinned in openswarm.lock once the host's copy hashes to it"
        kit = (f"{pre['digest'][:16]} prebuilt on {where} (kit source {str(pre.get('source'))[:12]}); "
               f"nothing to build{then}")
    elif p.get("kit_reuse_miss"):
        miss = p["kit_reuse_miss"]
        kit = (f"none for kit source {p['need']['kit']['source'][:12]} on the reused lease {miss['lease']} (booted "
               f"from {miss.get('image') or 'an image the lease did not name'}): built there from commit "
               f"{git_head()[:12]} and pinned in openswarm.lock")
        if miss.get("offered"):
            kit += (f"; `openswarm down --on {p['target']['name']}` first and the next lease boots "
                    f"{miss['offered']}, which has it")
    elif pinned.get("digest") and pinned.get("source") == p["need"]["kit"]["source"] and \
            pinned.get("commit") != git_head():
        kit = (f"{pinned['digest'][:16]} pinned from commit {str(pinned.get('commit'))[:12]}; this openswarm is at "
               f"{git_head()[:12]} with the same kit sources and no host keeps the kit, so the host builds it and "
               "the new digest replaces the pin")
    elif pinned.get("digest"):
        kit = (f"{pinned['digest'][:16]} pinned (commit {str(pinned.get('commit'))[:12]}); not on a live host, so the "
               "host rebuilds it and must reproduce that digest")
    else:
        kit = (f"none pinned yet: built on the host from commit {git_head()[:12]}"
               f"{' (dirty tree: only the commit is built)' if git_dirty() else ''}, then pinned in openswarm.lock. "
               "No prebuilt release kit exists yet (S7)")
    plugin_kit = (plugin_plan or {}).get("kit")
    if (isinstance(plugin_kit, dict) and not plugin_kit.get("prebuilt") and plugin_kit.get("note")
            and not p.get("reuse")):
        kit += f"; target: {plugin_kit['note']}"
    model = f"{', '.join(s['models'])} ({s['gateway_mode']}{', real calls' if s['gateway_mode'] != 'mock' else ''})"
    rows = [
        ("project", f"{p['project']} ({Path(p['spec']).name})"),
        ("world", f"{p['world']}, {s['duration_s']:g} s"),
        ("agents", f"{s['agents']} x {s['client']}, {s['episodes']} episodes; cohort {s['agents']} agents + "
                   "live and replay worlds"),
        ("models", model),
        ("sandbox", f"firecracker, {s['cpus']} vCPU / {s['memory_mib']} MiB per agent, "
                    f"start_parallel {s['start_parallel']}"),
        ("host", f"needs >= {n['vcpus']} vCPU, >= {n['memory_mib'] / 1024:.1f} GiB memory, >= {n['disk_gib']} GiB disk "
                 f"(x86_64, /dev/kvm, root){'; includes the kit build' if n.get('build') else ''}"),
        ("  memory", "; ".join(f"{k} {v}" for k, v in n["breakdown"].items())),
        ("kit", kit),
        ("sweep", "none (one arm)"),
        ("target", target_text(p["target"], plugin_plan)),
        ("key", key),
    ]
    if p.get("min_left_s") and p["target"].get("kind") == "plugin":  # ssh:// and local hosts have no lease
        rows.insert(rows.index(("sweep", "none (one arm)")), (
            "lease", f"needs {need_min(p['min_left_s'])} min ("
                     + ", ".join(f"{k} {v:g} s" for k, v in (p.get("lease_parts") or {}).items()) + ")"
                     + ("; the live lease is reused" if p.get("reuse") else "")))
    say("plan")
    for k, v in rows:
        say(f"  {k:<9} {v}")


def target_text(target: dict, plugin_plan: dict | None) -> str:
    if target["kind"] == "local":
        return "local: this machine, as root (Linux with /dev/kvm)"
    if target["kind"] == "ssh":
        return f"ssh://root@{target['host']} (your host; its key must already be in ~/.ssh/known_hosts)"
    if plugin_plan:
        extra = ", ".join(f"{k} {v}" for k, v in plugin_plan.items()
                          if k not in ("ok", "protocol", "op", "note", "at", "kit"))  # kit: on the plan's kit line
        note = f"; {plugin_plan['note']}" if plugin_plan.get("note") else ""
        return f"{target['name']} (plugin): {extra}{note}"
    return f"{target['name']} (plugin)"


# --------------------------------------------------------------------------------------------- targets


class TargetState:
    """One target of one project: its lease, host, keys and the kits its host keeps."""

    def __init__(self, project: Project, target: dict):
        self.project, self.target = project, target
        self.dir = project.state / "targets" / target["name"]
        self.path = self.dir / "target.json"
        self.data = read_json(self.path) if self.path.is_file() else {"target": target, "kits": {}, "history": []}
        self._status = None  # the plugin's `status` of the lease, asked once (reusable)

    def save(self):
        self.dir.mkdir(parents=True, exist_ok=True, mode=0o700)
        write_atomic(self.path, self.data)

    def reusable(self, min_left_s: float) -> bool:
        """Whether a run needing `min_left_s` of lease reuses this target's lease: a plugin lease up by this
        state's account with that much time left, whose plugin `status` says up at the same address. The plan and
        `ensure_plugin` both ask here, and the `status` answer is kept for this process, so the two agree."""
        if self.target["kind"] != "plugin" or not self.live(min_left_s):
            return False
        if self._status is None:
            self._status = self.call("status", lease=self.data["lease"])
        return self._status.get("state") == "up" and self._status.get("host", self.data["host"]) == self.data["host"]

    def live(self, need_s: float = 0) -> bool:
        if self.data.get("state") != "up":
            return False
        expires = self.data.get("expires_at")
        return expires is None or expires - time.time() > need_s

    def plugin(self) -> dict:
        return targets.resolve_plugin(self.target["name"], self.project.dir)

    def call(self, op: str, **request) -> dict:
        return targets.call(self.plugin(), op, self.dir, request)

    def release_pending(self):
        """A lease whose `up` never answered (timeout, Ctrl-C, a bad reply) may still exist: ask for its down."""
        if self.data.get("state") == "pending" and self.data.get("lease"):
            try:
                # a lease whose `up` never answered ran no run: nothing of it is gated
                claim = self.call("down", lease=self.data["lease"], archive_gate="not-gated")
            except Refusal as refusal:
                claim = {"error": str(refusal)[:400]}
            self.data.setdefault("history", []).append({"at": time.time(), "lease": self.data["lease"],
                                                        "pending_down": claim})
            self.data["state"] = "gone"
            self.save()

    def host_args(self) -> dict:
        if self.target["kind"] == "local":
            return {"host": "local", "identity": None, "known_hosts": None}
        return {"host": f"root@{self.data['host']}", "identity": self.data["identity"],
                "known_hosts": self.data["known_hosts"]}

    def ensure(self, need: dict, ttl_s: int, min_left_s: float) -> dict:
        kind = self.target["kind"]
        if kind == "local":
            if sys.platform != "linux" or os.geteuid() != 0 or not os.path.exists("/dev/kvm"):
                raise Refusal("missing-prerequisite", "--on local runs the host workflow on this machine as root, "
                              "on Linux with /dev/kvm. Here, use --on ssh://root@HOST or a target plugin")
            self.data.update(state="up", host="local", expires_at=None)
        elif kind == "ssh":
            self.ensure_ssh()
        else:
            self.ensure_plugin(need, ttl_s, min_left_s)
            if self.data.get("port", 22) != 22:
                raise Refusal("not-supported", f"the plugin's host answers SSH on port {self.data['port']}; the host "
                              "workflow reaches hosts on port 22 only (`openswarm down` releases it)")
        self.save()
        return self.host_args()

    def ensure_ssh(self):
        host = self.target["host"]
        known = Path.home() / ".ssh" / "known_hosts"
        if not known.is_file() or not workflow.host_key_pinned(known, host):
            raise Refusal("unpinned-host-key", f"{host}'s SSH host key is not in {known}. Pin it from a channel you "
                          f"trust (the provider console or API), then rerun.\n  fix: ssh-keyscan {host} (compare it "
                          f"with the console's fingerprint) >> {known}")
        identity = Path(os.environ.get("OPENSWARM_SSH_IDENTITY") or Path.home() / ".ssh" / "id_ed25519")
        if not identity.is_file():
            raise Refusal("missing-prerequisite", f"no root identity at {identity}; set OPENSWARM_SSH_IDENTITY")
        self.data.update(state="up", host=host, identity=str(identity), known_hosts=str(known), expires_at=None)

    def ensure_plugin(self, need: dict, ttl_s: int, min_left_s: float):
        if self.reusable(min_left_s):
            say(f"host     {self.data['host']} (lease {self.data['lease']}, reused; "
                f"{int((self.data['expires_at'] - time.time()) / 60)} min left)")
            return
        if self.live(min_left_s):
            say(f"host     lease {self.data['lease']} is {self._status.get('state')} by the plugin's account; releasing "
                "it and leasing anew")
            self.data["state"] = "pending"  # make sure it is gone before forgetting it
            self.release_pending()
        elif self.data.get("state") == "up":
            left = (self.data.get("expires_at") or 0) - time.time()
            have = f"the {self.target['name']} lease {self.data['lease']} has {{}} min left"
            raise Refusal("lease-short", f"{lease_short(min_left_s, left, have)} (the plan's `lease` line lists the "
                          f"parts).\n  fix: openswarm down --on {self.target['name']}, then rerun on a fresh lease")
        self.release_pending()
        if min_left_s > ttl_s:
            # the suggestion leaves TTL_HEADROOM_S over the need: an estimate met exactly leaves nothing to spare
            fix = (f"openswarm run --on {self.target['name']} --ttl "
                   f"{min(need_min(min_left_s + TTL_HEADROOM_S), MAX_TTL_S // 60)}m"
                   if min_left_s <= MAX_TTL_S else
                   f"no --ttl covers it (at most {MAX_TTL_S // 3600}h): shorten world.duration_s")
            raise Refusal("lease-short", f"{lease_short(min_left_s, ttl_s, '--ttl gives {} min')} (the plan's "
                          f"`lease` line lists the parts).\n  fix: {fix}")
        lease = f"osw{time.strftime('%m%d%H%M%S')}"
        self.dir.mkdir(parents=True, exist_ok=True, mode=0o700)
        identity = self.dir / f"root_{lease}_ed25519"
        pub = workflow.keygen(identity, f"root@openswarm-{lease}")
        say(f"host     asking plugin {self.target['name']} for a host (lease {lease}, TTL {ttl_s // 60} min) ...")
        # recorded before `up`, so `down` reaches this lease even if `up` never answers
        self.data.update(state="pending", lease=lease, identity=str(identity), requested_at=time.time())
        self.save()
        reply = self.call("up", lease=lease, need={k: v for k, v in need.items() if k != "breakdown"},
                          ttl_s=ttl_s, root_public_key=pub, ssh_cidr="auto")
        got = targets.check_up_reply(reply, ttl_s)
        known = self.dir / "known_hosts"
        known.write_text(targets.known_hosts_line(got["host"], got["port"], got["host_key"]))
        known.chmod(0o600)
        self.data.update(state="up", lease=lease, host=got["host"], port=got["port"], host_key=got["host_key"],
                         host_key_fingerprint=targets.fingerprint(got["host_key"]), expires_at=got["expires_at"],
                         identity=str(identity), known_hosts=str(known), up_at=time.time(), kits={},
                         up_claim={k: v for k, v in reply.items() if k not in ("protocol",)})
        self.save()  # before anything else can fail: `down` must find this lease
        self.project.update_lock(targets={self.target["name"]: {
            "host": got["host"], "host_key_sha256": self.data["host_key_fingerprint"], "lease": lease,
            "trust": "first use: the plugin's up reply, written to known_hosts before the first connection"}})
        say(f"host     {got['host']} up; host key {self.data['host_key_fingerprint']} pinned on first use; lease "
            f"expires {time.strftime('%H:%M:%S', time.localtime(got['expires_at']))}")
        # the lease granted, counted from the request: the plugin's boot inside it comes out of LEASE_MARGIN_S, so a
        # --ttl equal to the run's need is not refused after paying for the host
        granted = got["expires_at"] - self.data["requested_at"]
        if granted < min_left_s:
            ends = int((got["expires_at"] - time.time()) / 60)
            raise Refusal("lease-short", f"the plugin's lease ends in {ends} min; "
                          f"{lease_short(min_left_s, granted, 'the plugin granted {} min')}. `openswarm down --on "
                          f"{self.target['name']}` releases it")

    def touch(self) -> dict | None:
        """Ask the plugin for the lease's status. Each plugin call is also when a plugin re-pins its firewall to this
        controller's current address (a laptop's address changes with its network; DO's firewall then cuts SSH)."""
        if self.target["kind"] != "plugin" or self.data.get("state") != "up":
            return None
        return self.call("status", lease=self.data["lease"])

    def remote(self):
        """A root transport to the target's host (not tied to a run)."""
        if self.target["kind"] == "local":
            return Local("root")
        config = self.dir / "ssh_config"
        buildkit.ssh_config(self.dir, f"root@{self.data['host']}", self.data["identity"], self.data["known_hosts"])
        from .remote import SSH
        return SSH(config=config, alias="osw-build")


# --------------------------------------------------------------------------------------------- kit


def adoptable(remote, state: TargetState, digest: str, local: Path) -> str | None:
    """Why the kit the host's by-source link names cannot be adopted, or None. The digest must be the one the
    lease's `up` named when it booted a prebuilt image (the plugin's account, not the host's link alone); the
    manifest, fetched here, must hash to it; every file must hash to the manifest by the host's `sha256sum`;
    then the kit's own `native kit verify` must agree. `local` keeps the fetched manifest."""
    claim = (state.data.get("up_claim") or {}).get("kit") or {}
    built_here = ((state.data.get("kits") or {}).get(digest) or {}).get("built") is True  # by a run on this lease
    if claim.get("prebuilt") is True and claim.get("digest") != digest and not built_here:
        return f"the lease booted the image for {str(claim.get('digest'))[:16]}, not this digest"
    local.mkdir(parents=True, exist_ok=True, mode=0o700)
    if (local / "kit.json").exists():
        (local / "kit.json").unlink()
    if remote.fetch(f"{HOST_KITS}/{digest}/kit.json", local / "kit.json").rc != 0:
        return "its manifest could not be read"
    if sha256_file(local / "kit.json") != digest:
        return "its manifest does not hash to the digest"
    try:
        bad = workflow.kit_readback(remote, f"{HOST_KITS}/{digest}", read_json(local / "kit.json", 1 << 20), digest)
    except (Refusal, ValueError, KeyError, TypeError, AttributeError) as error:
        return f"the readback failed ({str(error)[:120]})"
    if bad:
        return f"these files differ from its manifest: {', '.join(bad[:5])}"
    # `kits/<digest>` is a link to the build's own directory (a host build here and a bake both file it so), and
    # `native kit verify` refuses a kit path that is a symlink ("kit must be a real directory", a sound rule: it
    # checks the directory it was given, not one a link may later point elsewhere). Verify the directory the link
    # resolves to, the one the readback above hashed and setup copies from (2026-10-18, F1 live: every baked kit
    # was refused this way)
    resolved = remote.run(f"readlink -e {HOST_KITS}/{digest}")
    real = resolved.text.strip()
    if resolved.rc != 0 or not re.fullmatch(r"/[A-Za-z0-9._/-]{1,255}", real) or "/../" in f"{real}/":
        return "its directory could not be resolved"
    checked = remote.run(f"test -d {real} && {real}/artifacts/openswarm native kit verify {real} --digest {digest}",
                         timeout=600)
    try:
        verified = checked.rc == 0 and bool(workflow.last_json(checked.text).get("verified"))
    except (ValueError, KeyError, TypeError, Refusal):
        verified = False
    return None if verified else f"`native kit verify` refused it: {verify_reason(checked)}"


def verify_reason(result) -> str:
    """The reason a failed `native kit verify` gave (its last stderr line, else its last output line), one line."""
    for stream in (result.err, result.out):
        lines = [line.strip() for line in stream.decode(errors="replace").splitlines() if line.strip()]
        if lines:
            return lines[-1][:300]
    return f"exit {result.rc}, no output"


def ensure_kit(project: Project, state: TargetState, rekit: bool) -> dict:
    pinned = {} if rekit else project.pinned_kit()
    if pinned.get("world"):
        say("kit      openswarm.lock pins a kit built for one world (before per-run drives); building a current one")
        pinned = {}
    kits = state.dir / "kits" / (state.data.get("lease") or "local")
    remote = state.remote()
    # a host that just came up may not accept SSH for a few more seconds: a lookup that fails for that reason
    # must not turn into a 5-minute build (2026-10-15: it did, on a baked image 7 s after `up`)
    attempts = buildkit.wait_for_ssh(remote, time.sleep)
    if attempts > 1:
        say(f"kit      host accepted SSH after {attempts} attempts")
    digest = pinned.get("digest")
    head, source = git_head(), workflow.kit_source()
    if digest and pinned.get("source") and pinned["source"] != source:
        raise Refusal("kit-mismatch", f"openswarm.lock pins kit {digest[:16]} built from other kit sources (commit "
                      f"{str(pinned.get('commit'))[:12]}); this openswarm is at {head[:12]}, whose Rust, worker and "
                      f"registration sources differ.\n  fix: openswarm run --on {state.target['name']} --rekit   "
                      "(builds or adopts this commit's kit and pins it)")
    adopted = None
    # a host that keeps prebuilt kits (a baked image, or one that built these sources before) names the kit
    # for this openswarm's kit sources under by-source/; a digest is adopted only after the host's manifest
    # hashes to it. The pinned digest is kept when the host has it; a different one for the same sources is
    # the same kit up to the commit id the binaries embed, and is adopted and re-pinned
    linked = remote.run(f"readlink {HOST_KITS}/by-source/{source}")
    if linked.rc == 0 and re.fullmatch(r"[0-9a-f]{64}", linked.text.strip()) and linked.text.strip() != digest:
        candidate = linked.text.strip()
        if digest:
            found = remote.run(f"test -f {HOST_KITS}/{digest}/kit.json && sha256sum {HOST_KITS}/{digest}/kit.json")
            if found.rc == 0 and found.text.split()[:1] == [digest]:
                candidate = None  # the pinned kit itself is here
        if candidate:
            digest, adopted = candidate, candidate
    if digest:
        found = remote.run(f"test -f {HOST_KITS}/{digest}/kit.json && sha256sum {HOST_KITS}/{digest}/kit.json")
        ok = found.rc == 0 and found.text.split()[:1] == [digest]
        local = kits / digest / "kit"
        if ok and adopted:
            why = adoptable(remote, state, digest, local)
            if why:
                say(f"kit      {digest[:16]} named for these kit sources on the host is not adopted: {why}")
                ok = False
        if ok:
            local.mkdir(parents=True, exist_ok=True, mode=0o700)
            if (local / "kit.json").exists():
                (local / "kit.json").unlink()
            workflow.remote_ok(remote.fetch(f"{HOST_KITS}/{digest}/kit.json", local / "kit.json"), "kit manifest")
            if sha256_file(local / "kit.json") != digest:
                raise Refusal("kit-mismatch", "the host's cached kit manifest does not hash to the pinned digest")
            # the commit the kit was built from (its manifest says; a baked kit may predate this openswarm's
            # commit within the same kit sources)
            declared = str(read_json(local / "kit.json", 1 << 20).get("declared_source_revision") or "")
            built_from = declared if re.fullmatch(r"[0-9a-f]{40}", declared) else head
            kept = state.data.setdefault("kits", {})
            kept[digest] = dict(kept.get(digest) or {}, on_host=f"{HOST_KITS}/{digest}", commit=built_from,
                                source=source, prebuilt=bool(adopted))
            state.save()
            if adopted:
                was = f" (replacing the pinned {pinned['digest'][:16]}, same kit sources)" if pinned.get("digest") else ""
                project.update_lock(kit={"digest": digest, "commit": built_from, "source": source,
                                         "origin": f"prebuilt on the {state.target['name']} host (by kit source)",
                                         "pinned_at": time.strftime("%Y-%m-%dT%H:%M:%SZ", time.gmtime())})
                say(f"kit      {digest[:16]} prebuilt on the host for these kit sources; every file's sha256 matches "
                    f"its manifest, which hashes to the digest; pinned in openswarm.lock{was}; nothing to build")
            else:
                say(f"kit      {digest[:16]} found on the host by digest; nothing to build")
            return {"kit": str(local), "kit_digest": digest, "on_host": f"{HOST_KITS}/{digest}", "built": False}
        if adopted:
            digest = pinned.get("digest")  # the link lied: build as if the host named nothing
    if digest and not pinned.get("source") and pinned.get("commit") and pinned["commit"] != head:
        raise Refusal("kit-mismatch", f"openswarm.lock pins kit {digest[:16]} from commit {pinned['commit'][:12]} "
                      f"(an older lock without a kit source id); it is not on this host and this openswarm is at "
                      f"{head[:12]}.\n  fix: openswarm run --on {state.target['name']} --rekit   (builds and pins "
                      "this commit's kit)")
    say(f"kit      no kit for kit source {source[:12]} on the host (no prebuilt release kit either, S7); building "
        f"commit {head[:12]} there (5-30 min, resumable; the kit stays there)")
    t0 = time.monotonic()
    host = state.host_args()
    receipt = buildkit.build(host=host["host"] if host["host"] != "local" else "root@localhost",
                             identity=host["identity"], known_hosts=host["known_hosts"], commit="HEAD",
                             out_root=kits, keep_on_host=True,
                             transport=Local("root") if host["host"] == "local" else None)
    built = receipt["kit_digest"]
    # a pin from another commit with the same kit sources is the same kit up to the commit id the binaries
    # embed: the new build replaces it. Only a rebuild of the pinned commit itself must reproduce the digest
    moved = bool(digest) and pinned.get("source") == source and pinned.get("commit") != receipt["commit"]
    if digest and built != digest and not moved:
        raise Refusal("kit-mismatch", f"the host built kit {built[:16]}, not the pinned {digest[:16]} (the build did not "
                      f"reproduce it).\n  fix: openswarm run --on {state.target['name']} --rekit   (pins the new one)")
    on_host = receipt["kit_on_host"]
    workflow.remote_ok(remote.run(f"install -d -m 0755 {HOST_KITS} {HOST_KITS}/by-commit {HOST_KITS}/by-source"
                                  f" && ln -sfn {quote(on_host)} {HOST_KITS}/{built}"
                                  f" && ln -sfn {built} {HOST_KITS}/by-commit/{receipt['commit']}"
                                  f" && ln -sfn {built} {HOST_KITS}/by-source/{source}"),
                       "kit cache by digest, commit and kit source")
    state.data.setdefault("kits", {})[built] = {"on_host": on_host, "commit": receipt["commit"], "source": source,
                                                "built": True}
    state.save()
    project.update_lock(kit={"digest": built, "commit": receipt["commit"], "source": source,
                             "origin": "built on the run host (no prebuilt release kit)",
                             "pinned_at": time.strftime("%Y-%m-%dT%H:%M:%SZ", time.gmtime())})
    was = f" in place of {digest[:16]} (commit {str(pinned.get('commit'))[:12]}, same kit sources)" if (
        digest and built != digest) else ""
    say(f"kit      {built[:16]} built in {time.monotonic() - t0:.0f} s; pinned in openswarm.lock{was}")
    return {"kit": receipt["kit"], "kit_digest": built, "on_host": f"{HOST_KITS}/{built}", "built": True}


# --------------------------------------------------------------------------------------------- progress

# A ready agent is stalled when the world is open and for this long it has made no request through the edge (a world
# `wait`, which the world caps at 25 s, a view, an act or a model call), the Witness has sequenced no input from it
# and the gateway has recorded no model call of it, counted from the latest of those, the open and the agent
# reaching `running`. Inputs alone do not do: in the two 100-agent chaos100 runs of 2026-10-20 (r1020-180046,
# r1020-181749, DigitalOcean, from their exports) the median agent's longest gap between inputs was 245 s and 207 s
# while it kept calling its model; counting calls too, the longest gap of any agent was 55.2 s and 58.4 s. 120 s is
# about twice that. A heuristic: a client that goes this long without any request reads as stalled.
#
# A running agent while the world is open is `finished`, never stalled, when it spent its episode allotment: the
# guest's `done` fact says `runner exited 0` and its `episode` facts reached `agents.episodes` (EPISODES, from the
# spec). Both are root's observations in the guest (init judges each episode and the runner's exit status), never
# the runner's or the agent's words. The runner exits 0 on every clean stop: episodes spent, the world closed, the
# model budget spent, and "world gone" (its edge reads kept failing). Only the first leaves the allotment
# reached, since the runner's loop ends at the allotment before it reads the edge again; so an agent whose edge
# path died mid-game still reads stalled. A spent model budget also reads stalled (root does not observe it),
# unless it ran out in the final episode of the allotment: that agent reads finished, correctly. In
# r1021-212747 (2026-10-22, DigitalOcean g-32vcpu-128gb) six agents ran their twelfth of 12 episodes to exit 0 at
# 211 to 232 s of play and read as stalled for the rest of the game.
STALL_AFTER_S = 120.0

# Runs on the host as root: `python3 -I - RUN [STALL_S [ROOT [NOW_MS [STATE_DIR [EPISODES]]]]]`, one JSON line out;
# `-` for ROOT, NOW_MS or STATE_DIR takes the default, and without EPISODES no agent is finished. Authoritative
# sources only, never an agent's own text: the lifecycle helper's receipts (its `public/lifecycle.jsonl`
# projection, or its own `helper/event-*.json` for a kit without one) for agent states, the Witness's
# `inputs.jsonl` (the sequencer's input log) for when each agent last acted, its `events.jsonl` for the world's own
# close, the gateway's call lines (`gateway/spend.jsonl`, `public/calls.jsonl`) and the edge's `public/access.jsonl`
# for when each agent last made any request. Every time is the run host's own wall clock (the Witness's `t`, the
# helper's `atMs`, the gateway's and the edge's `at_ms`, and NOW_MS), so the controller's clock never enters an idle
# time; a step of the host clock shifts every idle time by that step.
#
# Incremental: it keeps each file's inode and byte offset, and the running per-agent state, in
# STATE_DIR/RUN.json (default `/run/openswarm-progress/`, root 0700, tmpfs; not under the run's directory, which
# is sealed evidence), and reads only the complete lines added since, at most 32 MiB per file per poll. A file that
# was replaced or shrank starts every file over from byte 0; a state file it cannot use (unparsable, or a pass over
# it raises) is deleted and the poll answers from byte 0. While any file still has unread bytes after a poll, the
# answer says `catching_up` and claims no stall, since an agent's last activity may be in the unread part. One
# probe per run at a time: a non-blocking flock on STATE_DIR/RUN.lock, and a second probe answers `{"busy": true}`
# at once (a failed poll); the state is written through mkstemp and os.replace. Files of other runs untouched for
# a day are removed, and the controller removes this run's after the run phase (Progress.finish). Without a
# writable STATE_DIR every poll reads from byte 0. It names at most five (LIST) stalled, failed or finished agents,
# plus counts.
PROGRESS = r"""
import fcntl, glob, json, os, sys, tempfile, time
run = sys.argv[1]
stall_s = float(sys.argv[2]) if len(sys.argv) > 2 else 120.0
def arg(i):
    return sys.argv[i] if len(sys.argv) > i and sys.argv[i] != "-" else None
base = (arg(3) or "/var/lib/openswarm") + "/" + run
now_ms = int(arg(4)) if arg(4) else int(time.time() * 1000)
state_dir = arg(5) or "/run/openswarm-progress"
try:
    episodes = max(int(arg(6) or 0), 0)  # the spec's agents.episodes; 0: unknown, no agent is finished
except ValueError:
    episodes = 0  # not an integer: no agent is finished
LIST, CHUNK = 5, 32 << 20
FILES = ("public/lifecycle.jsonl", "witness/inputs.jsonl", "witness/events.jsonl", "gateway/spend.jsonl",
         "public/calls.jsonl", "public/access.jsonl")
state_path = os.path.join(state_dir, run + ".json")

def printable(s, n):
    return "".join(ch for ch in str(s) if ch.isprintable())[:n]

def name(participant):
    return printable(str(participant).rsplit("/", 1)[-1], 64)

def num(x):
    return x if isinstance(x, (int, float)) and not isinstance(x, bool) else None

def fresh():
    return {"v": 2, "files": {}, "agents": {}, "last": {}, "seen": {}, "open_ms": None, "close_ms": None,
            "closed": False, "acting": [], "actions": 0, "calls": 0, "tin": 0, "tout": 0, "probes": None}

lock = None
try:
    os.makedirs(state_dir, mode=0o700, exist_ok=True)
    lock = open(os.path.join(state_dir, run + ".lock"), "a")
    fcntl.flock(lock.fileno(), fcntl.LOCK_EX | fcntl.LOCK_NB)
except BlockingIOError:
    print(json.dumps({"busy": True}))  # another probe of this run is still reading: never wait on it
    sys.exit(0)
except OSError:
    lock = None  # no state directory: every poll reads from byte 0

def load():
    with open(state_path) as f:
        s = json.load(f)
    if not isinstance(s, dict) or s.get("v") != 2 or set(fresh()) - set(s):
        raise ValueError("state")
    return s

def answer(s):
    for rel, at in list(s["files"].items()):
        try:
            st = os.stat(base + "/" + rel)
        except OSError:
            st = None
        if st is None or st.st_ino != at["ino"] or st.st_size < at["off"]:
            s.clear(); s.update(fresh())  # replaced, shrunk or gone: everything again from byte 0
            break

    capped = []  # files this poll stopped reading at CHUNK, with complete lines still unread

    def new_lines(rel):
        try:
            f = open(base + "/" + rel, "rb")
        except OSError:
            return
        with f:
            at = s["files"].setdefault(rel, {"ino": os.fstat(f.fileno()).st_ino, "off": 0})
            f.seek(at["off"])
            data = f.read(CHUNK)
            if len(data) == CHUNK and f.read(1):
                capped.append(rel)
            end = data.rfind(b"\n") + 1  # a torn last line waits for its newline
            if end == 0 and len(data) == CHUNK:
                end = len(data)  # one line longer than a chunk: skipped, not waited on forever
            at["off"] += end
            for raw in data[:end].splitlines():
                try:
                    v = json.loads(raw)
                except ValueError:
                    continue
                if isinstance(v, dict):
                    yield v

    def saw(n, t):
        if t is not None and t > s["seen"].get(n, 0):
            s["seen"][n] = t

    for v in new_lines("public/lifecycle.jsonl"):
        if v.get("role") != "agent":
            continue
        a = s["agents"].setdefault(name(v.get("participant")), {})
        st = printable(v.get("state"), 16)
        if a.get("state") != st:
            a.update(state=st, since=num(v.get("atMs")),
                     failure=printable(v["failure"], 32) if v.get("failure") else None)
        fact = v.get("fact")
        if isinstance(fact, dict) and fact.get("k") == "done":
            a["done"] = printable(fact.get("why"), 64)  # the guest's episode loop ended; state stays running
        elif isinstance(fact, dict) and fact.get("k") == "episode" and isinstance(num(fact.get("n")), int):
            a["episodes"] = max(a.get("episodes", 0), fact["n"])  # the highest episode init judged
    for v in new_lines("witness/inputs.jsonl"):
        k, t = v.get("k"), num(v.get("t"))
        if k == "open":
            s["open_ms"] = t
        elif k == "close":
            s["close_ms"] = t or now_ms
        elif k == "act" and v.get("agent") is not None and t is not None:
            n = name(v["agent"])
            s["last"][n] = max(s["last"].get(n, 0), t)
            saw(n, t)
    acting = set(s["acting"])
    for e in new_lines("witness/events.jsonl"):
        actor = e.get("actor")
        if isinstance(actor, str) and actor.startswith("agent-"):
            if e.get("kind") != "score":
                acting.add(name(actor)); s["actions"] += 1
        elif e.get("kind") == "task.post" and isinstance(e.get("data"), dict) and e["data"].get("type") == "close":
            s["closed"] = True  # the world's own close event; a native Witness log may carry no close input
    s["acting"] = sorted(acting)
    for e in new_lines("gateway/spend.jsonl"):
        s["calls"] += 1
        s["tin"] += num(e.get("input_tokens")) or 0; s["tout"] += num(e.get("output_tokens")) or 0
        if e.get("agent"):
            saw(name(e["agent"]), num(e.get("at_ms")))
    for rel in ("public/calls.jsonl", "public/access.jsonl"):  # model calls as dispatched; every edge request
        for e in new_lines(rel):
            if e.get("agent"):
                saw(name(e["agent"]), num(e.get("at_ms")))
    behind = bool(capped)  # lines still unread after this poll: `seen` may be old, so no stall is claimed

    agents = s["agents"]
    named = bool(agents)
    if not named:  # a kit without the public projection: the helper's own receipts, keyed by an opaque handle
        agents = {}
        for path in sorted(glob.glob(base + "/helper/event-*.json")):
            try:
                with open(path) as f:
                    status = json.load(f)["status"]
            except Exception:
                continue
            if status.get("role") == "agent":
                agents[printable(status.get("handle"), 16)] = {
                    "state": printable(status.get("state"), 16),
                    "failure": printable(status["failure"], 32) if status.get("failure") else None}
    open_ms, last, seen = s["open_ms"], s["last"], s["seen"]
    # the controller's probe line at open (printed once, before open), from the last 64 KiB of its log, kept in the
    # state once found so it outlives the tail; passed on as written (at most 400 characters) and checked on the
    # operator's machine by `probe_line` (`clean_summary`), the same check as the final line's
    if s["probes"] is None:
        try:
            with open(base + "/controller/evidence/controller-run.log", "rb") as f:
                f.seek(max(0, os.fstat(f.fileno()).st_size - 65536))
                for raw in f.read().decode("utf-8", "replace").splitlines():
                    if raw.startswith("openswarm run: probes: "):
                        s["probes"] = raw[len("openswarm run: "):][:400]
                        break
        except OSError:
            pass
    probes = s["probes"]
    world = "closed" if s["close_ms"] is not None or s["closed"] else "open" if open_ms is not None else "waiting"
    classes = dict.fromkeys(("starting", "waiting", "acting", "finished", "stalled", "stopped", "failed"), 0)
    stalled, failed, finished = [], [], []
    for n in sorted(agents, key=lambda n: (len(n), n)):
        a = agents[n]
        st = a.get("state")
        if st == "failed":
            c = "failed"
            failed.append(n + (" (" + a["failure"] + ")" if a.get("failure") else ""))
        elif st in ("stopping", "stopped"):
            c = "stopped"
        elif st != "running":
            c = "starting"
        elif not named:
            continue  # a handle names no agent the Witness knows: no per-agent activity
        elif world != "open":
            c = "waiting"
        elif a.get("done") == "runner exited 0" and episodes and a.get("episodes", 0) >= episodes:
            c = "finished"  # its allotment spent and the runner exited 0: nothing is due (see STALL_AFTER_S)
            finished.append(n)
        else:
            ref = max([x for x in (seen.get(n), open_ms, a.get("since")) if x is not None] or [now_ms])
            if now_ms - ref > stall_s * 1000 and not behind:
                c = "stalled"
                stalled.append(n)
            elif last.get(n) is not None and now_ms - last[n] <= stall_s * 1000:
                c = "acting"
            else:
                c = "waiting"
        classes[c] += 1
    return {"ready": sum(1 for a in agents.values() if a.get("state") == "running"), "agents_seen": len(agents),
            "acting": len(acting), "actions": s["actions"], "calls": s["calls"], "input_tokens": s["tin"],
            "output_tokens": s["tout"], "world": world, "classes": classes, "stall_check": named and not behind,
            "catching_up": behind, "stall_after_s": stall_s, "stalled": stalled[:LIST],
            "stalled_count": len(stalled), "failed": failed[:LIST], "failed_count": len(failed),
            "finished": finished[:LIST], "finished_count": len(finished), "probes": probes}

try:
    s = load() if lock is not None else fresh()
except Exception:
    s = fresh()
try:
    out = answer(s)
except Exception:  # a state the reader cannot use: forget it and read from byte 0, claiming no stall this poll
    try:
        os.unlink(state_path)
    except OSError:
        pass
    s = fresh()
    out = answer(s)
    out.update(catching_up=True, stall_check=False, stalled=[], stalled_count=0)
    out["classes"]["waiting"] += out["classes"]["stalled"]; out["classes"]["stalled"] = 0
if lock is not None:
    tmp = None
    try:
        fd, tmp = tempfile.mkstemp(dir=state_dir, prefix=run + ".", suffix=".tmp")
        with os.fdopen(fd, "w") as f:
            json.dump(s, f)
        os.replace(tmp, state_path)
        tmp = None
        for old in glob.glob(state_dir + "/*"):
            if not old.startswith(os.path.join(state_dir, run + ".")) and time.time() - os.stat(old).st_mtime > 86400:
                os.unlink(old)
    except OSError:
        pass  # the next poll starts over from byte 0
    finally:
        if tmp is not None:
            try:
                os.unlink(tmp)
            except OSError:
                pass
print(json.dumps(out))
"""


def human(n: int) -> str:
    return f"{n / 1e6:.1f}M" if n >= 1e6 else f"{n / 1e3:.0f}k" if n >= 1e3 else str(n)


class Keepalive(threading.Thread):
    """While a run holds a plugin's host: `status` every two minutes, so the plugin re-pins its firewall to this
    controller's address before an address change cuts the kit build's, the run's or the export's SSH."""

    def __init__(self, state: "TargetState", interval: float = 120.0):
        super().__init__(daemon=True)
        self.state, self.interval = state, interval
        self.stop_ = threading.Event()

    def run(self):
        while not self.stop_.wait(self.interval):
            try:
                self.state.touch()
            except Exception:  # information only: a failed status never affects the run
                pass

    def finish(self):
        self.stop_.set()


# Progress polls the run host this often while the run phase lasts, each poll bounded by PROGRESS_TIMEOUT_S.
PROGRESS_POLL_S = 10.0
PROGRESS_TIMEOUT_S = 30.0
# `ps` marks a running run stale when its newest heartbeat (written when a poll answers) is older than this. While
# every poll answers, heartbeats are at most one interval plus one poll apart (10 + 30 = 40 s, a poll that answers
# just inside its timeout); 50 s adds one more interval. A run reads stale only after a poll failed or hung.
STALE_AFTER_S = 2 * PROGRESS_POLL_S + PROGRESS_TIMEOUT_S
# `recovered`: `openswarm stop` ran `recover` for a run whose process died before execute; `gone-with-host`: `down`
# destroyed the lease while the record still read in flight.
TERMINAL = ("completed", "inert", "failed", "interrupted", "stopped", "recovered", "gone-with-host")
PROGRESS_STATE = "/run/openswarm-progress"  # the probe's default STATE_DIR on the run host
CLASSES = ("starting", "waiting", "acting", "finished", "stalled", "stopped", "failed")
COUNTS = ("ready", "agents_seen", "acting", "actions", "calls", "input_tokens", "output_tokens")


def utc_stamp(t: float) -> str:
    return time.strftime("%Y-%m-%dT%H:%M:%SZ", time.gmtime(t))


def parse_utc(stamp) -> float | None:
    """`utc_stamp`'s inverse; None for anything else (an older record, a hand-edited one)."""
    import calendar
    try:
        return float(calendar.timegm(time.strptime(str(stamp), "%Y-%m-%dT%H:%M:%SZ")))
    except (TypeError, ValueError):
        return None


def printable(value, limit: int) -> str:
    """`value` as text without control or other non-printable characters, at most `limit` of them."""
    return "".join(ch for ch in str(value) if ch.isprintable())[:limit]


def clean_summary(p) -> dict | None:
    """A probe reply (or a stored one) reduced to the shape the controller prints and stores: non-negative integer
    counts, known classes, at most five printable names of at most 80 characters per list. None when a count is
    missing or malformed, so a bad reply is a failed poll, never a crash."""
    if not isinstance(p, dict):
        return None

    def count(x):
        return x if isinstance(x, int) and not isinstance(x, bool) and 0 <= x < 1 << 53 else None
    out = {k: count(p.get(k)) for k in COUNTS}
    if any(v is None for v in out.values()):
        return None
    if p.get("world") in ("waiting", "open", "closed"):
        out["world"] = p["world"]
    c = p.get("classes")
    if isinstance(c, dict) and "finished" not in c:
        c = dict(c, finished=0)  # a progress file written before the class existed
    if isinstance(c, dict) and all(count(c.get(k)) is not None for k in CLASSES):
        out["classes"] = {k: c[k] for k in CLASSES}
    out["stall_check"] = p.get("stall_check") is True and "classes" in out
    out["catching_up"] = p.get("catching_up") is True
    st = p.get("stall_after_s")
    if isinstance(st, (int, float)) and not isinstance(st, bool) and 0 < st < 86400:
        out["stall_after_s"] = float(st)
    for k in ("stalled", "failed", "finished"):
        names = p.get(k) if isinstance(p.get(k), list) else []
        out[k] = [printable(n, 80) for n in names[:5] if isinstance(n, str)]
        out[k + "_count"] = max(count(p.get(k + "_count")) or 0, len(out[k]))
    if probe_line(p.get("probes")):
        out["probes"] = p["probes"]
    return out


def progress_path(project: "Project", run_id: str) -> Path:
    """The run's progress file: Progress's own, beside (never inside) the run record, so a heartbeat never
    overwrites what `run`, `stop` or `down` wrote there."""
    return project.state / "progress" / f"{run_id}.json"


def read_progress(project: "Project", run_id: str) -> dict:
    try:
        p = read_json(progress_path(project, run_id))
    except (OSError, ValueError, Refusal):
        return {}
    if not isinstance(p, dict):
        return {}
    out = {k: p.get(k) for k in ("phase", "phase_at", "heartbeat_at", "failed_polls") if k in p}
    if "phase" in out:
        out["phase"] = printable(out["phase"], 16)
    if p.get("progress") is not None:
        out["progress"] = clean_summary(p["progress"])
    return out


class Progress(threading.Thread):
    """Polls the run host every 10 s and prints one line: agents ready, acting, waiting, finished, stalled and failed,
    calls, raw tokens. With a `project`, every poll also writes the run's progress file (`progress_path`, atomically):
    `heartbeat_at` (UTC, the last poll that answered), `progress` (that poll's summary, `clean_summary`) and
    `failed_polls` (polls in a row that did not answer); `step()` records the workflow step as `phase` and
    `phase_at`. It never writes the run record. It stops writing and polling once the run record holds a terminal
    state or `openswarm stop` left its `.stop` marker, and after `finish()`."""

    def __init__(self, run, agents: int, interval: float = PROGRESS_POLL_S, project: "Project | None" = None,
                 clock=time.time, episodes: int = 0):
        super().__init__(daemon=True)
        self.run_, self.agents, self.interval = run, agents, interval
        self.episodes = int(episodes)  # the spec's agents.episodes, for the probe's `finished`; 0 claims none
        self.project, self.clock = project, clock
        self.lock = threading.Lock()
        self.stop_ = threading.Event()
        self.halted = False
        self.polled = False
        self.state: dict = {"id": run.id} if run is not None else {}
        self.t0 = time.monotonic()
        self.last = None
        self.failed_polls = 0
        self.tty = sys.stderr.isatty()

    def line(self, p: dict) -> str:
        t = int(time.monotonic() - self.t0)
        c = p.get("classes") if p.get("stall_check") else None
        agents = (f"acting {c['acting']}, waiting {c['waiting']}, finished {c['finished']}, stalled {c['stalled']}, "
                  f"failed {c['failed']}"
                  if c else f"acting {p['acting']}")
        if p.get("catching_up"):
            agents += " (catching up on the host's logs; no stall claimed)"
        return (f"  {t // 60}:{t % 60:02d}  agents ready {p['ready']}/{self.agents}, {agents}  "
                f"actions {p['actions']}  calls {p['calls']}  tokens in {human(p['input_tokens'])} out "
                f"{human(p['output_tokens'])} (raw usage, info only)")

    @staticmethod
    def trouble(p: dict) -> str:
        """The stalled and failed agents a poll names (at most five of each, then the count), or ''."""
        return "; ".join(f"{kind} {named_list(p.get(kind), p.get(kind + '_count'))}"
                         + (f" (no request, input or model call for over {p.get('stall_after_s') or STALL_AFTER_S:g} "
                            "s; a heuristic)" if kind == "stalled" else "")
                         for kind in ("stalled", "failed") if p.get(kind))

    def ended(self) -> bool:
        """`openswarm stop` asked, or the run record already holds a terminal state."""
        if (self.project.state / "runs" / f"{self.run_.id}.stop").exists():
            return True
        try:
            return read_json(self.project.run_record(self.run_.id)).get("state") in TERMINAL
        except (OSError, ValueError, Refusal, AttributeError):
            return False

    def persist(self, **fields) -> None:
        """Merge `fields` into the progress file; information only, so a failed write never affects the run."""
        if self.project is None:
            return
        with self.lock:
            if self.stop_.is_set() or self.halted:
                return
            try:
                if self.ended():
                    self.halted = True
                    return
                self.state.update(fields)
                path = progress_path(self.project, self.run_.id)
                path.parent.mkdir(mode=0o700, exist_ok=True)
                write_atomic(path, self.state)
            except Exception:  # noqa: BLE001 - progress is information
                pass

    def step(self, name: str) -> None:
        """The workflow step that starts now (`register`, `egress`, `execute`)."""
        self.persist(phase=name, phase_at=utc_stamp(self.clock()))

    def poll(self) -> dict | None:
        self.polled = True
        try:
            out = self.run_.remote("root").run(f"python3 -I - {self.run_.id} {STALL_AFTER_S:g} - - - {self.episodes}",
                                               stdin=PROGRESS.encode(), timeout=PROGRESS_TIMEOUT_S)
            text = out.text.strip() if out.rc == 0 else ""
            return clean_summary(json.loads(text.splitlines()[-1])) if text else None
        except Exception:  # progress is information; a failed poll never affects the run
            return None

    def tick(self) -> dict | None:
        """One poll, persisted: the summary, or None when the host did not answer or answered nonsense."""
        if self.halted:
            return None
        p = self.poll()
        if self.stop_.is_set():
            return None
        if not p:
            self.failed_polls += 1
            self.persist(failed_polls=self.failed_polls)
            return None
        self.failed_polls = 0
        self.last = p
        self.persist(heartbeat_at=utc_stamp(self.clock()), failed_polls=0, progress=p)
        return None if self.halted else p

    def run(self):
        printed, named, probes = 0.0, "", None
        while not self.stop_.wait(self.interval) and not self.halted:
            try:
                p = self.tick()
                if not p:
                    continue
                if p.get("probes") and p["probes"] != probes:  # the controller's line at open, once
                    probes = p["probes"]
                    if self.tty:
                        print(file=sys.stderr, flush=True)
                    say(f"  open     {probes} (live guests' root facts; the replay world reports after the close)")
                if self.trouble(p) != named:  # a new stall or failure gets its own line, once
                    named = self.trouble(p)
                    if named:
                        if self.tty:
                            print(file=sys.stderr, flush=True)
                        say(f"  agents   {named}")
                if self.tty:
                    print("\r" + self.line(p)[:160].ljust(160), end="", file=sys.stderr, flush=True)
                elif time.monotonic() - printed >= 30:
                    say(self.line(p))
                    printed = time.monotonic()
            except Exception:  # noqa: BLE001 - one bad poll or print never ends the thread
                continue

    def finish(self):
        self.stop_.set()
        with self.lock:  # a write in flight completes before this returns; none starts after
            pass
        if self.tty and self.last:
            print(file=sys.stderr, flush=True)
        if self.polled:
            self.forget_on_host()

    def forget_on_host(self) -> None:
        """Remove this run's probe state from the host once polling ends; best effort, a few seconds at most. A
        probe still running then can write it again, and a controller that died never gets here: the next probe
        of any run removes files untouched for a day, and `down` removes the host."""
        if self.is_alive():
            self.join(2.0)
        try:
            self.run_.remote("root").run(
                f"rm -f {PROGRESS_STATE}/{self.run_.id}.json {PROGRESS_STATE}/{self.run_.id}.lock "
                f"{PROGRESS_STATE}/{self.run_.id}.*.tmp", timeout=10)
        except Exception:  # noqa: BLE001 - information only
            pass


def freshness(record: dict, now: float) -> dict:
    """A running run's freshness for `ps`: the heartbeat's age (from `phase_at` before the first heartbeat) and
    whether it is older than STALE_AFTER_S. Empty for a run that is not running."""
    if record.get("state") != "running":
        return {}
    seen = parse_utc(record.get("heartbeat_at"))
    since = seen if seen is not None else parse_utc(record.get("phase_at"))
    age = None if since is None else max(0, int(now - since))
    return {"phase": record.get("phase"), "heartbeat_at": record.get("heartbeat_at"), "heartbeat_age_s": age,
            "stale": None if age is None else age > STALE_AFTER_S}


def named_list(names, count) -> str:
    names = [printable(n, 80) for n in names or []]
    more = (count or 0) - len(names)
    return ", ".join(names) + (f" (+{more} more)" if more > 0 else "")


def age_text(seconds) -> str:
    if seconds is None:
        return ""
    return f"{seconds}s" if seconds < 120 else f"{seconds // 60}m" if seconds < 7200 else f"{seconds // 3600}h"


# --------------------------------------------------------------------------------------------- run


class Interrupted(Exception):
    pass


def _interrupt(signum, frame):
    raise Interrupted(signal.Signals(signum).name)


def open_host_run(project: Project, run_id: str) -> Run:
    from .cli import open_run
    return open_run(project.state / "host", run_id)


def stop_on_host(run: Run, why: str) -> dict:
    """Stop a run where it is: end the controller, stop the run's services, then re-probe the host for survivors
    (`cleanup_check.py`: no service, VMM, cgroup, jail or netns of this run) and revoke the controller key."""
    out = {"why": why, "at": time.time()}
    if not (run.root / "ssh_config").exists() and run.config.get("host") != "local":
        out["note"] = "the run never reached the host's services; nothing to stop"
        return out
    remote = run.remote("root")
    # a `run` process polling for the controller (another terminal's) returns at once instead of waiting it out
    out["controller"] = workflow.kill_controller(remote, run.id)
    stopped = remote.run(f"systemctl stop {workflow.run_units(run.id)} 2>/dev/null; echo $?", timeout=300)
    out["services_stop"] = stopped.text.strip()
    probe = remote.run(f"python3 -I {workflow.REMOTE_HOME}/cleanup_check.py --run-id {run.id}", timeout=300)
    try:
        cleanup = workflow.last_json(probe.text)
    except Refusal:
        cleanup = {"ok": False, "error": (probe.text + probe.err.decode(errors="replace"))[-400:]}
    out["host_reprobe"] = cleanup
    out["clean"] = probe.rc == 0 and cleanup.get("ok") is True
    out["unresolved"] = [] if out["clean"] else workflow.cleanup_unresolved(cleanup)
    try:
        workflow.step(run, "close")
        out["controller_key_revoked"] = True
    except Exception as error:  # the host may be unreachable; record it
        out["controller_key_revoked"] = f"{type(error).__name__}: {str(error)[:200]}"
    write_atomic(run.root / "stopped.json", out)
    return out


def recover_on_host(run: Run) -> dict:
    """`recover` for a run whose execute never succeeded; prints and returns its outcome and unresolved list.
    A refusal is reported, never raised: the caller's original failure stands."""
    code = None
    try:
        workflow.phase(run, "recover")
    except Exception as again:  # a refusal or a transport error; neither may replace the original failure
        code = getattr(again, "code", "step-failed")
        if not (run.root / "recovery" / "recovery.json").is_file():
            say(f"  recover   {again}")
    path = run.root / "recovery" / "recovery.json"
    unresolved = (read_json(path).get("unresolved") or []) if path.is_file() else None
    say(f"  recover   {code or 'clean'}; unresolved: {len(unresolved) if unresolved is not None else 'unknown'}"
        + (f" (record {path})" if path.is_file() else ""))
    for u in unresolved or []:
        say(f"  unresolved {u.get('what')}: {u.get('why')}")
    return {"refusal": code, "unresolved": unresolved, "record": str(path) if path.is_file() else None}


def results(run: Run) -> dict:
    export = run.root / "export"
    acceptance = read_json(export / "acceptance.json") if (export / "acceptance.json").is_file() else {}
    edge = acceptance.get("edge_refusals") or {}
    gateway = acceptance.get("gateway_refusals") or {}
    calls = tin = tout = 0
    for spend in export.glob("tree/var/lib/openswarm/*/gateway/spend.jsonl"):
        for line in spend.read_text().splitlines():
            row = json.loads(line)
            calls += 1
            tin += row.get("input_tokens") or 0
            tout += row.get("output_tokens") or 0
    return {"accepted": acceptance.get("export_acceptance_passed"), "replay_match": acceptance.get("world_replay_match"),
            "edge_limit_refusals": edge.get("limit_refusals"), "edge_other": edge.get("reasons"),
            "gateway_refusals": gateway, "actions": acceptance.get("actions"), "calls": calls,
            "input_tokens": tin, "output_tokens": tout, **controller_probes(export)}


def controller_probes(export: Path) -> dict:
    """The controller's probe counts from the export's `controller.json` (its last one): `probes`, the line it printed
    (`probe_line`), and `probe_counts`, every selected guest's passed, skipped, failed and missing. Both None for an
    export without them (a kit from before the native probe summary)."""
    found = sorted(export.glob("tree/var/lib/openswarm/*/controller/evidence/*/*/controller.json"))
    try:
        doc = read_json(found[-1]) if found else {}
    except (OSError, ValueError, Refusal):
        doc = {}
    p = doc.get("probes") if isinstance(doc, dict) and isinstance(doc.get("probes"), dict) else {}
    s = p.get("summary") if isinstance(p.get("summary"), dict) else {}
    counts = {k: s.get(k) for k in ("passed", "skipped", "failed", "missing")}
    ok = all(isinstance(v, int) and not isinstance(v, bool) and v >= 0 for v in counts.values())
    return {"probes": probe_line(p.get("line")), "probe_counts": counts if ok else None}


def agent_episodes(run: Run) -> list:
    """Every agent episode's root facts in the export (launch, state, exit, ms, CPU, peak memory)."""
    out = []
    for receipt in sorted((run.root / "export").glob("tree/var/lib/openswarm/*/evidence/receipts/event-*.json")):
        try:
            fact = (json.loads(receipt.read_text()).get("fact") or {})
        except ValueError:
            continue
        if fact.get("k") == "episode" and fact.get("launch") != "world":
            out.append({k: fact.get(k) for k in ("launch", "state", "exit_code", "ms", "cpu_usec", "peak_mem_bytes",
                                                 "oom_kills")})
    return out


def inert(r: dict) -> bool:
    """A run in which no agent acted: the services and the record can all pass while the swarm did nothing (an
    agent that never started, a model that never answered). That is a failed experiment, never `completed`."""
    return not r.get("actions")


def keep_record(project: Project, run: Run, runs_dir: Path) -> None:
    """The run's record in the project, where `compare` and `repeat` read it: a copy of the export (sealed by its
    own manifest.json; the copy is checked against it) and the lock's lineage as a claim (`lineage.json`, never
    read for a label). A copy, not a link: the project's runs/ stays whole when the user's state is cleared."""
    source, dest = run.root / "export", runs_dir / "export"
    manifest = read_json(source / "manifest.json")
    files = manifest.get("files") or {}
    for rel in files:  # exactly the sealed files: no symlink, no path outside the export, nothing unlisted
        parts = Path(rel).parts
        if not parts or Path(rel).is_absolute() or ".." in parts:
            raise Refusal("evidence-rejected", f"the export manifest names an unsafe path: {rel!r}")
        if (source / rel).is_symlink() or not (source / rel).is_file():
            raise Refusal("evidence-rejected", f"{rel} in the export is not a regular file")
    for rel, digest in sorted(files.items()):
        (dest / rel).parent.mkdir(parents=True, exist_ok=True)
        shutil.copyfile(source / rel, dest / rel, follow_symlinks=False)
        if sha256_file(dest / rel) != digest:
            raise Refusal("evidence-rejected", f"the copy of {rel} in {runs_dir} does not match the export manifest")
    shutil.copyfile(source / "manifest.json", dest / "manifest.json", follow_symlinks=False)
    lineage = project.lock().get("lineage")
    if lineage:
        write_atomic(runs_dir / "lineage.json", {
            "schema": "openswarm.lineage/1",
            "note": "copied from openswarm.lock: a claim, not evidence (compare computes lab-equivalence from the record)",
            "lineage": lineage}, mode=0o644)


def host_push(run: Run, arch: archive.Archive, background: list, record: dict, rid: str, run_id: str, lease: str) -> dict:
    """ARCHIVE_CONTRACT.md §5.3 on a host run: the grant (asked again now when the background ask failed) is
    written beside the deployment as `archive.json`, the kit's `openswarm archive push` runs there, and `push.json`
    comes back into the state record. Nothing here fails the run; the gate reads what is recorded."""
    out: dict = {}
    grant_bg = next((b for b in background if b.what == "grant"), None)
    grant = grant_bg.wait(30) if grant_bg is not None else None
    target = record["target"]
    if grant is None:
        try:
            grant = arch.grant(target, lease, rid, archive.utc(time.time() + 3600))
        except archive.Unreachable as e:
            out["push"] = {"rid": rid, "notice": f"failed: no grant: {str(e)[:300]}"}
            say(f"archive  no grant: {str(e)[:200]}; the bundle stays on the host and the gate reports it")
            return out
    out["grant"] = grant
    deployment = f"/etc/openswarm/deployments/{run.id}"
    grant_text = (json.dumps(archive.grant_file(grant, rid, run_id, target, lease)) + "\n").encode()
    remote = run.remote("root")
    written = remote.run(f"umask 077 && cat > {deployment}/archive.json", stdin=grant_text, timeout=60)
    if written.rc != 0:
        out["push"] = {"rid": rid, "notice": f"failed: could not write the grant on the host: {written.err[-300:]!r}"}
        return out
    binary = f"{workflow.kit_remote(run)}/artifacts/openswarm"
    pushed = remote.run(f"{binary} archive push /var/lib/openswarm/{run.id} --grant {deployment}/archive.json",
                        timeout=workflow.bounded(run, 1800))
    try:
        receipt = json.loads(pushed.out.decode().strip().splitlines()[-1]) if pushed.out.strip() else None
    except (ValueError, IndexError):
        receipt = None
    if not isinstance(receipt, dict):
        receipt = {"rid": rid, "notice": f"failed: archive push exit {pushed.rc}: {pushed.err[-300:].decode(errors='replace')}"}
    out["push"] = receipt
    say(f"archive  push {receipt.get('object_key') or ''} notice {receipt.get('notice')}")
    return out


# What a partial push needs left before a lease's cut-path hard stop (workflow.lease_left_s): the push itself, and
# the collector run first only with this much more. Each remote call is bounded by the time left as well.
PUSH_MIN_S = 120
COLLECT_MIN_S = workflow.COLLECT_MIN_S


def collector_deferred(run: Run, refusal: Refusal | None = None) -> bool:
    """Whether `execute` left the collector to `run --on`: a leased host's `deferred` collector in the execute
    receipt, or a refusal (or failed execute receipt) typed `collect_after_export`."""
    receipt = run.receipt("execute") or {}
    return (bool(refusal is not None and refusal.collect_after_export)
            or bool((receipt.get("error") or {}).get("collect_after_export"))
            or ((receipt.get("data") or {}).get("collector") or {}).get("state") == "deferred")


def collect_after_export(run: Run, record: dict, label: str = "after the evidence export") -> dict:
    """The deferred collector (or an interrupted or stopped run's), run when COLLECT_MIN_S is left before the lease's
    hard stop (its timeout bounded by the time left), else skipped. Recorded in the run record either way."""
    left = workflow.lease_left_s(run.config)
    if left is not None and left < COLLECT_MIN_S:
        out = {"state": "skipped",
               "why": f"{int(max(0, left))} s left before the lease's TTL (needs {COLLECT_MIN_S})"}
        say(f"  collector skipped: {out['why']}")
    else:
        out = workflow.collect(run)
        say(f"  collector {out.get('state')} ({label})")
    record.setdefault("archive", {})["collector"] = out
    return out


def collect_deferred(run: Run, refusal: Refusal | None, record: dict) -> None:
    """After the export, the collector a leased host's `execute` deferred, where main would have collected: always
    after a successful execute (main collected there), and after a failed one only with archiving on (main collected
    a failed run only then). Best effort: a failure is recorded, never raised."""
    if not collector_deferred(run, refusal):
        return
    succeeded = (run.receipt("execute") or {}).get("ok") is True
    if not succeeded and not workflow.archives(run):
        return
    try:
        collect_after_export(run, record)
    except Exception as error:  # the host may be unreachable; the push then reports the missing bundle
        record.setdefault("archive", {})["collector"] = {"state": "failed", "why": f"{type(error).__name__}: "
                                                         f"{str(error)[:300]}"}


def push_partial(run: Run, arch, archive_state: str, background: list, record: dict, rid: str, run_id: str,
                 collect: bool, phase: str) -> None:
    """#8 A13: a run that failed, was interrupted or was stopped after it was announced still gets its bundle pushed:
    with `collect`, the collector unit (`--final`) first packs what was recorded (an interrupted or stopped run; a
    failed one was collected by its execute step, except one cut at its lease), then `host_push` as after a completed
    run. On a leased host both run only with the time left after the evidence export (PUSH_MIN_S, and
    `collect_after_export`'s COLLECT_MIN_S), and a skip is recorded with its reason. A run that failed
    before its controller wrote a plan has no bundle: its receipt says `failed: no bundle: <phase>` (the refusal, or
    `interrupted`, `stopped`), so the gate names the cause. Best effort: nothing here changes the run's outcome."""
    if arch is None or archive_state != "on" or not (record.get("archive") or {}).get("announced"):
        return
    if collect:
        try:  # best effort, like the push below
            collect_after_export(run, record, label="the run's bundle, partial")
        except Exception as error:
            record["archive"]["collector"] = {"state": "failed", "why": f"{type(error).__name__}: {str(error)[:300]}"}
    left = workflow.lease_left_s(run.config)
    if left is not None and left < PUSH_MIN_S:
        # after the evidence export, only with the time left before the lease's TTL: skipped, with the reason
        record["archive"]["push"] = {"rid": rid, "notice": f"skipped: {int(max(0, left))} s left before the lease's "
                                     "TTL; the exported evidence is local"}
        say(f"  archive  push skipped: {int(max(0, left))} s of lease left")
        return
    try:
        record["archive"].update(host_push(run, arch, background, record, rid, run_id, record.get("lease")))
    except Exception as error:  # the host may be unreachable; the gate reports the missing bundle
        record["archive"]["push"] = {"rid": rid, "notice": f"failed: {type(error).__name__}: {str(error)[:300]}"}
        say(f"  archive  push failed: {str(error)[:200]}")
    push = record["archive"].get("push")
    if isinstance(push, dict) and str(push.get("notice") or "").startswith("failed: no bundle"):
        push["detail"] = push["notice"]
        push["notice"] = f"failed: no bundle: {phase}"


def cmd_run(args) -> int:
    result = {"outcome": "refused"}
    try:
        code = run_once(args, result)
        result.setdefault("exit", code)
        return code
    except Refusal as refusal:
        result.update(refusal=refusal.code, exit=2)
        raise
    finally:
        if args.result:  # `sweep --on` reads each arm's outcome here (its stdout is the user's screen)
            write_atomic(Path(args.result), result, mode=0o644)


def run_once(args, result: dict) -> int:
    project = Project(Path(args.spec or SPEC), Path(args.home) if args.home else None)
    ttl_s = duration(args.ttl) if args.ttl else DEFAULT_TTL_S
    p = make_plan(project, args.on, args.rekit)
    state = p.get("target_state") or TargetState(project, p["target"])  # the one whose lease the plan resolved
    plugin_plan = None
    if p["target"]["kind"] == "plugin":
        need = {k: v for k, v in p["need"].items() if k != "breakdown"}
        plugin_plan = state.call("plan", need=need, ttl_s=ttl_s)
        adopt_prebuilt(p, plugin_plan)
    try:
        kf = key_file(p["summary"])
        key = f"{kf} (0600; sealed on the host, never sent to the target plugin)" if kf else "none (mock gateway)"
    except Refusal as refusal:
        if not args.plan:
            raise
        kf, key = None, f"MISSING: {str(refusal).split(': ', 1)[-1].splitlines()[0]}"
    # the archive policy (ARCHIVE_CONTRACT.md §3), before anything is leased: a missing token refuses here
    spec_text = project.spec.read_text()
    archive_state, arch = archive.Archive.from_spec(workflow.parse_spec(spec_text), getattr(args, "no_archive", False))
    if arch is not None:
        say(f"archive  {arch.url} ({archive_state}; gate {'on' if arch.gate else 'off'})")
    print_plan(p, plugin_plan, key)
    if args.plan:
        return 0
    run_id = args.id or f"r{time.strftime('%m%d-%H%M%S')}"
    if not RUN_ID.match(run_id):
        raise Refusal("bad-input", "--id: 2..24 of [a-z0-9-], starting with a letter")
    # the run's one id (LIVE_API §3, ADR-0006): minted here, at the plan; `run_id` stays the directory's name
    rid = mint_rid()
    record = {"id": run_id, "rid": rid, "target": p["target"]["name"], "spec": str(project.spec),
              "started_at": time.time(), "pid": os.getpid(), "pid_identity": identity_of(os.getpid()),
              "pid_identity_tz": IDENTITY_TZ,
              "state": "starting", "agents": p["summary"]["agents"],
              "archive": {"state": archive_state,
                          **({"url": arch.url, "gate": arch.gate, "token_env": arch.token_env,
                              # the run is announced (planned notice, grant) just before its controller starts: a
                              # start refused before that is never left `planned` nor expected by the gate
                              "announced": False} if arch else {})}}
    project.save_run(record)
    background: list = []
    result.update(run_id=run_id, rid=rid, outcome="started")
    old = {s: signal.signal(s, _interrupt) for s in (signal.SIGINT, signal.SIGTERM)}
    run = progress = keepalive = None
    t0 = time.monotonic()
    scratch = Path(tempfile.mkdtemp(prefix="drive-", dir=project.state))
    try:
        drive = scratch / workflow.WORLD_DRIVE
        if world_drive(project, drive) is None:  # before any lease: a changed world is refused here
            drive = None
        # the run's lease need (make_plan's, which decided on reusing a lease; adopt_prebuilt's for a baked image)
        min_left = p.get("min_left_s") or lease_need(p["summary"], build=bool(p["need"].get("build")))[0]
        host = state.ensure(p["need"], ttl_s, min_left)
        keepalive = Keepalive(state)
        keepalive.start()
        lease = state.data.get("lease") or archive.lease_of_host(host["host"])
        record.update(host=state.data.get("host"), lease=lease, state="kit")
        project.save_run(record)
        if arch is not None:
            # §5.1 to §5.3, in the background: the run never waits for the archive service
            target_name = p["target"]["name"]
            details = {"region": (plugin_plan or {}).get("region"), "size": (plugin_plan or {}).get("size"),
                       "kit": None, "controller": socket.gethostname(),
                       "started_at": archive.utc(state.data.get("up_at") or time.time()),
                       "address": archive.ssh_address(state.data.get("host"), state.data.get("port", 22))}
            # the archiver's pull fallback reaches the host here; a lease seen before at another address is
            # re-addressed with PATCH as well, for a service that keeps a repeated register's first answer
            before = state.data.get("archive_address") if state.data.get("archive_address_lease") == lease else None
            changed = before is not None and details["address"] is not None and before != details["address"]
            state.data.update(archive_address=details["address"], archive_address_lease=lease)
            state.save()

            def register(address=details["address"]):
                status = arch.register(target_name, lease, **details)
                if changed:
                    arch.readdress(target_name, lease, address)
                return status
            background.append(archive.Background("register", register, arch))
            notice = {"rid": rid, "source_name": run_id, "target": target_name, "lease": lease,
                      "world": p["summary"]["world"], "agents": p["summary"]["agents"],
                      "duration_secs": archive.duration_secs(p["summary"].get("duration_s")),
                      "spec_digest": f"sha256:{archive.sha256_hex(spec_text.encode())}"}
            background.append(archive.Background("planned", lambda: arch.planned(notice, archive_state == "on"), arch))
            if archive_state == "on":
                expires = archive.utc((state.data.get("expires_at") or time.time() + 24 * 3600) + 3600)
                background.append(archive.Background("grant", lambda: arch.grant(target_name, lease, rid, expires), arch))
            # the host now; the run (planned, grant) after setup admitted it (#8 A13, below)
            background[0].start()
        kit = ensure_kit(project, state, args.rekit)
        # the lease again, now that the kit is there: `ensure_plugin` may have leased a fresh host after the need was
        # judged without a build, or a baked image's kit may not have been usable and was built. Refused here,
        # before setup, nothing of the run has started and no model call was made
        expires = state.data.get("expires_at") if p["target"]["kind"] == "plugin" else None
        if expires is not None:
            rest, _ = lease_need(p["summary"], build=False)
            left = expires - time.time()
            if left < rest:
                have = f"after the kit step the {p['target']['name']} lease {lease} has {{}} min left"
                raise Refusal("lease-short", f"{lease_short(rest, left, have)}; nothing of the run started.\n  fix: "
                              f"openswarm down --on {p['target']['name']}, then rerun on a fresh lease (its kit "
                              "is pinned now)")
        record.update(kit=kit["kit_digest"], state="setup")
        project.save_run(record)
        say(f"run      {run_id}: setup (preflight, connect, probe, admit, transfer)")
        from .cli import DEFAULT_POLICY, cmd_setup
        local = host["host"] == "local"
        ns = argparse.Namespace(
            runs_root=str(project.state / "host"), run_id=run_id, rid=rid, no_archive=(archive_state == "opted-out"),
            host=host["host"], identity=host["identity"],
            known_hosts=host["known_hosts"], spec=str(project.spec), kit=kit["kit"], kit_digest=kit["kit_digest"],
            resolver=f"{kit['on_host']}/artifacts/openswarm" if local else "host", world_manifest=None,
            world_drive=str(drive) if drive else None,
            kit_on_host=kit["on_host"], provider_key_file=str(kf) if kf else None, policy=str(DEFAULT_POLICY),
            admission_command=None, expect_actions=None, faults=getattr(args, "faults", None),
            # what the controller's lock says this run is made from, for the run's provenance (#8 A5): the
            # controller writes them into public/seal.json as its claims
            lock_sha256=sha256_file(project.lock_path) if project.lock_path.is_file() else None,
            kit_pin=project.pinned_kit(),
            # a plugin lease's end: the controller's wait ends workflow.EXPORT_RESERVE_S before it
            lease_expires_at=state.data.get("expires_at") if p["target"]["kind"] == "plugin" else None)
        cmd_setup(ns)

        def announce(step_name: str) -> None:
            """Just before the controller starts (after prepare, register and egress): the planned notice and the
            grant, in the background. A start refused before this is never announced (#8 A13)."""
            if progress is not None:
                progress.step(step_name)
            if arch is None or step_name != "execute" or record["archive"].get("announced"):
                return
            for b in background[1:]:
                b.start()
            record["archive"]["announced"] = True
            project.save_run(record)
        run = open_host_run(project, run_id)
        record["state"] = "running"
        project.save_run(record)
        say(f"run      {run_id}: register, egress, execute ({p['summary']['duration_s']:g} s of game time)")
        progress = Progress(run, p["summary"]["agents"], project=project, episodes=p["summary"].get("episodes") or 0)
        progress.start()
        try:
            workflow.phase(run, "run", before=announce)
        finally:
            progress.finish()
        record["state"] = "exporting"
        project.save_run(record)
        say(f"run      {run_id}: export (evidence archive, verify_native.py, host cleanup readback)")
        workflow.phase(run, "export")
        collect_deferred(run, None, record)  # a leased host: the evidence export went first
        if arch is not None and archive_state == "on":
            record["archive"].update(host_push(run, arch, background, record, rid, run_id, lease))
            project.save_run(record)
        workflow.phase(run, "close")
        r = results(run)
        runs_dir = project.dir / "runs" / run_id
        (project.dir / "runs").mkdir(exist_ok=True)
        runs_dir.mkdir()  # a fresh run id: never write into something that was already there
        keep_record(project, run, runs_dir)
        outcome = "inert" if inert(r) else "completed"
        if arch is not None:
            for b in background:
                b.wait(30)
            record["archive"]["log"] = list(arch.log)
            grant_bg = next((b for b in background if b.what == "grant"), None)
            if grant_bg is not None and grant_bg.result and "grant" not in record["archive"]:
                record["archive"]["grant"] = grant_bg.result
        write_atomic(runs_dir / "run.json", dict(record, results=r, state=outcome), mode=0o644)
        record.update(state=outcome, finished_at=time.time(), results=r)
        project.save_run(record)
        if outcome == "inert":
            episodes = agent_episodes(run)
            say(f"\n{run_id}: FAILED: no agent acted (actions {r['actions'] or 0}, model calls {r['calls']}); the "
                f"services, replay and record passed, the swarm did nothing")
            for e in episodes[:4]:
                say(f"  episode   {e['launch']}: {e['state']}, exit {e['exit_code']}, {e['ms']} ms, CPU "
                    f"{(e['cpu_usec'] or 0) / 1000:.1f} ms, peak {(e['peak_mem_bytes'] or 0) // 1024} KiB, "
                    f"OOM kills {e['oom_kills'] or 0}")
            if len(episodes) > 4:
                say(f"  episode   ... {len(episodes) - 4} more")
            if r.get("probes"):
                say(f"  {r['probes']} (every guest's root facts: agents, live and replay world)")
            say(f"  evidence  {runs_dir}/export")
            say(f"  host      {state.data.get('host')} stays up; `openswarm down` tears it down")
            print(json.dumps({"run_id": run_id, "outcome": "inert", **r}))
            result.update(outcome="inert", record=str(runs_dir), host=state.data.get("host"),
                          lease=state.data.get("lease"))
            return 3
        other = ", ".join(f"{k} {v}" for k, v in (r["edge_other"] or {}).items())
        edge = (f"edge refusals {r['edge_limit_refusals']} at its per-agent limits ({other}): agents' bursts, recorded, "
                "not a failure" if r["edge_limit_refusals"] else
                f"edge refusals 0{f' (other closes: {other})' if other else ''}")
        say(f"\n{run_id}: completed in {time.monotonic() - t0:.0f} s; replay {'match' if r['replay_match'] else 'MISMATCH'}"
            f"; {edge}; actions "
            f"{r['actions']}; model calls {r['calls']}; tokens in {human(r['input_tokens'])} out "
            f"{human(r['output_tokens'])} (raw usage)")
        if r.get("probes"):
            say(f"  {r['probes']} (every guest's root facts: agents, live and replay world)")
        say(f"  evidence  {runs_dir}/export  (accepted by verify_native.py; host cleanup readback clean)")
        timed = runs_dir / "export" / "start-timings.json"
        if timed.is_file():
            from .timings import table
            try:
                say(table(read_json(timed)))
            except (KeyError, TypeError, ValueError):
                pass
        say(f"  next      openswarm compare {run_id} --lab")
        say(f"  host      {state.data.get('host')} stays up for the next run (lease to "
            f"{time.strftime('%H:%M', time.localtime(state.data['expires_at'])) if state.data.get('expires_at') else 'yours'}"
            f"); `openswarm down` tears it down")
        print(json.dumps({"run_id": run_id, "outcome": "completed", **r}))
        result.update(outcome="completed", record=str(runs_dir), host=state.data.get("host"),
                      lease=state.data.get("lease"))
        return 0
    except Interrupted as why:
        for s in (signal.SIGINT, signal.SIGTERM):
            signal.signal(s, signal.SIG_IGN)  # a second Ctrl-C must not abandon the teardown
        say(f"\n{why}: tearing down run {run_id} ...")
        record.update(state="interrupted", finished_at=time.time())
        if run is None and (project.state / "host" / run_id / "config.json").exists():
            run = open_host_run(project, run_id)
        if run is not None:
            stopped = stop_on_host(run, f"{why} during `run`")
            record["stop"] = stopped
            say(f"  controller {stopped.get('controller')}; services stopped; host re-probed: "
                f"{'clean (no service, VMM, cgroup, jail or netns of this run left)' if stopped.get('clean') else 'NOT CLEAN: ' + json.dumps(stopped.get('host_reprobe'))[:300]}")
            push_partial(run, arch, archive_state, background, record, rid, run_id, collect=True,
                         phase="interrupted")
        else:
            say("  nothing was registered on the host yet" + ("; a kit build keeps running there (resumable)"
                                                            if record.get("state") == "kit" else ""))
        project.save_run(record)
        say("  the host stays leased: `openswarm down` destroys it")
        print(json.dumps({"run_id": run_id, "outcome": "interrupted", "clean": (record.get("stop") or {}).get("clean")}))
        result.update(outcome="interrupted")
        return 130
    except Refusal as refusal:
        stop_file = project.state / "runs" / f"{run_id}.stop"
        if stop_file.exists():
            record = dict(record, **read_json(project.run_record(run_id)))  # keep what `stop` recorded
            record.update(state="stopped", finished_at=time.time())
            if run is not None:
                # `stop` ended the controller and the services: pack what was recorded and push it (#8 A13)
                push_partial(run, arch, archive_state, background, record, rid, run_id, collect=True, phase="stopped")
            project.save_run(record)
            say(f"{run_id}: stopped by `openswarm stop` (see `openswarm ps`)")
            result.update(outcome="stopped")
            return 3
        result.update(outcome="failed", phase=record.get("state"), refusal=refusal.code)
        record.update(state="failed", finished_at=time.time(), refusal=refusal.code, message=str(refusal)[:600])
        project.save_run(record)
        if run is not None and refusal.code not in ("evidence-rejected",) and run.receipt("execute"):
            say(f"{run_id}: failed ({refusal.code}); collecting evidence and cleaning the host ...")
            try:
                workflow.phase(run, "export")
            except Refusal as again:
                say(f"  export: {again.code} (diagnostics kept in {run.root / 'export'})")
            # the run's bundle, partial when it failed (the execute step ran the collector), pushed before close
            # a leased host's execute left the collector to here, after the export (whether the export succeeded
            # or not), with the time left; the push then carries its bundle
            collect_deferred(run, refusal, record)
            push_partial(run, arch, archive_state, background, record, rid, run_id, collect=False,
                         phase=refusal.code)
            project.save_run(record)
            try:
                workflow.phase(run, "close")
            except Refusal:
                pass
        elif (run is not None and refusal.code == "evidence-rejected" and run.receipt("execute")
              and run.receipt("close") is None and collector_deferred(run, refusal)):
            # the export rejected the evidence (verify_native.py, survivors, missing paths, a hash): no re-export and
            # no close, as before. A leased host's collector, deferred past the export, still builds the bundle
            # main's execute had built, and the partial push carries it. Only a leased host whose collector was
            # deferred, and only before close: a host without a lease keeps main's behaviour, and keep_record's
            # rejection after close must not collect or push a second time over the recorded push
            collect_deferred(run, refusal, record)
            push_partial(run, arch, archive_state, background, record, rid, run_id, collect=False,
                         phase=refusal.code)
            project.save_run(record)
        elif run is not None and run.receipt("execute") is None and (run.root / "ssh_config").exists():
            # a partial registration or a failed egress: no execute receipt, so recover instead of export (S1b)
            say(f"{run_id}: failed ({refusal.code}) before execute; recovering (ownership check, stop, host "
                f"cleanup readback) ...")
            record["recovery"] = recover_on_host(run)
            project.save_run(record)
            try:
                workflow.phase(run, "close")
            except Refusal:
                pass
        raise
    finally:
        if keepalive is not None:
            keepalive.finish()
        shutil.rmtree(scratch, ignore_errors=True)
        for s, h in old.items():
            try:
                signal.signal(s, h)
            except (TypeError, ValueError):
                pass


# --------------------------------------------------------------------------------------------- ps, logs, stop, down


def running(record: dict) -> bool:
    return (record.get("state") not in TERMINAL and record.get("pid")
            and identity_of(record["pid"], tz=record.get("pid_identity_tz"))
            == record.get("pid_identity"))


def cmd_ps(args, now: float | None = None) -> int:
    project = Project.here(args.project)
    now = time.time() if now is None else now
    rows = []
    for r in project.runs():
        live = running(r)
        state = r.get("state") if live or r.get("state") in TERMINAL \
            else f"{r.get('state')} (process gone)"
        seen = read_progress(project, r["id"]) if live and r.get("state") == "running" else {}
        fresh = freshness(dict(r, **seen), now) if live else {}
        last = seen.get("progress")
        if fresh and last:
            fresh.update(failed_polls=seen.get("failed_polls"), catching_up=last["catching_up"], stalled=last["stalled"],
                         stalled_count=last["stalled_count"], failed_agents=last["failed"],
                         failed_count=last["failed_count"], finished=last["finished"],
                         finished_count=last["finished_count"],
                         stall_after_s=last.get("stall_after_s", STALL_AFTER_S))
        if fresh and (project.state / "runs" / f"{r['id']}.stop").exists():
            state = "stopping"  # `openswarm stop` asked; its heartbeat ended on purpose
            fresh["stale"] = False
        elif fresh.get("stale"):
            state = f"{state} (stale)"
        res = r.get("results") or {}
        rows.append({"run": r["id"], "target": r.get("target"), "host": r.get("host"), "state": state,
                     "started": time.strftime("%m-%d %H:%M", time.localtime(r.get("started_at", 0))),
                     "agents": r.get("agents"), "replay": {True: "match", False: "MISMATCH"}.get(res.get("replay_match"), ""),
                     "calls": res.get("calls"), **fresh})
    hosts = []
    for path in sorted((project.state / "targets").glob("*/target.json")):
        t = read_json(path)
        left = (t["expires_at"] - time.time()) if t.get("expires_at") and t.get("state") == "up" else None
        hosts.append({"target": t["target"]["name"], "host": t.get("host"), "state": t.get("state"),
                      "lease": t.get("lease"), "minutes_left": None if left is None else max(0, int(left / 60)),
                      "kits": sorted(k[:16] for k in t.get("kits", {}))})
    if args.json:
        print(json.dumps({"runs": rows, "targets": hosts}))
        return 0
    print(f"{'RUN':<14} {'TARGET':<10} {'HOST':<16} {'STATE':<22} {'STARTED':<12} {'AGENTS':>6}  REPLAY  CALLS  SEEN")
    for r in rows:
        print(f"{r['run']:<14} {str(r['target']):<10} {str(r['host']):<16} {str(r['state']):<22} {r['started']:<12} "
              f"{str(r['agents']):>6}  {str(r['replay']):<6}  {r['calls'] if r['calls'] is not None else '':<5}  "
              f"{age_text(r.get('heartbeat_age_s')) + ' ago' if r.get('heartbeat_age_s') is not None else ''}".rstrip())
    for r in rows:
        trouble = Progress.trouble({"stalled": r.get("stalled"), "stalled_count": r.get("stalled_count"),
                                    "failed": r.get("failed_agents"), "failed_count": r.get("failed_count"),
                                    "stall_after_s": r.get("stall_after_s", STALL_AFTER_S)})
        if r.get("catching_up"):
            trouble = "; ".join(x for x in ("catching up on the host's logs, no stall claimed", trouble) if x)
        if trouble:
            print(f"{r['run']}: {trouble} (as of the last heartbeat)")
        if r.get("finished_count"):
            print(f"{r['run']}: finished {named_list(r.get('finished'), r['finished_count'])} (every episode of "
                  "the allotment run and the runner exited 0; as of the last heartbeat)")
    if any(r.get("stale") for r in rows):
        print(f"(stale: no heartbeat from the run host for over {STALE_AFTER_S:g} s; `openswarm logs RUN` shows the "
              "controller)")
    if not rows:
        print("(no runs in this project)")
    print()
    print(f"{'TARGET':<10} {'HOST':<16} {'STATE':<8} {'LEASE':<14} {'LEFT':>6}  KITS")
    for h in hosts:
        print(f"{h['target']:<10} {str(h['host']):<16} {str(h['state']):<8} {str(h['lease']):<14} "
              f"{'' if h['minutes_left'] is None else str(h['minutes_left']) + 'm':>6}  {', '.join(h['kits'])}")
    if not hosts:
        print("(no targets used)")
    return 0


def find_run(project: Project, run_id: str) -> dict:
    path = project.run_record(run_id)
    if not re.fullmatch(r"[a-z][a-z0-9-]{0,22}[a-z0-9]", run_id) or not path.is_file():
        known = ", ".join(r["id"] for r in project.runs()[-5:]) or "none"
        raise Refusal("bad-input", f"no run {run_id!r} in this project (recent: {known}); `openswarm ps` lists them")
    return read_json(path)


def touch_target(project: Project, name) -> None:
    """Before reaching a run's host from a second shell: let the target's plugin re-pin its firewall."""
    path = project.state / "targets" / str(name) / "target.json"
    if not path.is_file():
        return
    try:
        state = TargetState(project, read_json(path)["target"])
        state.touch()
    except (Refusal, KeyError, ValueError):
        pass  # the SSH that follows says what is wrong


def cmd_view(args) -> int:
    """The live 3D viewer for a run on its host (the newest run when none is named): `osviz serve` mirroring
    the run's record over the operator's SSH (`workflow.viewer_command`). Start it before or during the run."""
    project = Project.here(args.project)
    runs = project.runs()
    run_id = args.run or (runs[-1]["id"] if runs else None)
    if not run_id:
        raise Refusal("bad-input", "no run in this project yet: `openswarm run --on TARGET` first")
    record = find_run(project, run_id)
    touch_target(project, record.get("target"))
    if not (project.state / "host" / run_id / "config.json").exists():
        raise Refusal("out-of-order", f"{run_id} has no host yet; view it once `run` says setup")
    source = workflow.viewer_source()
    command = workflow.viewer_command(open_host_run(project, run_id), workflow.stage_viewer(source), port=args.port,
                                      allow_hosts=args.allow_host or ())
    print(f"{run_id}: viewer http://127.0.0.1:{args.port}/ (mirroring its record from the host; Ctrl-C stops it)",
          file=sys.stderr)
    print(f"{run_id}: {workflow.describe_viewer(source)}", file=sys.stderr)
    os.execve(command["argv"][0], command["argv"], dict(os.environ, **command["env"]))


def cmd_logs(args) -> int:
    project = Project.here(args.project)
    record = find_run(project, args.run)
    touch_target(project, record.get("target"))
    root = project.state / "host" / args.run
    # the run's five services (edge, world, gateway, witness, lifecycle helper) log to the journal; the
    # controller's own log holds its verdict lines
    journal = f"journalctl --no-pager -o short-iso -u 'openswarm-{args.run}-*'"
    controller = f"/var/lib/openswarm/{args.run}/controller/evidence/controller-run.log"
    target = project.state / "targets" / str(record.get("target")) / "target.json"
    host_up = target.is_file() and read_json(target).get("state") == "up"
    if host_up and (root / "config.json").exists():
        run = open_host_run(project, args.run)
        if (root / "ssh_config").exists() or run.config.get("host") == "local":
            if args.follow:
                command = f"{journal} -n 50 -f"
                if run.config.get("host") == "local":
                    os.execvp("bash", ["bash", "-c", command])
                os.execvp("ssh", ["ssh", "-F", str(root / "ssh_config"), "-o", "BatchMode=yes", f"osw-{args.run}",
                                  command])
            out = run.remote("root").run(f"{journal} -n 200; echo '--- controller'; cat {controller} 2>/dev/null "
                                         "| tail -n 50", timeout=60)
            sys.stdout.write(out.text)
            print(f"\n{args.run}: {record.get('state')}" + (f": {record['message']}" if record.get("message") else ""))
            return 0
    for name in ("controller.log", "build.log"):
        path = root / name
        if path.is_file():
            sys.stdout.write(path.read_text(errors="replace")[-65536:])
            break
    else:
        print(f"(no log for {args.run} yet; its state is {record.get('state')})")
    if record.get("message"):
        print(f"\n{args.run}: {record['state']}: {record['message']}")
    return 0


def advance(project: Project, run_id: str, **fields) -> dict | None:
    """Write `fields` into the run record as it is on disk now, only while that record is not terminal; None (and
    nothing written) when another writer (a concurrent `stop`, `down`, the run itself) already ended it."""
    current = read_json(project.run_record(run_id))
    if current.get("state") in TERMINAL:
        say(f"{run_id}: already {current.get('state')} (recorded meanwhile); left as it is")
        return None
    current.update(fields)
    project.save_run(current)
    return current


def settle_recovery(run: Run) -> tuple[str | None, dict]:
    """`stop` for a run whose `run` process is gone before `execute` wrote a receipt (DEPLOY.md, "Recovery before
    execute ended"): `recover` takes the place of the stop. Returns the terminal state to record (None: not settled,
    the caller's ordinary stop runs) and the recovery summary. A clean `recover` already done out of band
    (`openswarm-host recover`) is read back, not repeated.

    Settled, with `close` (the controller key is revoked only once nothing of the run can still run):
    - a clean recovery: `recovered`;
    - `recovery-incomplete` whose ownership probe stopped the run's units under the start lock (verdict `stopped`, the
      stop exited 0): `failed`; what the readback still found is in the summary's `unresolved`;
    - `out-of-order` with no `prepare` or `register` receipt (the process died inside `setup`, so nothing was
      registered and no controller can start): `failed`.
    Settled without `close`: `not-owned`, `failed`. Another registration owns this run id's state on the host, so
    nothing there is this run's to stop or revoke; `stop_on_host` would signal that owner's controller.
    Not settled: `controller-alive`, and every recovery whose probe did not report the units stopped (an unreadable
    ownership readback, a transport failure or timeout, a raised step); the controller and services may still run."""
    path = run.root / "recovery" / "recovery.json"
    if run.ok("recover") and path.is_file():
        summary = {"refusal": None, "unresolved": read_json(path).get("unresolved"), "record": str(path),
                   "reused": True}
        say(f"{run.id}: recovered earlier ({path}); unresolved: {len(summary['unresolved'] or [])}")
    else:
        say(f"{run.id}: its `run` process is gone before execute; recovering (ownership check, stop, host cleanup "
            "readback) ...")
        summary = recover_on_host(run)
    code = summary["refusal"]
    seen = read_json(path) if path.is_file() and not summary.get("reused") else {}
    # the probe's own stop exited 0 (no unit loaded is a no-op, also 0); a missing exit is not a stop
    units_stopped = ((seen.get("ownership") or {}).get("verdict") == "stopped"
                     and (seen.get("service_stop") or {}).get("exit") == 0)
    # `out-of-order` settles only a run that never reached the run phase: no prepare or register receipt, ok or not
    never_registered = run.receipt("prepare") is None and run.receipt("register") is None
    if code is None and summary["unresolved"] == []:
        state = "recovered"
    elif (code == "out-of-order" and never_registered) or (code == "recovery-incomplete" and units_stopped):
        state = "failed"
    elif code == "not-owned":
        return "failed", summary
    else:
        return None, summary
    if not run.ok("close"):
        try:
            workflow.phase(run, "close")
        except Exception as error:  # noqa: BLE001 - the host may be unreachable; the recovery result stands
            summary["close"] = f"{type(error).__name__}: {str(error)[:200]}"
    return state, summary


def recovery_message(summary: dict) -> str:
    where = f"see {summary['record']}" if summary.get("record") else "no recovery record was written"
    if summary.get("unresolved"):
        first = summary["unresolved"][0]
        named = printable(f"{first.get('what')}: {first.get('why')}", 160)
        return f"recover left {len(summary['unresolved'])} unresolved, first {named}; {where}"
    return f"recover refused {summary.get('refusal')}; {where}"


def cmd_stop(args) -> int:
    project = Project.here(args.project)
    record = find_run(project, args.run)
    if record.get("state") in TERMINAL:
        print(f"{args.run} already {record['state']}; nothing to stop")
        return 0
    (project.state / "runs" / f"{args.run}.stop").write_text(str(time.time()))
    # One `stop` of a run at a time: a second one would find the first's recovery holding the controller's start
    # lock (`controller-alive`) and stop over it.
    lock = open(project.state / "runs" / f"{args.run}.stop.lock", "a")
    try:
        fcntl.flock(lock, fcntl.LOCK_EX | fcntl.LOCK_NB)
    except BlockingIOError:
        lock.close()
        raise Refusal("bad-input", f"another `openswarm stop {args.run}` is in progress; `openswarm ps` shows its "
                      "result when it ends")
    try:
        record = find_run(project, args.run)  # under the lock: a stop that just ended may have settled it
        if record.get("state") in TERMINAL:
            print(f"{args.run} already {record['state']} (by a `stop` or `down` that just ended); nothing to stop")
            return 0
        return stop_locked(project, record, args.run)
    finally:
        lock.close()


def stop_locked(project: Project, record: dict, run_id: str) -> int:
    touch_target(project, record.get("target"))
    if not (project.state / "host" / run_id / "config.json").exists():
        say(f"{run_id}: not on a host yet; its `run` process stops at its next step")
        if record.get("pid") and running(record):
            os.kill(record["pid"], signal.SIGTERM)
        return 0
    run = open_host_run(project, run_id)
    recovery = None
    if not running(record) and run.receipt("execute") is None and (run.root / "ssh_config").exists():
        state, recovery = settle_recovery(run)
        if state is not None:
            fields = {"state": state, "finished_at": time.time(), "recovery": recovery}
            if state == "failed":
                fields.update(refusal=recovery["refusal"] or "recovery-incomplete", message=recovery_message(recovery))
            if advance(project, run_id, **fields) is None:
                return 0
            closed = f"; close FAILED ({recovery['close']}): the controller key may still be on the host" \
                if recovery.get("close") else ""
            print(f"{run_id}: {state}; recover "
                  f"{recovery['refusal'] or ('clean' if state == 'recovered' else 'incomplete')}{closed}")
            return 0 if state == "recovered" else 1
        if recovery["refusal"] != "controller-alive":
            say(f"{run_id}: recovery did not settle the run ({recovery_message(recovery)}); stopping it as a live run")
    stopped = stop_on_host(run, "openswarm stop")
    if recovery is not None and recovery["refusal"] != "controller-alive":
        # the recovery could not say the units were stopped: report it, keep the run in flight for another `stop`
        if advance(project, run_id, recovery=recovery, stop=stopped, message=recovery_message(recovery)) is None:
            return 0
        print(f"{run_id}: NOT settled ({recovery_message(recovery)}); controller {stopped.get('controller')}; host "
              f"re-probed: {'clean' if stopped.get('clean') else 'NOT CLEAN'}; rerun `openswarm stop {run_id}`")
        return 1
    if advance(project, run_id, state="stopped", finished_at=time.time(), stop=stopped) is None:
        return 0
    print(f"{run_id}: stopped; controller {stopped.get('controller')}; host re-probed: "
          f"{'clean' if stopped.get('clean') else 'NOT CLEAN'}")
    return 0 if stopped.get("clean") else 1


def down_archives(project: Project, runs: list) -> list:
    """The archive clients `down` gates with, one per archive URL that holds an obligation (ARCHIVE_CONTRACT.md §5.4):
    the run-start policy each run's state record keeps (`archive: {state: on, url, gate, token_env}` in
    `runs/<run>.json`), plus the current spec's `[archive]` when it is enabled with its gate on. Editing or removing
    the spec's block never drops an earlier run's obligation. Without the token the service answers 401, which the
    gate treats as unreachable and falls back to the store, so a host is never destroyed unchecked because a shell
    lacks the variable."""
    block = {}
    if project.spec.is_file():
        try:
            block = workflow.parse_spec(project.spec.read_text()).get("archive") or {}
        except (OSError, ValueError, Refusal):
            block = {}
    if not isinstance(block, dict):
        block = {}
    spec_url = block.get("url") if block.get("enabled") and block.get("gate", True) is not False else None
    if spec_url is not None and (not isinstance(spec_url, str) or not spec_url.startswith(("https://", "http://"))):
        raise Refusal("bad-input", "[archive] enabled = true needs url = \"https://<archive>/v1\"; `down` cannot "
                                   "gate this host's runs without it")
    wanted: dict = {}  # url -> token_env, in first-seen order
    if spec_url:
        wanted[spec_url.rstrip("/")] = block.get("token_env", "OPENSWARM_ARCHIVE_TOKEN")
    for r in runs:
        a = r.get("archive") or {}
        if not isinstance(a, dict) or a.get("state") != "on" or a.get("gate") is False:
            continue
        url = a.get("url")
        if not isinstance(url, str) or not url.startswith(("https://", "http://")):
            if not spec_url:
                raise Refusal("bad-input", f"run {r.get('id')}: its record has archiving on but no archive url, and "
                                           "the spec has none; `down` cannot gate this host's runs")
            continue
        wanted.setdefault(url.rstrip("/"), a.get("token_env") or "OPENSWARM_ARCHIVE_TOKEN")
    clients = []
    for url, var in wanted.items():
        token = (os.environ.get(str(var)) or "").strip()
        if not token:
            say(f"archive  {var} is not set: the gate asks the blob store directly, not the service")
        clients.append(archive.Archive(url, token, gate=True, token_env=str(var)))
    return clients


def gated_runs(runs: list, client: archive.Archive, first: bool) -> list:
    """The runs `client` gates: those whose run-start record names its URL and kept the gate on. A record with
    archiving on but no URL is gated by the first client, the current spec's."""
    out = []
    for r in runs:
        a = r.get("archive") or {}
        if not isinstance(a, dict) or a.get("gate") is False:
            continue
        url = a.get("url")
        if (isinstance(url, str) and url.rstrip("/") == client.url) or (first and not isinstance(url, str)):
            out.append(r)
    return out


def scored_trial(export: Path) -> bool:
    """Whether a run's export carries a trial manifest, `benchmark.json`: at the export's root, or in the exported run
    tree at the record's root (a development run) or under public/ (a native run, PERF_DATA.md). Such a run is never
    discarded automatically; `--discard-unarchived` names it as a scored performance trial."""
    if (export / "benchmark.json").is_file():
        return True
    return any(next(export.glob(pattern), None) is not None
               for pattern in ("tree/var/lib/openswarm/*/benchmark.json", "tree/var/lib/openswarm/*/public/benchmark.json"))


def archive_gate(project: Project, clients: list, name: str, t: dict, args, entry: dict,
                 census: tuple[list, list]) -> bool:
    """ARCHIVE_CONTRACT.md §5.4 for one target: whether `down` may go on. Every client's service must say `ok` for
    the host key and hold every run it gates; a run record that cannot be read refuses, since its run may be one of
    them. Records the gate's answer in the target's `down` entry; with --discard-unarchived, prints and records every
    run discarded."""
    lease = t.get("lease") or archive.lease_of_host(t.get("host") or "local")
    runs, unreadable = census
    if unreadable:
        entry["archive_gate"] = {"ok": False, "source": "unreadable run records", "unreadable": unreadable}
        say(f"{name}: NOT destroyed: {len(unreadable)} run record(s) cannot be read, so the runs this host must "
            f"archive are unknown: {', '.join(unreadable)} under {project.state / 'runs'}. Repair or move them aside, "
            f"then rerun `openswarm down --on {name}`")
        return False
    g = {"ok": True, "expected": [], "secured": [], "missing": [], "source": "none expected", "checks": {}}
    sources = []
    for i, client in enumerate(clients):
        one = archive.gate(client, gated_runs(runs, client, i == 0), name, lease,
                           wait_s=getattr(args, "archive_wait", archive.GATE_WAIT_DEFAULT_S), say=say)
        g["ok"] = g["ok"] and one["ok"]
        for key in ("expected", "secured", "missing"):
            g[key] += [rid for rid in one[key] if rid not in g[key]]
        g["checks"].update(one["checks"])
        sources.append(one["source"] if len(clients) == 1 else f"{client.url}: {one['source']}")
    if sources:
        g["source"] = "; ".join(sources)
    entry["archive_gate"] = g
    if g["ok"]:
        if g["expected"]:
            say(f"archive  gate: {len(g['secured'])} of {len(g['expected'])} runs stored ({g['source']})")
        return True
    by_rid = {r.get("rid"): r for r in runs}
    if not getattr(args, "discard_unarchived", False):
        say(f"{name}: NOT destroyed: the archive service does not hold {len(g['missing'])} run(s) of this host: "
            f"{', '.join(g['missing']) or 'none named, but it answered not ok'} ({g['source']}). Wait and rerun "
            f"`openswarm down --on {name}`, or `openswarm down --on {name} --discard-unarchived` to destroy the host "
            "and lose them")
        return False
    discarded = []
    for rid in g["missing"]:
        r = by_rid.get(rid) or {}
        export = project.dir / "runs" / str(r.get("id") or "") / "export"
        bench = scored_trial(export)
        discarded.append({"rid": rid, "source_name": r.get("id"), "benchmark": bench})
        say(f"archive  DISCARDING unarchived run {rid} ({r.get('id')}){', a scored performance trial' if bench else ''}")
        if r:
            r.setdefault("archive", {})["discarded"] = {"at": time.time(), "by": "--discard-unarchived",
                                                        "benchmark": bench}
            project.save_run(r)
    entry["archive_discarded"] = {"runs": discarded, "by": "--discard-unarchived", "at": time.time()}
    return True


def down_gate(archiving: bool, entry: dict) -> str:
    """The plugin `down` request's `archive_gate` (target-plugins.md): what OpenSwarm's own archive gate decided for
    this host, so a plugin with a gate of its own need not run it again. `not-gated` when the project does not
    archive, `overridden` when `--discard-unarchived` discarded runs, else `passed` (the gate ran and passed; `down`
    reaches the plugin only then)."""
    if not archiving:
        return "not-gated"
    if (entry.get("archive_discarded") or {}).get("runs"):
        return "overridden"
    return "passed"


def cmd_down(args) -> int:
    project = Project.here(args.project)
    names = [args.on] if args.on else sorted(p.parent.name for p in (project.state / "targets").glob("*/target.json"))
    if args.on:
        names = [targets.parse_target(args.on)["name"]]
    failures = 0
    census = project.census()
    clients = down_archives(project, census[0])
    # an unreadable run record gates only a project that archives at all; otherwise `down` is as before
    archiving = bool(clients) or any(isinstance(r.get("archive"), dict) and r["archive"].get("state") in ("on", "opted-out")
                                     for r in census[0])
    for name in names:
        path = project.state / "targets" / name / "target.json"
        if not path.is_file():
            say(f"{name}: never used by this project")
            continue
        t = read_json(path)
        state = TargetState(project, t["target"])
        if t.get("state") == "pending":
            state.release_pending()
            say(f"{name}: released lease {t.get('lease')}, whose `up` never answered (the plugin's claim)")
            continue
        if t.get("state") != "up":
            say(f"{name}: already {t.get('state')}")
            continue
        for r in project.runs():
            if r.get("target") == name and running(r) and (project.state / "host" / r["id"] / "config.json").exists():
                say(f"{name}: stopping run {r['id']} first")
                stopped = stop_on_host(open_host_run(project, r["id"]), "openswarm down")
                r.update(state="stopped", finished_at=time.time(), stop=stopped)
                project.save_run(r)
        entry = {"at": time.time(), "lease": t.get("lease"), "host": t.get("host")}
        if archiving and not archive_gate(project, clients, name, t, args, entry, project.census()):
            t.setdefault("history", []).append(dict(entry, refused="archive gate"))
            state.data = t
            state.save()
            failures += 1
            continue
        if t["target"]["kind"] != "plugin":
            entry["note"] = "your host: OpenSwarm stopped its runs and leaves the machine running"
            t.update(state="released")
            t.setdefault("history", []).append(entry)
            state.data = t
            state.save()
            say(f"{name}: released ({t.get('host')} is yours and stays up)")
            continue
        claim = None
        registry = []  # §5.1: whether each archive's host row was retired (printed in the JSON line)
        try:
            claim = state.call("down", lease=t["lease"], archive_gate=down_gate(archiving, entry))
        except Refusal as refusal:
            entry["plugin_error"] = str(refusal)[:600]
        entry["plugin_claim"] = claim
        say(f"{name}: plugin says {'down' if claim and claim.get('verified') else 'NOT verified down'} "
            f"(recorded as the plugin's claim); re-probing {t['host']} ...")
        probe = targets.reprobe(t["host"], t.get("port", 22), t["host_key"])
        entry["reprobe"] = probe
        t.setdefault("history", []).append(entry)
        t["state"] = "down" if probe["gone"] and claim and claim.get("verified") else "suspect"
        state.data = t
        state.save()
        identity = Path(t.get("identity") or "")
        if t["state"] == "down" and state.dir.resolve() in identity.resolve().parents:  # only the lease's own key
            for path_ in (identity, Path(str(identity) + ".pub")):
                if path_.name and path_.exists():
                    path_.unlink()
            say(f"{name}: down. OpenSwarm's own re-probe: {probe['reason']}")
            for r in project.runs():  # a run whose process died still reads in flight; its host is gone now
                if r.get("target") == name and r.get("lease") in (None, t.get("lease")) and r.get("state") not in TERMINAL \
                        and not running(r):
                    # `lease` stays as recorded; `advance` leaves a record a `stop` settled meanwhile
                    if advance(project, r["id"], state="gone-with-host", finished_at=time.time(),
                               gone_with_host={"down_lease": t.get("lease"), "was": r.get("state")}) is not None:
                        say(f"{name}: run {r['id']} was {r.get('state')} with no live process; recorded "
                            "gone-with-host")
            for arch in clients:  # §5.1: retired after OpenSwarm's own readback, never on the plugin's claim alone
                status, outcome = retire_host(arch, name, t["lease"])  # no retry beyond the client's own
                if len(clients) == 1:
                    entry["archive_retired"] = status
                else:
                    entry.setdefault("archive_retired", {})[arch.url] = status
                registry.append(outcome)
                say(f"{name}: archive registry: {registry_line(outcome, name, t['lease'])}")
            if clients:
                state.save()
        else:
            failures += 1
            say(f"{name}: NOT confirmed down: plugin {'claims verified' if claim and claim.get('verified') else 'did not verify'}"
                f"; re-probe: {probe['reason']}. Check the provider console; rerun `openswarm down --on {name}`")
        result = {"target": name, "state": t["state"], "plugin_claim": claim, "reprobe": probe}
        if clients:  # absent: this project archives nothing; `skipped`: the host was not confirmed down
            result["archive_registry"] = registry or [{"url": a.url, "retired": False,
                                                       "skipped": "host not confirmed down"} for a in clients]
        print(json.dumps(result, default=str))
    return 1 if failures else 0


def archive_failure(error: Exception) -> str:
    """An archive client failure in words: "archiver answered ..." when the message carries an HTTP status (a 4xx
    on register, a 5xx after the retries), else "archiver unreachable: ..."."""
    text = str(error)[:200]
    return f"archiver answered: {text}" if re.search(r"\bHTTP \d{3}\b", text) else f"archiver unreachable: {text}"


def retire_host(arch, target: str, lease: str) -> tuple[object, dict]:
    """§5.1 at `down`: `PATCH .../hosts/{target}/{lease} {state: gone}`; on 404 (never registered, the background
    register failed) register, then retire again. Returns the record kept in the target's history and the
    `archive_registry` entry: `{url, retired, reason?, registered_at_down?}`."""
    out: dict = {"url": arch.url, "retired": False}
    try:
        status = arch.retire(target, lease)
    except archive.Unreachable as e:
        return f"failed: {str(e)[:200]}", dict(out, reason=archive_failure(e))
    if status == 200:
        return status, dict(out, retired=True)
    if status != 404:
        return status, dict(out, reason=f"archiver answered HTTP {status}")
    try:
        registered = arch.register(target, lease, controller=socket.gethostname())
    except archive.Unreachable as e:
        return ({"retire": 404, "register": f"failed: {str(e)[:200]}"},
                dict(out, reason=f"the row was never registered and registering it at down failed: {archive_failure(e)}"))
    out["registered_at_down"] = True
    try:
        again = arch.retire(target, lease)
        why = None if again == 200 else f"archiver answered HTTP {again}"
    except archive.Unreachable as e:
        again, why = f"failed: {str(e)[:200]}", archive_failure(e)
    record = {"retire": 404, "register": registered, "retire_again": again}
    if why is None:
        return record, dict(out, retired=True)
    return record, dict(out, reason=f"the row was never registered; registered at down, then the retire failed: {why}")


def registry_line(outcome: dict, target: str, lease: str) -> str:
    """The `down` line for one archive's retire. The archiver's tag sweep covers target `do` only, and only once it
    is deployed with its token; any other target's row stays `up` until retired by hand."""
    if outcome["retired"]:
        return ("host row retired (it was never registered: registered and retired at down)"
                if outcome.get("registered_at_down") else "host row retired")
    after = ("the archiver's tag sweep retires it where the sweep runs; otherwise retire it by hand"
             if target == "do" else "it stays up until retired by hand")
    return (f"host row not retired ({outcome['reason']}); {after}: PATCH {outcome['url']}/hosts/{target}/{lease} "
            '{"state": "gone"} with the controller token')


def parser(sub):
    r = sub.add_parser("deploy-run", help="openswarm run --on TARGET")
    r.add_argument("spec", nargs="?")
    r.add_argument("--on", required=True)
    r.add_argument("--plan", action="store_true")
    r.add_argument("--ttl")
    r.add_argument("--rekit", action="store_true")
    r.add_argument("--faults", help="a lifecycle fault plan (JSON) for development campaigns")
    r.add_argument("--id")
    r.add_argument("--home", help="a sweep arm's project: the host, kit pin and state come from this directory")
    r.add_argument("--result", help="write the run's outcome here as JSON (sweep --on reads it)")
    r.add_argument("--no-archive", action="store_true", help="opt this run out of the spec's [archive]")
    r.set_defaults(handler=cmd_run, raw=True)
    v = sub.add_parser("deploy-view", help="openswarm view [RUN]")
    v.add_argument("--project")
    v.add_argument("run", nargs="?")
    v.add_argument("--port", type=int, default=8788)
    v.add_argument("--allow-host", action="append", metavar="NAME[:PORT]")
    v.set_defaults(handler=cmd_view, raw=True)
    for verb, fn in (("ps", cmd_ps), ("logs", cmd_logs), ("stop", cmd_stop), ("down", cmd_down)):
        s = sub.add_parser(verb)
        s.add_argument("--project")
        if verb == "ps":
            s.add_argument("--json", action="store_true")
        if verb in ("logs", "stop"):
            s.add_argument("run")
        if verb == "logs":
            s.add_argument("-f", "--follow", action="store_true")
        if verb == "down":
            s.add_argument("--on")
            s.add_argument("--discard-unarchived", action="store_true",
                           help="destroy the host even when the archive gate reports runs not stored (recorded)")
            s.add_argument("--archive-wait", type=float, default=archive.GATE_WAIT_DEFAULT_S,
                           help="seconds to keep asking the gate while its missing list shrinks")
        s.set_defaults(handler=fn, raw=True)
