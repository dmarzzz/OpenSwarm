"""The ordered host workflow. Each step is resumable and writes one receipt.

    setup   1 preflight  2 connect  3 probe  4 admit  5 transfer
    run     6 prepare    7 register  8 egress  9 execute
    export  10 export   (or 10 recover, when execute never ended successfully)
    close   11 close

The deploy contract is a Linux/KVM x86_64 host reachable as root over SSH with a pinned host
key. Creating, paying for and destroying that host is outside OpenSwarm; see
src/examples/deploy/ for a template.
"""
from __future__ import annotations

import hashlib
import json
import math
import os
import re
import shlex
import shutil
import stat
import subprocess
import sys
import tarfile
import tempfile
import time
from pathlib import Path

from .core import Refusal, probe_line, read_json, run_step, sha256_file, write_atomic, write_new
from .remote import Result, Retrying, detached, host_key_pinned, split_host, write_ssh_config
from .setup_profile import ProfiledRemote, exported as setup_profile_export

SRC = Path(__file__).resolve().parents[2]
REPO = SRC.parent


# The paths whose object ids make the kit source id: src/host/worker/kit-source-paths says which and why. That one
# file is read at the commit in question by kit_source, by build.rs (the binary's own id) and by the deployment tooling'
# bake; KIT_SOURCE_PATHS is this tree's copy.
KIT_SOURCE_LIST = "src/host/worker/kit-source-paths"


def parse_kit_source_paths(text: str) -> tuple[str, ...]:
    return tuple(line.strip() for line in text.splitlines() if line.strip() and not line.lstrip().startswith("#"))


KIT_SOURCE_PATHS = parse_kit_source_paths((REPO / KIT_SOURCE_LIST).read_text())
# the list before the file existed (commits up to 2026-10-18), for a commit that has no list of its own
LEGACY_KIT_SOURCE_PATHS = (
    "src/rust/Cargo.toml", "src/rust/Cargo.lock", "src/rust/rust-toolchain.toml", "src/rust/.config", "src/rust/bin",
    "src/rust/crates", "src/rust/guest", "src/rust/nix", "src/rust/py", "src/rust/pyproject.toml", "src/rust/uv.lock",
    "src/host/worker", "src/native", "src/native-fixture/main.rs", "src/native-fixture/config.rs",
    "src/native-fixture/settings_check.rs")

# Per-VM memory the planner reserves above the guest's RAM for the VMM (Firecracker's own process, its page
# tables and buffers). 256 MiB was the fixture's figure; a resident Firecracker VMM is tens of MiB, and at 500
# guests the 256 MiB reserve alone (125 GiB) exceeded any one host (2026-10-15). Generous for one VMM, not
# for a cohort.
VMM_OVERHEAD_MIB = 64
# The agent VM's CPU quota, in microseconds of a 100 ms period. The planner admits it and the helper applies it
# as the VM's cgroup cap (a "planning share" below what the agent needs starved nanocodex at exec: 10 ms and
# 5 ms per 100 ms both left runs inert, 2026-10-15; 50 ms is proven). It is the registration profile's
# `agent_limits.cpu_quota`; `OPENSWARM_AGENT_CPU_US` overrides it for one run, to measure how little an agent
# needs (the exported Prometheus snapshot shows the host's real CPU use). The same figure sizes the host.
def agent_cpu_us(profile: dict) -> int:
    """Microseconds per 100 ms period one agent VM is admitted with: the profile's quota or the override."""
    override = os.environ.get("OPENSWARM_AGENT_CPU_US", "")
    if override:
        if not re.fullmatch(r"[0-9]{1,6}", override) or not 1 <= int(override) <= 100_000:
            raise Refusal("bad-input", "OPENSWARM_AGENT_CPU_US must be 1..=100000 (microseconds per 100 ms)")
        return int(override)
    return quota_us(profile["agent_limits"]["cpu_quota"])


def cpu_overcommit(policy: dict) -> int:
    """How many times the host's leftover CPU the agent VMs' caps may add up to: the admission policy's
    `policy.cpu_overcommit` (1 = none), or `OPENSWARM_CPU_OVERCOMMIT` for one run. Each agent VM keeps its full
    cap; the planner refuses above 1 on a production host. 100 agents capped at a quarter core used about 0.08
    core each (2026-10-15), which is why a development host may admit more caps than cores."""
    override = os.environ.get("OPENSWARM_CPU_OVERCOMMIT", "")
    if override:
        if not re.fullmatch(r"[0-9]{1,2}", override) or not 1 <= int(override) <= 16:
            raise Refusal("bad-input", "OPENSWARM_CPU_OVERCOMMIT must be 1..=16")
        return int(override)
    value = (policy.get("policy") or {}).get("cpu_overcommit", 1)
    if not isinstance(value, int) or not 1 <= value <= 16:
        raise Refusal("bad-input", "policy.cpu_overcommit must be an integer 1..=16")
    return value


def quota_us(text: str) -> int:
    """`"50000 100000"` (quota period) as the quota per 100 ms period."""
    quota, period = (int(x) for x in str(text).split())
    return max(1, round(quota * 100000 / period))


def read_profile() -> dict:
    """The registration profile of this tree (the kit's registration.toml is rendered from the same file at the
    same kit source)."""
    import tomllib
    return tomllib.loads((SRC / "native" / "registration.example.toml").read_text())


def kit_source(commit: str = "HEAD") -> str:
    """The identity of the kit one commit builds: sha256 over the git object ids of [`KIT_SOURCE_PATHS`] at that
    commit (`<path>=<id>` lines, `-` for a path absent there), the list as that commit has it. Two commits with
    the same kit source build the same kit up to the commit id the binaries embed and the host workflow the kit's
    `openswarm` carries but a run host never runs, so a prebuilt kit for the source serves either. An installed
    binary carries its own (`OPENSWARM_KIT_SOURCE`, computed the same way by build.rs); a checkout asks git."""
    import hashlib
    carried = os.environ.get("OPENSWARM_KIT_SOURCE", "")
    if commit == "HEAD" and re.fullmatch(r"[0-9a-f]{64}", carried):
        return carried
    if subprocess.run(["git", "-C", str(REPO), "rev-parse", "--verify", "-q", f"{commit}^{{commit}}"],
                      capture_output=True).returncode:
        raise Refusal("missing-prerequisite", f"cannot read commit {commit} in {REPO}: this openswarm carries no kit "
                      "source id and no checkout is here")
    listed = subprocess.run(["git", "-C", str(REPO), "show", f"{commit}:{KIT_SOURCE_LIST}"], capture_output=True,
                            text=True)
    paths = parse_kit_source_paths(listed.stdout) if listed.returncode == 0 else LEGACY_KIT_SOURCE_PATHS
    lines = []
    for path in paths:
        out = subprocess.run(["git", "-C", str(REPO), "rev-parse", "-q", "--verify", f"{commit}:{path}"],
                             capture_output=True, text=True)
        lines.append(f"{path}={out.stdout.strip() if out.returncode == 0 else '-'}\n")
    return hashlib.sha256("".join(lines).encode()).hexdigest()


def carried_source() -> tuple[str, Path] | None:
    """The commit and git bundle the `openswarm` binary carries (it sets these when it runs this tool), so an
    installed binary builds kits with no checkout. `None` when this tool runs from a checkout on its own."""
    commit, bundle = os.environ.get("OPENSWARM_SOURCE_COMMIT", ""), os.environ.get("OPENSWARM_SOURCE_BUNDLE", "")
    if re.fullmatch(r"[0-9a-f]{40}", commit) and bundle and Path(bundle).is_file():
        return commit, Path(bundle)
    return None
WORKER = SRC / "host" / "worker"
REMOTE_HOME = "/root/openswarm-host"
KIT_ROOT = "/opt/openswarm-kits"
REQUIRED_ARTIFACTS = ("openswarm", "kernel", "firecracker", "jailer", "guest-image", "world-image",
                      "ip", "witness", "lifecycle-helper")
MIB = 1 << 20
GIB = 1 << 30


# --------------------------------------------------------------------------- inputs


def parse_spec(text: str) -> dict:
    """The spec fields the workflow needs. tomllib when present (3.11+), else a small reader for the
    subset specs use: [tables], key = value, strings, numbers, booleans, arrays and inline tables
    (catalog world specs carry `params = {...}`), each value on one line."""
    try:
        import tomllib  # type: ignore
        return tomllib.loads(text)
    except ImportError:
        pass
    out = {}
    section = out
    for raw in text.splitlines():
        line = raw.strip()
        if not line or line.startswith("#"):
            continue
        if line.startswith("["):
            section = out
            for part in line.split("#", 1)[0].strip().strip("[]").split("."):
                section = section.setdefault(part.strip(), {})
            continue
        key, _, value = line.partition("=")
        parsed, end = _value(value, _skip(value, 0))
        rest = value[_skip(value, end):]
        if rest and not rest.startswith("#"):
            raise ValueError(f"unsupported TOML after the value: {raw!r}")
        section[key.strip().strip('"')] = parsed
    return out


def _skip(text, i):
    while i < len(text) and text[i] in " \t":
        i += 1
    return i


def _value(text, i):
    """One TOML value at text[i:]: (value, end index)."""
    c = text[i:i + 1]
    if c == '"':
        return json.JSONDecoder().raw_decode(text, i)
    if c in "[{":
        close, items, keyed = ("]", [], False) if c == "[" else ("}", {}, True)
        i = _skip(text, i + 1)
        while text[i:i + 1] != close:
            if keyed:
                k_end = text.index("=", i)
                key = text[i:k_end].strip().strip('"')
                v, i = _value(text, _skip(text, k_end + 1))
                items[key] = v
            else:
                v, i = _value(text, i)
                items.append(v)
            i = _skip(text, i)
            if text[i:i + 1] == ",":
                i = _skip(text, i + 1)
            elif text[i:i + 1] != close:
                raise ValueError(f"malformed TOML value: {text!r}")
        return items, i + 1
    end = i
    while end < len(text) and text[end] not in ",]} \t#":
        end += 1
    word = text[i:end]
    if word in ("true", "false"):
        return word == "true", end
    return _number(word), end


def _number(text):
    try:
        return int(text)
    except ValueError:
        return float(text)


def spec_summary(spec: dict) -> dict:
    """Project a Rust-resolved spec for the host UI; never supply spec defaults here."""
    try:
        agents, gateway, sandbox, world = (spec[k] for k in ("agents", "gateway", "sandbox", "world"))
        summary = {
            "name": spec["name"], "world": world["name"], "duration_s": world["duration_s"],
            "agents": agents["count"], "episodes": agents["episodes"],
            "episode_timeout_s": agents["episode_timeout_s"], "client": agents["client"],
            "sandbox": sandbox["kind"], "cpus": sandbox["cpus"],
            "memory_mib": sandbox["memory_mib"], "start_parallel": sandbox["start_parallel"],
            "gateway_mode": gateway["mode"], "upstream": gateway.get("upstream"),
            "models": gateway["models"], "max_output_tokens": gateway.get("max_output_tokens"),
        }
    except (KeyError, TypeError) as error:
        raise Refusal("invalid-resolved-plan", "resolver omitted a required effective spec field") from error
    if summary["sandbox"] != "firecracker":
        raise Refusal("bad-input", "host runs require sandbox.kind = \"firecracker\"; there is no fallback")
    if summary["agents"] < 1 or summary["episodes"] < 1 or summary["duration_s"] <= 0:
        raise Refusal("bad-input", "spec needs positive agents.count, agents.episodes, world.duration_s")
    if gateway.get("key_file") is not None:
        raise Refusal("secret-exposure", "native specs cannot carry gateway.key_file; pass "
                      "--provider-key-file so the key is sealed on the host only")
    if summary["gateway_mode"] != "mock" and (not isinstance(summary["upstream"], str) or not summary["upstream"]):
        raise Refusal("invalid-resolved-plan", "resolver omitted the effective gateway upstream")
    return summary


def find_resolver(resolver: str = None) -> str:
    from shutil import which
    selected = resolver or os.environ.get("OPENSWARM_RESOLVER") or which("openswarm")
    executable = which(selected) if selected else None
    if not executable:
        raise Refusal("missing-prerequisite", "a local Rust resolver is required; pass --resolver /path/to/openswarm "
                      "or set OPENSWARM_RESOLVER (the Linux kit binary cannot run on every client host)")
    return str(Path(executable).resolve())


WORLD_DRIVE = "world.drive"
MAX_WORLD_DRIVE = (64 << 10) + (512 << 10)


def build_world_drive(spec: Path, resolver: str, out: Path):
    """The run's world drive (src/docs/WORLD_DRIVES.md), built by the local Rust resolver
    (`openswarm world drive SPEC`): deterministic, no root, the world never imported. Returns its
    identity, or None for a built-in world (which takes no drive)."""
    executable = find_resolver(resolver)
    try:
        result = subprocess.run([executable, "world", "drive", str(spec), "--out", str(out)],
                                capture_output=True, timeout=30, check=False)
    except (OSError, subprocess.TimeoutExpired) as error:
        raise Refusal("resolver-failed", f"world drive could not complete: {type(error).__name__}") from error
    detail = (result.stderr or result.stdout).decode(errors="replace")[-2000:].strip()
    if result.returncode:
        if "takes no drive" in detail:
            return None
        raise Refusal("invalid-spec", f"the world drive was refused: {detail}")
    if not out.is_file():
        raise Refusal("resolver-failed", "the resolver reported a world drive but wrote none")
    return world_identity(out)


def spec_world_dir(spec: Path):
    """The custom world directory a spec names (`../world/task.py:Class` or a catalog family), or None
    for a built-in. Read as data with the fallback reader; the Rust resolver checks the same spec."""
    name = str(parse_spec(spec.read_text()).get("world", {}).get("name", ""))
    if "/" in name or name.endswith(".py") or ".py:" in name:
        return (spec.parent / name.split(":", 1)[0]).resolve().parent
    catalog = SRC / "worlds" / name / "world"
    return catalog if name and catalog.is_dir() else None


def build_world_drive_on_host(spec: Path, remote, kit_on_host: str, kit: dict, out: Path):
    """`--resolver host`: the kit's own `openswarm world drive` builds the drive on the host from the world
    directory's uploaded sources (flat `.py` files and `manifest.json`, never executed); the bytes come back
    and are identified here. A mod (a manifest naming a base) needs its drive built elsewhere (--world-drive)."""
    world = spec_world_dir(spec)
    if world is None:
        return None
    manifest = world / "manifest.json"
    if manifest.is_file() and '"base"' in manifest.read_text():
        raise Refusal("bad-input", "a mod's drive flattens its base: build it with `openswarm world drive` "
                      "where the checkout is and pass --world-drive")
    binary = f"{kit_on_host}/artifacts/openswarm"
    pin = kit["artifacts"]["openswarm"]["sha256"]
    seen = remote_ok(remote.run(f"sha256sum {binary}"), "kit binary hash")  # a failed SSH is remote-failed
    if seen.text.split()[:1] != [pin]:
        raise Refusal("kit-mismatch", "the host's kit binary differs from the kit's openswarm pin")
    work = f"{REMOTE_HOME}/drive"
    remote_ok(remote.run(f"rm -rf {work} && install -d -m 0700 {work}/world"), "world drive scratch")
    for f in sorted(world.iterdir()):
        if f.is_file() and not f.is_symlink() and (f.suffix == ".py" or f.name == "manifest.json"):
            push_file(remote, f, f"{work}/world/{f.name}")
    remote_ok(remote.run(f"{binary} world drive {work}/world --out {work}/{WORLD_DRIVE}"), "world drive")
    if out.exists():
        out.unlink()
    remote_ok(remote.fetch(f"{work}/{WORLD_DRIVE}", out), "world drive fetch")
    return world_identity(out)


def world_identity(drive: Path) -> dict:
    """The drive's own sha256, read here (never trusted from the builder's reply)."""
    data = drive.read_bytes()
    if not 0 < len(data) <= MAX_WORLD_DRIVE or not data.startswith(b"OSWDRV01"):
        raise Refusal("bad-input", f"{drive} is not an openswarm.world-drive.v1 of at most {MAX_WORLD_DRIVE} bytes")
    n = int.from_bytes(data[8:16], "little")
    doc = data[64 << 10:(64 << 10) + n]
    try:
        entry = json.loads(doc)["manifest"]["entry"]
    except (ValueError, KeyError, TypeError) as error:
        raise Refusal("bad-input", f"{drive}: no bundle document") from error
    return {"drive_sha256": hashlib.sha256(data).hexdigest(), "bundle_sha256": hashlib.sha256(doc).hexdigest(),
            "entry": entry, "bytes": len(data)}


def run_drive(run):
    """This run's frozen world drive (`<run>/world.drive`), rechecked against the config, or None."""
    world = run.config.get("world")
    if not world:
        return None
    path = run.root / WORLD_DRIVE
    if not path.is_file() or hashlib.sha256(path.read_bytes()).hexdigest() != world["drive_sha256"]:
        raise Refusal("world-mismatch", f"{path} is not the drive this run was created with")
    return path


def legacy_world_kit(kit: dict) -> bool:
    """A kit built for one world before per-run drives: it runs with its own binaries, no drive."""
    return bool(kit.get("world_manifest") or kit.get("registration_template", {}).get("world", {}).get("bundle"))


def resolve_spec(path: Path, resolver: str = None, world_manifest: dict = None,
                 kit_manifest: Path = None, kit_digest: str = None, world_drive: Path = None) -> tuple[dict, dict]:
    """Ask the installed Rust binary to validate data, before a run or remote state exists."""
    executable = find_resolver(resolver)
    before = sha256_file(path)
    binary_digest = sha256_file(Path(executable))
    with tempfile.TemporaryDirectory(prefix="openswarm-resolve-") as temporary:
        command = [executable, "plan", str(path), "--json", "--profile", "native"]
        # a legacy world-bound kit (its own manifest) is checked by its own planner on the host
        if kit_manifest is not None and world_manifest is None:
            command += ["--kit-manifest", str(kit_manifest), "--kit-digest", kit_digest]
        if world_drive is not None:
            command += ["--world-drive", str(world_drive)]
        elif world_manifest is not None:
            manifest_path = Path(temporary) / "manifest.json"
            manifest_path.write_text(json.dumps(world_manifest))
            command += ["--world-manifest", str(manifest_path)]
        try:
            result = subprocess.run(command, capture_output=True, timeout=30, check=False)
        except (OSError, subprocess.TimeoutExpired) as error:
            raise Refusal("resolver-failed", f"local Rust resolver could not complete: {type(error).__name__}") from error
    plan = validated_plan(result.returncode, result.stdout, result.stderr)
    if sha256_file(path) != before:
        raise Refusal("config-changed", "spec changed while the Rust resolver was reading it")
    if sha256_file(Path(executable)) != binary_digest:
        raise Refusal("config-changed", "resolver binary changed during validation")
    return plan, {"path": executable, "sha256": binary_digest}


def validated_plan(returncode: int, stdout: bytes, stderr: bytes) -> dict:
    """The resolver's answer, checked: a refusal names itself; a plan must be the native resolved-plan/1."""
    if returncode:
        detail = (stderr or stdout).decode(errors="replace")[-2000:].strip()
        raise Refusal("invalid-spec", f"Rust resolver refused the experiment: {detail}")
    if len(stdout) > 4 << 20:
        raise Refusal("invalid-resolved-plan", "resolver output exceeds 4 MiB")
    try:
        plan = json.loads(stdout)
    except (ValueError, UnicodeError) as error:
        raise Refusal("invalid-resolved-plan", "resolver did not return JSON") from error
    if (type(plan) is not dict or plan.get("schema") != "openswarm.resolved-plan/1"
            or plan.get("profile") != "native" or type(plan.get("required_vms")) is not int
            or type(plan.get("spec")) is not dict):
        raise Refusal("invalid-resolved-plan", "requires openswarm.resolved-plan/1 for the native profile")
    spec_summary(plan["spec"])
    return plan


def resolve_spec_on_host(path: Path, remote, kit_on_host: str, kit: dict, kit_digest: str,
                         world_manifest: dict = None, world_drive: Path = None) -> tuple[dict, dict]:
    """`--resolver host`, for a kit kept on its host: the kit's own `openswarm` resolves the spec there (a client
    such as a Mac has no binary for its platform). The binary is the kit's pinned artifact; the spec, the kit's
    manifest and any world manifest are uploaded to a scratch directory and the plan is checked as locally."""
    binary = f"{kit_on_host}/artifacts/openswarm"
    pin = kit["artifacts"]["openswarm"]["sha256"]
    seen = remote_ok(remote.run(f"sha256sum {binary}"), "kit binary hash")  # a failed SSH is remote-failed
    if seen.text.split()[:1] != [pin]:
        raise Refusal("kit-mismatch", "the host's kit binary differs from the kit's openswarm pin")
    work = f"{REMOTE_HOME}/resolve"
    before = sha256_file(path)
    push_file(remote, path, f"{work}/spec.toml")
    push_file(remote, Path(kit["_manifest_path"]), f"{work}/kit.json")
    command = f"{binary} plan {work}/spec.toml --json --profile native"
    if world_manifest is None:  # a legacy world-bound kit is checked by its own planner at admission
        command += f" --kit-manifest {work}/kit.json --kit-digest {kit_digest}"
    if world_drive is not None:
        push_file(remote, world_drive, f"{work}/{WORLD_DRIVE}")
        command += f" --world-drive {work}/{WORLD_DRIVE}"
    elif world_manifest is not None:
        remote_ok(remote.run(f"umask 077 && cat > {work}/manifest.json", stdin=json.dumps(world_manifest).encode()),
                  "world manifest upload")
        command += f" --world-manifest {work}/manifest.json"
    result = remote.run(command, timeout=60)
    plan = validated_plan(result.rc, result.out, result.err)
    if sha256_file(path) != before:
        raise Refusal("config-changed", "spec changed while the Rust resolver was reading it")
    return plan, {"host": True, "path": binary, "sha256": pin}


def check_kit_plan(plan: dict, kit: dict) -> None:
    """Reject incompatible declared kit capacity before transfer or provider-key staging."""
    spec = spec_summary(plan["spec"])
    try:
        profile = kit["registration_template"]
        guest, helper, limits = (profile[k] for k in ("guest", "helper", "limits"))
        if spec["cpus"] > guest["cpus"] or spec["memory_mib"] > guest["memory_mib"]:  # the profile is the ceiling
            raise Refusal("kit-mismatch", f"spec VM resources exceed the kit profile ({guest['cpus']} vCPU, "
                          f"{guest['memory_mib']} MiB per guest)")
        pids = plan["spec"].get("limits", {}).get("pids")
        if pids is not None and str(pids) != profile["agent_limits"]["pids"]:
            raise Refusal("kit-mismatch", "limits.pids differs from the kit's pinned agent limit")
        if plan["required_vms"] != spec["agents"] + 2:
            raise Refusal("invalid-resolved-plan", "native required_vms must include both world guests")
        if plan["required_vms"] > limits["max_vms"]:
            raise Refusal("kit-capacity", f"experiment needs {plan['required_vms']} VMs including live/replay worlds; "
                          f"kit permits {limits['max_vms']}; reduce agents or build a reviewed larger kit")
        if spec["start_parallel"] > helper["concurrent_starts"]:
            raise Refusal("kit-capacity", f"sandbox.start_parallel={spec['start_parallel']} exceeds kit "
                          f"helper.concurrent_starts={helper['concurrent_starts']}; set an explicit supported value")
        if profile.get("world", {}).get("bundle") and kit.get("world_manifest") is None:
            raise Refusal("kit-mismatch", "a world-bound kit without its typed manifest; rebuild the kit "
                          "(kits now carry no world: src/docs/WORLD_DRIVES.md)")
    except (KeyError, TypeError) as error:
        raise Refusal("kit-mismatch", "kit has no complete native resource profile; rebuild the kit") from error


def capacity_floor(spec: dict, kit: dict, policy: dict | None = None) -> dict:
    """A coarse pre-transfer floor. The typed admission plan is authoritative, not this.

    Uses the resolved workload, declared kit profile and reviewed kernel/service policy.
    VMM overhead and journal/cache charges remain the typed admission planner's responsibility.
    """
    agents, worlds = spec["agents"], 2
    if policy is None:
        policy = read_json(SRC / "native-fixture" / "policy.example.json")
    profile, kernel = kit["registration_template"], policy["kernel"]
    def cpu(quota):
        numerator, denominator = (int(n) for n in quota.split())
        return numerator / denominator
    cpus = math.ceil(agents * agent_cpu_us(profile) / 100000 / cpu_overcommit(policy)  # the planner's agent charge
                     + worlds * cpu(profile["world_limits"]["cpu_quota"])
                     + sum(c["cpu_quota_percent"] / 100 for c in profile["caps"].values())
                     + kernel["cpu"]["quota_us"] / kernel["cpu"]["period_us"])
    memory = ((agents * spec["memory_mib"] + worlds * profile["world"]["memory_mib"]
               + sum(c["memory_max_mib"] for c in profile["caps"].values())) * MIB + kernel["memory_bytes"])
    sizes = {name: obj["bytes"] for name, obj in kit["artifacts"].items()}
    kit_bytes = sum(sizes.values())
    # one sealed copy of each image beside the kit; every jail bind-mounts it read-only (no copy per guest)
    disk = kit_bytes + sizes["guest-image"] + sizes["world-image"] + kernel["disk_bytes"]
    return {"min_cpus": cpus, "min_memory_bytes": memory, "min_disk_bytes": disk, "kit_bytes": kit_bytes}


def check_key_file(path: str) -> dict:
    p = Path(path)
    if not p.is_file() or p.is_symlink():
        raise Refusal("missing-prerequisite", f"provider key file {path} is not a regular file")
    mode = p.stat().st_mode & 0o777
    if mode & 0o077:
        raise Refusal("secret-exposure", f"provider key file {path} is mode {mode:o}; chmod 600 it")
    if p.stat().st_size == 0 or p.stat().st_size > 4096:
        raise Refusal("bad-input", "provider key file must be 1..4096 bytes")
    return {"path": str(p), "mode": f"{mode:o}", "bytes": p.stat().st_size}  # never the contents


def verify_kit_local(kit_dir: Path, digest: str, manifest_only: bool = False) -> dict:
    """kit.json hashes to `digest` and names the required artifacts; unless `manifest_only` (a kit that stays on
    its host: `transfer` reads every artifact back there against these pins), every local artifact matches it."""
    manifest_path = kit_dir / "kit.json"
    if not manifest_path.is_file():
        raise Refusal("missing-prerequisite", f"{kit_dir} has no kit.json; pack a kit first "
                      "(src/docs/NATIVE_KITS.md)")
    if sha256_file(manifest_path) != digest:
        raise Refusal("kit-mismatch", "kit.json does not hash to the supplied --kit-digest")
    kit = read_json(manifest_path, 1 << 20)
    missing = [a for a in REQUIRED_ARTIFACTS if a not in kit.get("artifacts", {})]
    if missing:
        raise Refusal("kit-mismatch", f"kit lacks required artifacts: {', '.join(missing)}")
    for name, pin in ({} if manifest_only else kit["artifacts"]).items():
        path = kit_dir / "artifacts" / name
        if not path.is_file() or path.is_symlink():
            raise Refusal("kit-mismatch", f"artifact {name} is missing or not a regular file")
        if path.stat().st_size != pin["bytes"] or sha256_file(path) != pin["sha256"]:
            raise Refusal("kit-mismatch", f"artifact {name} differs from kit.json")
    return kit


# --------------------------------------------------------------------------- helpers


def remote_ok(result, what: str, code: str = "remote-failed"):
    if result.rc != 0:
        tail = result.err.decode(errors="replace").strip()[-400:]
        raise Refusal(code, f"{what} exited {result.rc}: {tail}")
    return result


def setup_profile_env(run):
    """Activate remote diagnostics only inside an explicitly profiled controller step."""
    return "OPENSWARM_SETUP_PROFILE=1 " if run._setup_profile is not None else ""


def push_file(remote, local: Path, path: str, mode: str = "0600", *, operation=None):
    directory = path.rsplit("/", 1)[0]
    cmd = f"umask 077 && mkdir -p {directory} && cat > {path} && chmod {mode} {path}"
    remote = ProfiledRemote.wrap(remote)
    return remote_ok(remote.run(cmd, stdin=Path(local).read_bytes(), operation=operation), f"upload {path}")


def last_json(text: str) -> dict:
    for line in reversed(text.strip().splitlines()):
        line = line.strip()
        if line.startswith("{"):
            return json.loads(line)
    raise Refusal("remote-failed", "expected a JSON line in the remote output")


def keygen(path: Path, comment: str):
    if not path.exists():
        subprocess.run(["ssh-keygen", "-q", "-t", "ed25519", "-N", "", "-C", comment, "-f", str(path)],
                       check=True, stdin=subprocess.DEVNULL)
    return Path(str(path) + ".pub").read_text().strip()


def kit_remote(run) -> str:
    return f"{KIT_ROOT}/{run.config['kit']['digest'][:16]}"


def work_remote(run) -> str:
    return f"{REMOTE_HOME}/{run.id}"


def roles(run) -> dict:
    kit = read_json(Path(run.config["kit"]["path"]) / "kit.json", 1 << 20)
    return kit["registration_template"]["roles"]


def summary(run) -> dict:
    spec = run.config["spec"]
    if "resolved_plan" in spec:
        return spec_summary(spec["resolved_plan"]["spec"])
    return spec["summary"]  # historical status/export remains readable; new launches require a plan


def launch_plan(run, kit=None) -> dict:
    spec = run.config["spec"]
    plan = spec.get("resolved_plan")
    if not plan or plan.get("schema") != "openswarm.resolved-plan/1" or plan.get("profile") != "native":
        raise Refusal("missing-resolved-plan", "this run predates resolved preflight; create a new run with --resolver")
    if sha256_file(Path(spec["path"])) != spec["sha256"]:
        raise Refusal("config-changed", "spec file changed after the run was created")
    if not run.config.get("simulated") and spec.get("resolver", {}).get("host"):
        if kit is None:
            kit = verify_kit_local(Path(run.config["kit"]["path"]), run.config["kit"]["digest"], manifest_only=True)
        kit["_manifest_path"] = str(Path(run.config["kit"]["path"]) / "kit.json")
        if not (run.root / "ssh_config").exists():
            write_ssh_config(run)
        current, _ = resolve_spec_on_host(Path(spec["path"]), run.remote("root"), run.config["kit"]["on_host"], kit,
                                          run.config["kit"]["digest"], kit.get("world_manifest"), run_drive(run))
        if current != plan:
            raise Refusal("config-changed", "saved plan differs from the Rust resolver; create a new run")
    elif not run.config.get("simulated"):
        resolver = spec.get("resolver", {})
        binary = Path(resolver.get("path", ""))
        if not binary.is_file() or sha256_file(binary) != resolver.get("sha256"):
            raise Refusal("config-changed", "the run's pinned Rust resolver changed; create a new run")
        if kit is None:
            kit = verify_kit_local(Path(run.config["kit"]["path"]), run.config["kit"]["digest"],
                                   manifest_only=bool(run.config["kit"].get("on_host")))
        current, _ = resolve_spec(Path(spec["path"]), str(binary), kit.get("world_manifest"),
                                  Path(run.config["kit"]["path"]) / "kit.json", run.config["kit"]["digest"],
                                  run_drive(run))
        if current != plan:
            raise Refusal("config-changed", "saved plan differs from the Rust resolver; create a new run")
    return plan


# --------------------------------------------------------------------------- steps


def preflight(run):
    c = run.config
    kit = verify_kit_local(Path(c["kit"]["path"]), c["kit"]["digest"], manifest_only=bool(c["kit"].get("on_host")))
    check_kit_plan(launch_plan(run, kit), kit)
    spec = summary(run)
    if sha256_file(Path(c["spec"]["path"])) != c["spec"]["sha256"]:
        raise Refusal("config-changed", "spec file changed after the run was created")
    key = None
    if spec["gateway_mode"] == "mock":
        if c.get("provider_key_file"):
            raise Refusal("bad-input", "mock runs must not carry a provider key")
    else:
        if not c.get("provider_key_file"):
            raise Refusal("missing-prerequisite", f"gateway mode {spec['gateway_mode']} needs "
                          "--provider-key-file")
        if not spec["models"]:
            raise Refusal("bad-input", "real-provider specs need an explicit model allowlist")
        key = check_key_file(c["provider_key_file"])
    if c["host"] == "local":  # already on the worker: no SSH; root runs the host side here
        import os
        if os.geteuid() != 0 or sys.platform != "linux":
            raise Refusal("missing-prerequisite", "--host local runs as root on the Linux/KVM worker itself")
        return {"host": "local",
                "kit": {"digest": c["kit"]["digest"], "revision": kit["declared_source_revision"],
                        "artifacts": len(kit["artifacts"])},
                "spec": spec, "provider_key": key, "floor": capacity_floor(spec, kit)}
    for tool in ("ssh", "ssh-keygen", "rsync"):
        if not _which(tool):
            raise Refusal("missing-prerequisite", f"{tool} is not installed")
    _, addr = split_host(c["host"])
    identity = Path(c["identity"])
    if not identity.is_file() or identity.stat().st_mode & 0o077:
        raise Refusal("secret-exposure" if identity.is_file() else "missing-prerequisite",
                      f"--identity {identity} must be an existing private key file with mode 0600")
    if not Path(c["known_hosts"]).is_file() or not host_key_pinned(Path(c["known_hosts"]), addr):
        raise Refusal("unpinned-host-key", f"{c['known_hosts']} has no entry for {addr}; pin the "
                      "host key from a trusted channel (cloud-init, console or provider API) first")
    policy = Path(c["policy"]["path"])
    if sha256_file(policy) != c["policy"]["sha256"]:
        raise Refusal("config-changed", "admission policy changed after the run was created")
    write_ssh_config(run)
    return {"host": c["host"],
            "kit": {"digest": c["kit"]["digest"], "revision": kit["declared_source_revision"],
                    "artifacts": len(kit["artifacts"])},
            "spec": spec, "provider_key": key, "floor": capacity_floor(spec, kit, read_json(policy))}


def _which(tool):
    from shutil import which
    return which(tool)


def connect(run, sleep=None, attempts: int = 40):
    import time
    sleep = sleep or getattr(run, "sleep", None) or time.sleep
    remote = run.remote("root")
    for attempt in range(1, attempts + 1):
        result = remote.run("true", timeout=30)
        if result.rc == 0:
            break
        if attempt == attempts:
            raise Refusal("host-unreachable", "SSH with the pinned host key never succeeded; "
                          "a host key mismatch also lands here")
        sleep(10)
    # A freshly created host may still be running cloud-init; a long-lived one has none.
    remote_ok(remote.run("if command -v cloud-init >/dev/null; then cloud-init status --wait "
                         ">/dev/null || true; fi", timeout=900), "cloud-init wait")
    uname = remote_ok(remote.run("uname -srm"), "uname").text.strip()
    return {"attempts": attempt, "uname": uname, "strict_host_key_checking": True}


def probe(run):
    remote = run.remote("root")
    home = REMOTE_HOME
    for local, name in ((WORKER / "host_check.py", "host_check.py"),
                        (WORKER / "cleanup_check.py", "cleanup_check.py"),
                        (SRC / "native-fixture" / "probe.py", "probe.py")):
        push_file(remote, local, f"{home}/{name}", "0500")
    floor = run.receipt("preflight")["data"]["floor"]
    check = remote.run(f"python3 -I {home}/host_check.py --min-cpus {floor['min_cpus']} "
                       f"--min-memory-bytes {floor['min_memory_bytes']} "
                       f"--min-disk-bytes {floor['min_disk_bytes']} --disk-path /opt")
    result = last_json(check.text) if check.text.strip() else {"ok": False, "failed": ["no output"]}
    write_atomic(run.root / "host-check.json", result)
    if check.rc != 0 or not result.get("ok"):
        raise Refusal("host-not-admitted", f"host checks failed: {', '.join(result.get('failed', []))}; "
                      "there is no weaker fallback")
    # The lifecycle helper places guests under /sys/fs/cgroup/firecracker; the planner needs the
    # observed parent, so it is created (with delegated controllers) before the probe reads it.
    remote_ok(remote.run("set -e; for c in cpu cpuset memory pids; do echo +$c > "
                         "/sys/fs/cgroup/cgroup.subtree_control; done; mkdir -p /sys/fs/cgroup/firecracker; "
                         f"install -d -m 0755 {KIT_ROOT}"), "guest parent cgroup")
    observed = remote_ok(remote.run(f"python3 -I {home}/probe.py --guest-parent /firecracker "
                                    f"--run-root {KIT_ROOT}"), "native probe")
    probe_json = json.loads(observed.text)
    (run.root / "admission").mkdir(mode=0o700, exist_ok=True)
    write_atomic(run.root / "admission" / "host-probe.json", probe_json)
    return {"host_check": {k: result[k] for k in ("kernel", "hostname", "failed")},
            "probe_observed_utc": probe_json["observed_utc"],
            "probe_sha256": sha256_file(run.root / "admission" / "host-probe.json")}


def guest_recipes(s: dict, profile: dict) -> dict:
    """What the planner admits per guest, and what the helper then applies: the spec's sandbox (vCPUs, memory)
    for agents, the agent quota ([`agent_cpu_us`]), the profile's world quota and memory, [`VMM_OVERHEAD_MIB`]
    per VM."""
    return {"agent": {"vcpus": int(s.get("cpus") or 1), "cpu_quota_us": agent_cpu_us(profile),
                      "guest_memory_mib": int(s["memory_mib"]), "vmm_overhead_mib": VMM_OVERHEAD_MIB},
            "world": {"guest_memory_mib": int(profile["world"]["memory_mib"]),
                      "cpu_quota_us": quota_us(profile["world_limits"]["cpu_quota"]), "vmm_overhead_mib": VMM_OVERHEAD_MIB}}


def plan_on_host(run, kit: dict, directory: Path) -> bytes:
    """The kit's own planner (`openswarm native kit plan`) on the run host, for exactly this spec's agent count:
    the kit's `openswarm` is uploaded, read back against its pin, and fed this run's probe, policy and artifacts.
    No toolchain anywhere; the plan's `observed_utc` still binds it to the probe."""
    remote = run.remote("root")
    pin = kit["artifacts"]["openswarm"]["sha256"]
    planner = f"{REMOTE_HOME}/planner"
    binary = f"{planner}/openswarm"
    on_host = run.config["kit"].get("on_host")
    if on_host:  # the kit never left its host: take the planner from there; the readback below still pins it
        remote_ok(remote.run(f"install -d -m 0700 {planner} && install -m 0500 {on_host}/artifacts/openswarm {binary}"),
                  "planner copy")
    else:
        push_file(remote, Path(run.config["kit"]["path"]) / "artifacts" / "openswarm", binary, "0500")
    seen = remote_ok(remote.run(f"sha256sum {binary}"), "planner readback").text.split()[0]
    if seen != pin:
        raise Refusal("kit-mismatch", "the uploaded planner differs from the kit's openswarm pin")
    for name in ("host-probe.json", "policy.json", "artifacts.json"):
        push_file(remote, directory / name, f"{planner}/{name}")
    push_file(remote, Path(run.config["kit"]["path"]) / "kit.json", f"{planner}/kit.json")
    push_file(remote, Path(run.config["spec"]["path"]), f"{planner}/spec.toml")
    drive = run_drive(run)
    drive_arg = ""
    if drive is not None:  # its manifest resolves the spec; its bytes are charged as the worlds' copy
        push_file(remote, drive, f"{planner}/{WORLD_DRIVE}")
        drive_arg = f" --world-drive {planner}/{WORLD_DRIVE}"
    out = remote.run(f"{binary} native kit plan --probe {planner}/host-probe.json --policy {planner}/policy.json "
                     f"--artifacts {planner}/artifacts.json --kit-manifest {planner}/kit.json "
                     f"--digest {run.config['kit']['digest']} --spec {planner}/spec.toml{drive_arg}", timeout=300)
    if out.rc != 0:
        raise Refusal("cohort-not-admitted", "the kit's planner failed: "
                      + (out.err or out.out).decode(errors="replace")[-400:])
    return (json.dumps(last_json(out.text), indent=1) + "\n").encode()


def admit(run):
    directory = run.root / "admission"
    probe_json = read_json(directory / "host-probe.json")
    policy = read_json(Path(run.config["policy"]["path"]))
    # Admission and native kit prepare must use the same externally pinned registration profile.
    kit = verify_kit_local(Path(run.config["kit"]["path"]), run.config["kit"]["digest"], manifest_only=True)
    rendered = json.loads(json.dumps(policy).replace("native3", run.id))  # cgroup paths per run
    rendered["guest_recipes"] = guest_recipes(summary(run), kit["registration_template"])
    rendered.setdefault("policy", {})["cpu_overcommit"] = cpu_overcommit(policy)
    write_atomic(directory / "policy.json", rendered)
    artifacts = {name: {"path": f"{kit_remote(run)}/artifacts/{name}", "bytes": pin["bytes"],
                        "sha256": pin["sha256"]} for name, pin in kit["artifacts"].items()}
    write_atomic(directory / "artifacts.json", artifacts)
    plans_path = directory / "plans.json"
    command = run.config.get("admission_command")
    if not plans_path.exists() and not command:
        write_new(plans_path, plan_on_host(run, kit, directory))
    if not plans_path.exists() and command:
        cmd = [part.format(probe=directory / "host-probe.json", policy=directory / "policy.json",
                           artifacts=directory / "artifacts.json", repo=REPO,
                           agents=summary(run)["agents"])
               for part in shlex.split(command)]
        out = subprocess.run(cmd, capture_output=True)
        if out.returncode:
            raise Refusal("cohort-not-admitted", "admission command failed: "
                          + out.stderr.decode(errors="replace")[-400:])
        write_new(plans_path, out.stdout)
    if not plans_path.exists():
        raise Refusal("admission-pending", f"no typed admission yet: compute plans from "
                      f"{directory}/host-probe.json, policy.json and artifacts.json with the "
                      f"openswarm_admission planner, save them as {plans_path}, then rerun `up`")
    plans = read_json(plans_path, 16 << 20)
    if plans.get("observed_utc") != probe_json["observed_utc"]:
        raise Refusal("stale-admission", "plans.json was not computed from this run's fresh probe")
    agents = summary(run)["agents"]
    chosen = [p for p in plans.get("plans", []) if p["manifest"]["agents"] == agents
              and p["manifest"]["live_world_guests"] == 1 and p["manifest"]["replay_world_guests"] == 1]
    if len(chosen) != 1:
        reasons = [u.get("reason") for u in plans.get("unavailable_plans", [])
                   if str(u.get("name", "")).startswith(f"{agents}-agents") or u.get("agents") == agents]
        raise Refusal("cohort-not-admitted", f"no admitted plan for {agents} agents with live and "
                      f"replay worlds; planner said: {reasons or 'cohort not enumerated'}")
    write_atomic(directory / "admission.json", chosen[0]["admission"])
    return {"plan": chosen[0]["name"], "admission_sha256": sha256_file(directory / "admission.json"),
            "bound_to_probe": probe_json["observed_utc"]}


def transfer(run):
    remote = ProfiledRemote.wrap(run.remote("root"))
    kit_dir, digest = Path(run.config["kit"]["path"]), run.config["kit"]["digest"]
    target = kit_remote(run)
    on_host = run.config["kit"].get("on_host")
    if on_host:  # built on this host (build-kit --keep-on-host): copy it in place; the readback below pins it
        remote_ok(remote.run(f"rm -rf {target} && mkdir -p {target} && cp -a {on_host}/. {target}/",
                             operation="transfer.copy"), "kit copy")
    else:
        remote_ok(remote.push_tree(kit_dir, target, operation="transfer.rsync"), "kit rsync")
    remote_ok(remote.run(f"chown -R root:root {target} && chmod 0755 {target} {target}/artifacts",
                         operation="transfer.ownership"),
              "kit ownership")
    bad = kit_readback(remote, target, read_json(kit_dir / "kit.json", 1 << 20), digest)
    if bad:
        raise Refusal("kit-mismatch", f"host copy differs from the pinned kit: {', '.join(bad)}")
    verified = last_json(remote_ok(remote.run(
        f"{setup_profile_env(run)}{target}/artifacts/openswarm native kit verify {target} --digest {digest}",
        operation="transfer.verify"), "kit verify").text)
    if not verified.get("verified"):
        raise Refusal("kit-mismatch", "openswarm native kit verify refused the host copy")
    return {"kit": target, "independent_sha256_readback": True, "kit_verify": verified}


def kit_readback(remote, directory: str, manifest: dict, digest: str) -> list[str]:
    """The files of the kit at `directory` on the host whose sha256 (read back with the host's `sha256sum`, not
    the kit's own binary) differs from `manifest`, a local copy that hashes to `digest`; empty when all match."""
    remote = ProfiledRemote.wrap(remote)
    hashed = remote_ok(remote.run(f"cd {directory} && sha256sum kit.json artifacts/*",
                                  operation="transfer.readback"), "kit readback").text
    observed = {}
    for line in hashed.strip().splitlines():
        value, name = line.split(None, 1)
        observed[name.strip()] = value
    expected = {"kit.json": digest, **{f"artifacts/{n}": p["sha256"] for n, p in manifest["artifacts"].items()}}
    return sorted(k for k in set(observed) | set(expected) if observed.get(k) != expected.get(k))


def foreign_sentinel(run) -> str:
    """The name of a fault campaign's foreign netns, cgroup and jail (no record names it)."""
    return f"osw-foreign-{run.id}"


def read_faults(path) -> dict | None:
    """A development fault plan (`kit prepare --faults`): small JSON with only the known keys."""
    if not path:
        return None
    raw = Path(path).read_bytes()
    if len(raw) > 64 * 1024:
        raise Refusal("bad-input", "--faults: the plan exceeds 64 KiB")
    plan = json.loads(raw)
    known = {"slow_start", "slow_start_ms", "stall_facts", "fail_stop"}
    if not isinstance(plan, dict) or not set(plan) <= known:
        raise Refusal("bad-input", f"--faults: a JSON object with only {sorted(known)}")
    return plan


def prepare(run):
    s = summary(run)
    remote = ProfiledRemote.wrap(run.remote("root"))
    work, kit = work_remote(run), kit_remote(run)
    push_file(remote, Path(run.config["spec"]["path"]), f"{work}/spec.toml", operation="prepare.spec")
    push_file(remote, run.root / "admission" / "admission.json", f"{work}/admission.json",
              operation="prepare.admission")
    key_arg = ""
    if s["gateway_mode"] != "mock":
        staged = f"{work}/provider.key"
        # Bytes go over stdin from the file; they never enter argv, env, logs or receipts.
        remote_ok(remote.run(f"umask 077 && mkdir -p {work} && cat > {staged} && chmod 0400 {staged}",
                             stdin_path=Path(run.config["provider_key_file"]),
                             operation="prepare.provider-key"), "provider key staging")
        key_arg = f" --provider-key-source {staged}"
    remote.run(f"test -e {work}/prepared && test ! -e {work}/prepared/prepared.json && "
               f"mv {work}/prepared {work}/prepared.incomplete-$(date +%s)",
               operation="prepare.incomplete")
    drive = run_drive(run)
    drive_arg = ""
    if drive is not None:
        push_file(remote, drive, f"{work}/{WORLD_DRIVE}", "0400", operation="prepare.world-drive")
        drive_arg = f" --world-drive {work}/{WORLD_DRIVE}"
    faults_arg = ""
    if run.config.get("faults"):
        # development lifecycle campaigns only; the helper refuses it outside a development admission
        staged = run.root / "faults.json"
        staged.write_text(json.dumps(run.config["faults"]))
        push_file(remote, staged, f"{work}/faults.json", "0444", operation="prepare.faults")
        faults_arg = f" --faults {work}/faults.json"
        # foreign resources no record names: the helper must leave them exactly as they are
        name = foreign_sentinel(run)
        remote_ok(remote.run(
            f"set -e; ip netns list | grep -qx {name} || ip netns add {name}; "
            f"mkdir -p /sys/fs/cgroup/firecracker/{name} /srv/osw/{run.id}/firecracker/{name}/root; "
            f"echo {name} > /srv/osw/{run.id}/firecracker/{name}/root/sentinel",
            operation="prepare.sentinels"), "foreign sentinels")
    exists = remote.run(f"test -e {work}/prepared/prepared.json", operation="prepare.exists")
    if exists.rc != 0:
        out = remote_ok(remote.run(
            f"{setup_profile_env(run)}{kit}/artifacts/openswarm native kit prepare {kit} --digest {run.config['kit']['digest']} "
            f"--spec {work}/spec.toml --admission {work}/admission.json --run-id {run.id} "
            f"--out {work}/prepared{key_arg}{drive_arg}{faults_arg}", operation="prepare.native"), "kit prepare")
        receipt = last_json(out.text)
    else:
        receipt = json.loads(remote_ok(remote.run(f"cat {work}/prepared/prepared.json",
                                                 operation="prepare.readback"), "prepared").text)
    if not receipt.get("prepared") or receipt.get("registered"):
        raise Refusal("prepare-refused", "kit prepare did not produce an unregistered preparation")
    check_world(run, receipt.get("world"), "prepared.json")
    return {"prepared": receipt, "provider_key_staged": bool(key_arg)}


def check_world(run, seen, where: str):
    """The world the host prepared or registered is the drive this controller built."""
    world = run.config.get("world")
    want = {k: world[k] for k in ("bundle_sha256", "drive_sha256", "entry")} if world else None
    got = {k: (seen or {}).get(k) for k in ("bundle_sha256", "drive_sha256", "entry")} if seen else None
    if want != got:
        raise Refusal("world-mismatch", f"{where} names world {got}, not this run's drive {want}")


def register(run):
    if run.receipt("register-prepared") is not None:
        raise Refusal("registration-failed", "prepared registration needs its external activation owner")
    return _register(run, prepare_only=False)


def register_prepared(run):
    """Seal a fresh registration without activating services or caching readiness.

    This internal seam is for an external deadline owner. Its distinct receipt
    never satisfies the ordinary workflow's `register` prerequisite. An existing
    descriptor refuses instead of adopting an unknown prior activation.
    """
    if run.receipt("register") is not None:
        raise Refusal("registration-failed", "ordinary registration cannot become prepare-only")
    return run_step(run, 7, "register-prepared", lambda run: _register(run, prepare_only=True),
                    "root registration files were sealed and the controller identity installed",
                    "service activation, readiness, controller execution or cleanup")


def _register(run, *, prepare_only):
    s = summary(run)
    remote = ProfiledRemote.wrap(run.remote("root"))
    work, kit, digest = work_remote(run), kit_remote(run), run.config["kit"]["digest"]
    for local, name, operation in (
            (SRC / "native" / "bootstrap.sh", "bootstrap.sh", "register.bootstrap-script"),
            (SRC / "native" / "test_nonroot_ssh.sh", "test_nonroot_ssh.sh", "register.ssh-test"),
            (SRC / "native" / "ssh" / "sshd-openswarm-controller.conf", "sshd.conf", "register.ssh-config")):
        push_file(remote, local, f"{REMOTE_HOME}/{name}", "0500", operation=operation)
    # Verify again immediately before registration (NATIVE_KITS.md: point-in-time check).
    last_json(remote_ok(remote.run(f"{setup_profile_env(run)}{kit}/artifacts/openswarm native kit verify {kit} --digest {digest}",
                                  operation="register.verify"),
                        "kit re-verify").text)
    descriptor = f"/etc/openswarm/deployments/{run.id}/deployment.json"
    if prepare_only:
        # A shell `test -e` cannot distinguish absence from traversal or I/O
        # errors. Walk directory descriptors without following symlinks; only
        # ENOENT on a component beneath an opened parent means a fresh path.
        # This is a point-in-time check; bootstrap still owns registration.
        probe = """import os, sys
parts = sys.argv[1].split('/')[1:]
flags = os.O_RDONLY | os.O_DIRECTORY | os.O_CLOEXEC | os.O_NOFOLLOW
fd = os.open('/', flags)
try:
    for part in parts[:-1]:
        try:
            child = os.open(part, flags, dir_fd=fd)
        except FileNotFoundError:
            sys.exit(3)
        os.close(fd)
        fd = child
    try:
        os.stat(parts[-1], dir_fd=fd, follow_symlinks=False)
    except FileNotFoundError:
        sys.exit(3)
finally:
    os.close(fd)
"""
        existence = remote.run(f"python3 -I -c {shlex.quote(probe)} {shlex.quote(descriptor)}",
                               operation="register.exists")
        if existence.rc not in (0, 3):
            raise Refusal("registration-failed", "prepare-only descriptor existence is unknown")
        exists = existence.rc == 0
    else:
        exists = remote.run(f"test -e {descriptor}", operation="register.exists").rc == 0
    if exists and prepare_only:
        raise Refusal("registration-failed", "prepare-only registration needs a fresh descriptor")
    if not exists:
        mode = " --prepare-only" if prepare_only else ""
        boot = remote.run(f"{setup_profile_env(run)}OPENSWARM={kit}/artifacts/openswarm sh {REMOTE_HOME}/bootstrap.sh "
                          f"{work}/prepared/registration.toml{mode}", timeout=900, operation="register.bootstrap")
        (run.root / "bootstrap.log").write_bytes(boot.out + boot.err)
        remote_ok(boot, "bootstrap.sh", "registration-failed")
    sealed = None
    if s["gateway_mode"] != "mock":
        remote_ok(remote.run(f"rm -f {work}/provider.key && test ! -e {work}/provider.key",
                             operation="register.key-remove"),
                  "remove staged provider key")
        sealed = remote_ok(remote.run(f"stat -c '%U:%G %a' /var/lib/openswarm/{run.id}/secrets/provider.key",
                                     operation="register.key-readback"),
                           "sealed key readback").text.strip()
    r = roles(run)
    controller, group = r["coordinator"]["user"], r["coordinator"]["group"]
    pub = keygen(run.keys / "controller_ed25519", f"controller@osw-{run.id}")
    authorized = f"restrict,pty {pub}\n".encode()
    # Keep every check in order in one SSH session. Only the descriptor hash reaches stdout;
    # earlier commands' output was ignored when they had separate transport calls.
    finalized = remote_ok(remote.run(
        "set -e; { install -d -m 0755 /etc/openswarm/ssh; "
        "cat > /etc/openswarm/ssh/controller.authorized_keys; "
        "chmod 0644 /etc/openswarm/ssh/controller.authorized_keys; "
        f"install -m 0644 {REMOTE_HOME}/sshd.conf /etc/ssh/sshd_config.d/openswarm-controller.conf; "
        f"usermod -s /bin/sh {controller}; sshd -t; systemctl reload ssh; "
        f"install -d -o {controller} -g {group} -m 0750 /var/lib/openswarm/{run.id}/controller; "
        f"install -d -o {controller} -g {group} -m 0750 /var/lib/openswarm/{run.id}/controller/evidence; "
        f"install -m 0555 {REMOTE_HOME}/test_nonroot_ssh.sh /var/lib/openswarm/{run.id}/controller/test_nonroot_ssh.sh; "
        f"}} > /dev/null; sha256sum {descriptor}",
        stdin=authorized, operation="register.controller-finalize"), "controller finalization")
    desc = finalized.text.split()[0]
    if run.config.get("world"):
        registered = remote_ok(remote.run(f"sha256sum /etc/openswarm/deployments/{run.id}/world/{WORLD_DRIVE}",
                                         operation="register.world-drive"),
                               "registered world drive").text.split()[0]
        check_world(run, dict(run.config["world"], drive_sha256=registered), "the registry")
    receipt = {"descriptor": descriptor, "descriptor_sha256": desc, "sealed_provider_key": sealed,
            "staged_key_removed": s["gateway_mode"] != "mock", "controller": controller,
            "controller_sudo": False}
    if prepare_only:
        receipt.update(registration_state="prepared", services_activated=False)
    return receipt


def egress(run):
    s = summary(run)
    if s["gateway_mode"] == "mock":
        return {"required": False, "reason": "mock gateway makes no provider calls"}
    # The Rust resolver supplies and validates the effective endpoint before run creation.
    # Preserve HTTPS and its allowed literal-loopback HTTP, including bracketed IPv6 hosts.
    upstream = s["upstream"].rstrip("/")
    endpoint = shlex.quote(f"{upstream}/v1/models")
    user = roles(run)["gateway"]["user"]
    # Unauthenticated: no key is sent. 401/403 proves the configured endpoint answers HTTP;
    # curl also verifies TLS for HTTPS. A loopback HTTP upstream makes no TLS claim.
    out = remote_ok(ProfiledRemote.wrap(run.remote("root")).run(
        f"sudo -u {user} curl --globoff -sS -o /dev/null -w '%{{http_code}}' --max-time 15 -- {endpoint}",
        operation="egress.provider"),
        "provider egress")
    code = out.text.strip()
    # An OpenAI-compatible proxy may list its models publicly (OpenRouter answers 200): any of these proves the
    # endpoint answers HTTP over verified TLS, which is all this step claims.
    allowed = ("200", "401", "403") if s["gateway_mode"] == "upstream" else ("401", "403")
    if code not in allowed:
        raise Refusal("egress-failed", f"{upstream} answered HTTP {code} without a key; expected {'/'.join(allowed)}")
    return {"required": True, "upstream": upstream, "unauthenticated_status": int(code), "as_user": user}


# Seconds one guest's START may take when the controller sizes its own wait: measured ~10 s cold on DigitalOcean
# (2026-10-15, serial), so 30 is generous. The guests start `start_parallel` at a time before the game opens.
START_BUDGET_S = 30


def run_budget_s(s: dict) -> int:
    """How long the controller may run: the guests' starts (a cohort of 300 serial cold starts took ~50 min, longer
    than the old `duration + 1800` wait for a 15-minute game), the game itself, and 30 minutes for the endgame."""
    starts = math.ceil((s["agents"] + 1) / max(1, int(s.get("start_parallel") or 1))) * START_BUDGET_S
    return int(s["duration_s"]) + starts + 1800


# What a leased run keeps after its controller's cut, before the TTL: kill the controller, stop the run's services,
# export and verify the evidence, then push the bundle and close with whatever time is left. Export took about
# 1 min for r1022-025934 (100 agents, archive off, DigitalOcean g-32vcpu-128gb, 2026-10-22). A target plugin
# destroys its host at the TTL with no archive gate, so this path is best effort inside one wall-clock deadline
# (`lease_left_s`): every remote call on it is bounded by the time left, evidence first.
EXPORT_RESERVE_S = 900
# The cut path's hard stop: its last remote call must end this long before the TTL (the plugin's clock, SSH).
LEASE_TAIL_S = 60
LEASE_CUT = "cut before the lease's TTL"  # in the `run-failed` message of a run cut at its lease
# On a leased host `execute` never runs the collector (it may take up to COLLECT_TIMEOUT_S and starve the export):
# it is `deferred`, and `run --on` runs it after the evidence export when at least this much is left before the
# lease's hard stop (deploy.collect_after_export), else records the skip.
COLLECT_MIN_S = 300
COLLECTOR_DEFERRED = "leased host: collector runs after the evidence export"
# Per serial guest start, and the controller's endgame after the game, as `run --on` counts them for a lease
# (deploy.lease_need) and `execute` before launching on one. Measured on g-32vcpu-128gb at main `10d5832`
# (r1022-025934, 2026-10-22): all 100 guests ready 79 s into execute; close, replay and seal 1 to 2 min. The fixed
# execute overhead and slower starts on older kits or smaller hosts are not in the start figure; the lease
# margin (deploy.LEASE_MARGIN_S) carries them.
LEASE_START_S = 2
LEASE_ENDGAME_S = 300


def lease_left_s(config: dict, now: float | None = None) -> float | None:
    """Seconds until the cut path's hard stop (LEASE_TAIL_S before the lease's TTL); None on a host without one."""
    expires = config.get("lease_expires_at")
    if not isinstance(expires, (int, float)):
        return None
    return expires - LEASE_TAIL_S - (time.time() if now is None else now)


def bounded(run, default: float) -> float:
    """A remote call's timeout: `default`, or on a leased host no later than the cut path's hard stop."""
    left = lease_left_s(run.config)
    return default if left is None else max(1.0, min(default, left))


def kill_controller(remote, run_id: str, timeout: float = 120) -> str:
    """End the detached controller's process group, then give it an exit code (143) if it has none, so a `run`
    polling for it returns at once, and its start lock is released. `ended`, `not-running`, or `exit N`."""
    rc = f"/var/lib/openswarm/{run_id}/controller/evidence/controller-run.rc"
    killed = remote.run(f"p=$(cat {rc}.started 2>/dev/null); if [ -n \"$p\" ] && kill -0 \"$p\" 2>/dev/null; then "
                        f"kill -TERM -- -\"$p\" 2>/dev/null || kill -TERM \"$p\"; sleep 3; "
                        f"kill -KILL -- -\"$p\" 2>/dev/null; s=ended; else s=not-running; fi; "
                        f"if [ -e {rc}.started ] && [ ! -e {rc} ]; then echo 143 > {rc}.tmp && mv {rc}.tmp {rc}; fi; "
                        f"echo $s", timeout=timeout)
    return killed.text.strip() or f"exit {killed.rc}"


def controller_deadline_s(config: dict, s: dict, now: float) -> tuple[float, bool]:
    """How long `execute` waits for the controller, and whether the lease cut it: `run_budget_s`, or less on a
    leased host, so the wait ends EXPORT_RESERVE_S before the lease's TTL (`lease_expires_at`, from `run --on`
    with a plugin). A run that overruns then fails typed with its evidence exported, instead of losing the host
    mid-run. Hosts without a lease (ssh://, local, a bare `openswarm-host`) keep `run_budget_s`."""
    budget = run_budget_s(s)
    expires = config.get("lease_expires_at")
    if not isinstance(expires, (int, float)):
        return budget, False
    cut = expires - now - EXPORT_RESERVE_S
    return (cut, True) if cut < budget else (budget, False)


def controller_claims(lock_sha256, kit_pin, kit_digest) -> dict:
    """What the controller's lock says a run is made from, for the native controller's provenance (#8 A5): only
    well-formed lowercase hex, and the lock's kit source and commit only when its pin names the kit this run uses.
    Recorded as claims, never checked."""
    def hexed(v, n):
        return v if isinstance(v, str) and re.fullmatch(f"[0-9a-f]{{{n}}}", v) else None
    pin = kit_pin if isinstance(kit_pin, dict) and kit_pin.get("digest") == kit_digest else {}
    claims = {"lock_sha256": hexed(lock_sha256, 64), "kit_digest": hexed(kit_digest, 64),
              "kit_source": hexed(pin.get("source"), 64), "kit_commit": hexed(pin.get("commit"), 40)}
    return {k: v for k, v in claims.items() if v}


CLAIM_HEX = {"lock_sha256": 64, "kit_digest": 64, "kit_source": 64, "kit_commit": 40}
RID = re.compile(r"[A-Za-z0-9][A-Za-z0-9._-]{0,127}")


def deployment_config(rid, claims) -> bytes:
    """`/etc/openswarm/deployments/<run>/config.json`, which the native controller reads beside its descriptor: the
    run's rid and the operator's lock and kit claims (#8 A5), each value checked again here. A file, not flags: a
    baked kit's older controller rejects a flag it does not know and would fail every run, while it ignores a key."""
    out = {}
    if rid and RID.fullmatch(str(rid)):
        out["rid"] = str(rid)
    kept = {k: v for k, v in (claims or {}).items()
            if k in CLAIM_HEX and isinstance(v, str) and re.fullmatch(f"[0-9a-f]{{{CLAIM_HEX[k]}}}", v)}
    if kept:
        out["claims"] = kept
    return (json.dumps(out, sort_keys=True) + "\n").encode()


def execute(run):
    s = summary(run)
    controller = ProfiledRemote.wrap(run.remote("controller"))
    evidence = f"/var/lib/openswarm/{run.id}/controller/evidence"
    check = controller.run(f"EVIDENCE={evidence} sh /var/lib/openswarm/{run.id}/controller/test_nonroot_ssh.sh "
                           f"{run.id}", operation="execute.nonroot-check")
    (run.root / "nonroot-ssh.log").write_bytes(check.out + check.err)
    remote_ok(check, "nonroot SSH checks", "controller-not-isolated")
    deployment = f"/etc/openswarm/deployments/{run.id}"
    # The controller runs detached on the host (`remote.detached`): a dropped controller connection does not end
    # the run, and a rerun of this step polls the same run instead of starting a second one on the registration.
    pause = getattr(run, "sleep", None) or time.sleep
    # the run's rid (minted by `openswarm run --on` at the plan, `setup --rid`): the controller writes it into
    # the run's `public/plan.json` and `public/seal.json` (LIVE_API N2) so the collector names the run as we do
    rid = run.config.get("rid")
    rid_arg = f" --rid {rid}" if rid and RID.fullmatch(str(rid)) else ""
    # the operator's opt-out (`openswarm run --on ... --no-archive`): the plan's archive block says disabled
    if run.config.get("no_archive"):
        rid_arg += " --no-archive"
    # the rid and the controller's lock and kit pins, recorded in public/seal.json's provenance as its claims
    # (#8 A5), go into the deployment's config.json beside the descriptor, readable by the controller. Best
    # effort: without it the seal's provenance has no claims (absent, never guessed) and the run is unchanged
    written = ProfiledRemote.wrap(run.remote("root")).run(f"umask 022 && cat > {deployment}/config.json",
                                     stdin=deployment_config(rid, run.config.get("claims")), timeout=60,
                                     operation="execute.config-write")
    if written.rc != 0:
        (run.root / "deployment-config.log").write_bytes(written.out + written.err)
    deadline, cut = controller_deadline_s(run.config, s, run.clock())
    expires = run.config.get("lease_expires_at")
    wall_cut = expires - EXPORT_RESERVE_S if isinstance(expires, (int, float)) else None

    def fits() -> None:
        """Only before a launch (a resumed execute polls a running controller with the cut instead): the starts,
        the game and the endgame must end before the lease's cut, or the controller is not launched."""
        if not cut:
            return
        starts = math.ceil((s["agents"] + 1) / max(1, int(s.get("start_parallel") or 1)))
        needed = starts * LEASE_START_S + float(s["duration_s"]) + LEASE_ENDGAME_S
        if deadline < needed:
            raise Refusal("lease-short", f"the lease's cut is in {int(max(0, deadline) // 60)} min and the starts, "
                          f"the {s['duration_s']:g} s game and the endgame need {math.ceil(needed / 60)}; the "
                          "controller was not launched, so no game ran and no model call was made (the services "
                          "`register` started are stopped by the export).\n  fix: openswarm down, then rerun on a "
                          "fresh lease")
    result = detached(Retrying(controller, pause, until=wall_cut),
                      f"{kit_remote(run)}/artifacts/openswarm run --deployment {deployment}/deployment.json "
                      f"{deployment}/spec.toml --evidence {evidence}{rid_arg}",
                      f"{evidence}/controller-run.rc", f"{evidence}/controller-run.log", pause,
                      max(1.0, deadline), restart_if_dead=False, poll_s=15, profile_start=True, lock=True,
                      wall_deadline=wall_cut, before_launch=fits)
    (run.root / "controller.log").write_bytes(result.out + result.err)
    # 124 is the lease's cut only when the cut has passed (one poll of slack): a launch whose SSH call timed out, or a
    # controller that itself exited 124, keeps its own message below and still fails closed
    if result.rc == 124 and wall_cut is not None and run.clock() >= wall_cut - 15:
        # the lease's cut, not the run's: end the controller's process group first (its start lock is released and
        # nothing it writes changes under the export's tar), then the run's services, so nothing spends after it.
        # No collector here: the evidence export comes first, and the push gets only the time left (run --on)
        root = run.remote("root")
        killed = kill_controller(root, run.id, timeout=bounded(run, 120))
        stopped = root.run(f"systemctl stop {run_units(run.id)}", timeout=bounded(run, 300))
        raise Refusal("run-failed", f"controller: {result.err.decode(errors='replace')}; {LEASE_CUT} "
                      f"({EXPORT_RESERVE_S // 60} min before it; controller {killed}, services stop exit "
                      f"{stopped.rc}); the evidence is exported first, the bundle collected and pushed only with the "
                      "time left", collect_after_export=True)
    if result.rc in (124, 125):
        raise Refusal("run-failed", f"controller: {result.err.decode(errors='replace')}")
    found = controller.run(f"ls -1 {evidence}/{run.id}/*/controller.json | tail -1")
    path = found.text.strip()
    # The controller has exited from here on, completed or not. With archiving on, the collector (`--final`) builds
    # `live/` and the bundle, labelled partial for a failed or unsealed run (#8 A13), before any refusal below, so the
    # push after the export finds it; it never changes the run's outcome. With archiving off a failed run is refused
    # exactly as before.
    if found.rc != 0 or not path:
        why = f"controller exited {result.rc} without controller.json"
        later = False
        if archives(run):
            collected = collect_now(run)
            later = collected["state"] == "deferred"
            why += f" (collector {collected['state']})"
        raise Refusal("evidence-missing", why, collect_after_export=later)
    outcome = json.loads(remote_ok(controller.run(f"cat {path}"), "controller.json").text)
    if outcome.get("outcome") != "completed":
        why = (f"controller outcome {outcome.get('outcome')}: "
               f"{outcome.get('refusal') or outcome.get('drive', {}).get('failure')}")
        probes = probe_line((outcome.get("probes") or {}).get("line"))
        if probes:
            why += f"; {probes}"
        later = False
        if archives(run):
            collected = collect_now(run)
            later = collected["state"] == "deferred"
            why += f" (collector {collected['state']})"
        raise Refusal("run-failed", why, collect_after_export=later)
    collected = collect_now(run)
    return {"controller_exit": result.rc, "controller_json": path, "outcome": "completed", "collector": collected}


def collect_now(run) -> dict:
    """`collect` at the end of `execute` on a host without a lease, as before. On a leased host it is `deferred`:
    the evidence export goes first, and `run --on` runs the collector after it with the time left."""
    if lease_left_s(run.config) is not None:
        return {"unit": f"openswarm-{run.id}-collector.service", "state": "deferred", "why": COLLECTOR_DEFERRED}
    return collect(run)


COLLECT_TIMEOUT_S = 1800
# The host metrics snapshot is skipped when less than this is left before a lease's cut-path hard stop.
METRICS_MIN_S = 300


def archives(run) -> bool:
    """Whether this run's bundle is written: the spec frozen into the run's config at setup (its resolved plan) has
    `[archive]` enabled and the run did not opt out (`--no-archive`). Never the project's spec file, which an edit
    during the run could change; a config without it counts as off."""
    if run.config.get("no_archive"):
        return False
    try:
        block = run.config["spec"]["resolved_plan"]["spec"].get("archive")
    except (KeyError, TypeError, AttributeError):
        return False
    return isinstance(block, dict) and block.get("enabled") is True


def run_units(run_id: str) -> str:
    """A shell fragment naming the run's loaded service units, all seven roles: the five run services, the
    provider and the collector (LIVE_API N5); a unit a registration did not render is skipped, so `systemctl
    stop` never fails on a kit from before the live roles."""
    roles = ("edge", "world", "gateway", "witness", "helper", "provider", "collector")
    return "$(for u in " + " ".join(f"openswarm-{run_id}-{r}.service" for r in roles) + \
        "; do systemctl cat $u >/dev/null 2>&1 && printf '%s ' $u; done)"


def collect(run) -> dict:
    """After the controller exited, completed or not: the registered collector unit (uid 2007, LIVE_API N5) builds
    `live/` from the run's `public/` projections in one pass (`openswarm collector --final`, a oneshot: `systemctl
    start` returns when it has finished; a run without a seal is packed partial, #8 A13). The verdict is explicit, never silent: `absent` (a registration without the unit, a kit
    from before it), `finished`, `failed` (the unit's `Result`), or `timed_out` (still running after
    COLLECT_TIMEOUT_S; the host's cleanup check then reports the collector as pending and the host as not idle
    until it is stopped). A failed or timed-out collector never fails the run: the export carries whatever it
    wrote, and the controller's outcome stands."""
    remote = run.remote("root")
    unit = f"openswarm-{run.id}-collector.service"
    present = remote.run(f"systemctl cat {unit} >/dev/null 2>&1 && echo yes || echo no", timeout=60)
    if present.text.strip() != "yes":
        return {"unit": unit, "state": "absent"}
    started = time.time()
    try:
        r = remote.run(f"systemctl start {unit}; echo rc=$?; systemctl show {unit} -p Result --value",
                       timeout=bounded(run, COLLECT_TIMEOUT_S))
    except Exception as error:  # a stuck collector: the remote call timed out; the unit may still run
        return {"unit": unit, "state": "timed_out", "seconds": round(time.time() - started, 1),
                "error": f"{type(error).__name__}: {str(error)[:200]}"}
    lines = r.text.strip().splitlines()
    result = lines[-1].strip() if lines and not lines[-1].startswith("rc=") else None
    ok = r.rc == 0 and "rc=0" in r.text and result in ("success", None, "")
    return {"unit": unit, "state": "finished" if ok else "failed", "result": result,
            "seconds": round(time.time() - started, 1), "output": r.text.strip()[-400:]}


# The lifecycle receipts are exported once, from `evidence/receipts`. The helper's own state directory
# (`helper/`, its recoverable copy) holds the same `event-*.json` bytes plus `helper.lock`; the export checks
# that on the host (HELPER_CHECK) and carries `helper/` only when it differs, so a divergence is never lost.
EXPORT_PATHS = ("var/lib/openswarm/{r}/controller/evidence", "var/lib/openswarm/{r}/evidence/receipts",
                "var/lib/openswarm/{r}/evidence/timings",
                "var/lib/openswarm/{r}/witness",
                "var/lib/openswarm/{r}/gateway", "var/lib/openswarm/{r}/edge/access.jsonl",
                # the approved projections (LIVE_API N1 to N4, the world's stats.jsonl among them) and what
                # the collector built from them
                "var/lib/openswarm/{r}/public", "var/lib/openswarm/{r}/live",
                "etc/openswarm/deployments/{r}/deployment.json", "etc/openswarm/deployments/{r}/helper.json",
                "etc/openswarm/deployments/{r}/spec.toml")
# Taken when present and never counted missing: a kit from before N3 writes the world's stats beside its
# config (`world/stats.jsonl`) instead of under `public/world/`. The bounded startup profile is opt-in;
# carry that file without exporting the world's private config or logs. The edge's connection log
# (`edge/connections.jsonl`) is absent from a kit built before the edge wrote it.
OPTIONAL_EXPORT_PATHS = ("var/lib/openswarm/{r}/world/stats.jsonl",
                         "var/lib/openswarm/{r}/world/startup-profile.json",
                         "var/lib/openswarm/{r}/edge/connections.jsonl")
# Where the world's stats can be, newest layout first, relative to the run's state directory.
WORLD_STATS = ("public/world/stats.jsonl", "world/stats.jsonl")


def helper_check(run_id: str) -> str:
    """A POSIX shell fragment, run from `/`, that sets `helper` to `same` when every file of the helper's state
    directory but `helper.lock` is byte for byte the receipt of the same name and no receipt is missing from it,
    `absent` when there is no such directory, and `differs` otherwise (an empty directory, a stray or staged
    file, a missing receipts directory)."""
    h, e = f"var/lib/openswarm/{run_id}/helper", f"var/lib/openswarm/{run_id}/evidence/receipts"
    return (f"h={h}; e={e}; helper=absent; if [ -d \"$h\" ]; then helper=same; n=0; "
            f"for f in \"$h\"/* \"$h\"/.[!.]* \"$h\"/..?*; do if [ -e \"$f\" ] || [ -L \"$f\" ]; then "
            f"b=${{f##*/}}; if [ \"$b\" != helper.lock ]; then n=$((n+1)); "
            f"if [ -L \"$f\" ] || [ ! -f \"$f\" ] || ! cmp -s \"$f\" \"$e/$b\"; then helper=differs; fi; fi; fi; done; "
            f"for f in \"$e\"/* \"$e\"/.[!.]* \"$e\"/..?*; do if [ -e \"$f\" ] && [ ! -e \"$h/${{f##*/}}\" ]; then "
            f"helper=differs; fi; done; if [ \"$n\" -eq 0 ] || [ ! -d \"$e\" ]; then helper=differs; fi; fi")


def rotate(path: Path) -> str | None:
    """Keep an earlier archive or record instead of deleting it: `name.tar.gz` moves to the first free
    `name.N.tar.gz` (`name.json` to `name.N.json`), N from 1, so `.1` is always the earliest. The move is a hard
    link that fails on an existing name (then the next N is tried) followed by an unlink, so no copy is ever
    overwritten. A later fetch that fails leaves every earlier copy in place. Returns the kept name, or None."""
    if not path.exists():
        return None
    suffix = ".tar.gz" if path.name.endswith(".tar.gz") else path.suffix
    stem = path.name[:-len(suffix)]
    n = 1
    while True:
        kept = path.parent / f"{stem}.{n}{suffix}"
        try:
            os.link(path, kept)
        except FileExistsError:
            n += 1
            continue
        os.unlink(path)
        return kept.name


def salvage(run, out: Path = None, budget=None) -> dict:
    """Best effort, after a failed `run`: the evidence `export` would take, plus the gateway journal and the
    controller's own log, copied to `salvage/` before the host is destroyed. No verification and no receipt: it
    proves nothing and exists so a failure can be root-caused. An earlier local archive is kept as
    `salvage.N.tar.gz` (`rotate`), never deleted. `budget(cap)`, when given, bounds each remote call by what is
    left of a caller's deadline and returns None once it has passed (`recover`)."""
    budget = budget or (lambda cap: cap)
    remote = run.remote("root")
    work = work_remote(run)
    # the helper's state too: a failure is where it may differ from the receipts
    paths = " ".join(p.format(r=run.id) for p in EXPORT_PATHS + OPTIONAL_EXPORT_PATHS
                     + ("var/lib/openswarm/{r}/helper",))
    archive_remote = f"{work}/salvage.tar.gz"
    out = out or run.root / "salvage"
    out.mkdir(mode=0o700, exist_ok=True)
    local = out / "salvage.tar.gz"
    kept = rotate(local)
    result = {"run_id": run.id, "salvaged": False, "archive": None, "kept_earlier": kept,
              "note": "unverified evidence of a failed run, for root cause only"}
    # the services' journals too: a failed START's reason is on the lifecycle helper's stderr, nowhere else
    for command, cap in ((f"journalctl --no-pager -o short-iso -u 'openswarm-{run.id}-*' > {work}/journal.txt 2>&1",
                          300),
                         (f"cd / && present='{work.lstrip('/')}/journal.txt'; for p in {paths} "
                          f"var/lib/openswarm/{run.id}/edge; do [ -e \"$p\" ] && present=\"$present $p\"; done; "
                          f"tar -czf {archive_remote} $present 2>/dev/null; ls -l {archive_remote}", 600)):
        timeout = budget(cap)
        if timeout is None:
            return dict(result, error="deadline passed")
        done = remote.run(command, timeout=timeout)
    if done.rc != 0:
        return dict(result, error=f"packing exited {done.rc}")
    timeout = budget(3600)
    if timeout is None:
        return dict(result, error="deadline passed")
    fetched = remote.fetch(archive_remote, local, timeout=timeout)
    if fetched.rc != 0:
        if local.exists():
            local.unlink()  # a partial copy of this attempt; the earlier archives are untouched
        return dict(result, error=f"fetch exited {fetched.rc}")
    return dict(result, salvaged=True, archive=str(local))


def safe_extract(archive: Path, target: Path):
    """Regular files and directories only, all under `target` (no links, devices or escapes)."""
    with tarfile.open(archive, "r:gz") as tar:
        members = tar.getmembers()
        for m in members:
            parts = Path(m.name).parts
            if m.name.startswith("/") or ".." in parts or not (m.isfile() or m.isdir()):
                raise Refusal("evidence-rejected", f"unsafe archive member {m.name}")
        target.mkdir(parents=True, exist_ok=False, mode=0o700)
        for m in members:
            m.mode = 0o700 if m.isdir() else 0o600
            tar.extract(m, target)


def export(run):
    s = summary(run)
    remote = run.remote("root")
    work = work_remote(run)
    execution = run.receipt("execute") or {}
    # Execution has ended, successfully or not. Stop its registered services and independently
    # read back cleanup even if the stop command fails; diagnostics must still be exportable.
    # Neither collected evidence nor a clean readback turns a failed execution into a success.
    # all seven registered roles (LIVE_API N5): the live API's two units exist only on a registration with
    # their roles, so the stop names the units that are loaded, and the command still begins `systemctl stop`
    stop_started = time.time()
    # on a leased host every call below ends by the cut path's hard stop (`bounded`): the evidence leaves first
    stopped = remote.run(f"systemctl stop {run_units(run.id)}", timeout=bounded(run, 300))
    stop_s = round(time.time() - stop_started, 1)
    foreign = foreign_sentinel(run) if run.config.get("faults") else None
    cleanup = remote.run(f"python3 -I {REMOTE_HOME}/cleanup_check.py --run-id {run.id}"
                         + (f" --foreign {foreign}" if foreign else ""), timeout=bounded(run, 600))
    if foreign:
        # the readback has seen them; now remove the campaign's own sentinels
        remote.run(f"ip netns delete {foreign}; rmdir /sys/fs/cgroup/firecracker/{foreign}; "
                   f"rm -rf /srv/osw/{run.id}/firecracker/{foreign}")
    try:
        cleanup_json = last_json(cleanup.text)
        if not isinstance(cleanup_json, dict):
            raise ValueError("cleanup readback is not an object")
    except (ValueError, Refusal) as error:
        cleanup_json = {"ok": False, "error": str(error)[:600]}
    cleanup_ok = cleanup.rc == 0 and cleanup_json.get("ok") is True
    out = run.root / "export"
    out.mkdir(mode=0o700, exist_ok=True)
    write_atomic(out / "service-stop.json", {"exit": stopped.rc, "seconds": stop_s,
                 "stderr_tail": stopped.err.decode(errors="replace")[-600:]})
    write_atomic(out / "host-cleanup.json", cleanup_json)
    paths = " ".join(p.format(r=run.id) for p in EXPORT_PATHS)
    optional = " ".join(p.format(r=run.id) for p in OPTIONAL_EXPORT_PATHS)
    archive_remote = f"{work}/evidence.tar.gz"
    packed = remote_ok(remote.run(
        f"set -e; cd /; present=''; missing=''; for p in {paths}; do if [ -e \"$p\" ]; then "
        f"present=\"$present $p\"; else missing=\"$missing $p\"; fi; done; "
        f"for p in {optional}; do if [ -e \"$p\" ]; then present=\"$present $p\"; fi; done; "
        f"{helper_check(run.id)}; if [ \"$helper\" = differs ]; then present=\"$present $h\"; fi; "
        f"rm -f {archive_remote}; tar -czf {archive_remote} $present; echo \"helper:$helper\"; "
        f"echo \"missing:$missing\"; sha256sum {archive_remote}", timeout=bounded(run, 600)),
        "evidence archive").text.strip().splitlines()
    missing = packed[-2].split(":", 1)[1].split()
    remote_sha = packed[-1].split()[0]
    helper = packed[-3].split(":", 1)[1].strip() if len(packed) >= 3 and packed[-3].startswith("helper:") else None
    local_archive = out / "evidence.tar.gz"
    kept_archive = rotate(local_archive)  # an earlier export's archive stays as evidence.N.tar.gz
    fetched = remote.fetch(archive_remote, local_archive, timeout=bounded(run, 3600))
    if fetched.rc != 0 and local_archive.exists():
        local_archive.unlink()  # this attempt's partial copy only; earlier archives were rotated aside
    remote_ok(fetched, "evidence fetch")
    if sha256_file(local_archive) != remote_sha:
        raise Refusal("evidence-rejected", "fetched archive hash differs from the host's")
    tree = out / "tree"
    if tree.exists():
        import shutil
        shutil.rmtree(tree)
    safe_extract(local_archive, tree)
    base = tree / "var/lib/openswarm" / run.id
    controllers = sorted((base / "controller/evidence" / run.id).glob("*/controller.json"))
    verify = {"ran": False}
    if controllers and (base / "witness").is_dir() and (base / "evidence/receipts").is_dir():
        acceptance = out / "acceptance.json"
        if acceptance.exists():
            acceptance.unlink()
        args = [sys.executable, "-I", str(SRC / "native-lifecycle-diagnostics" / "verify_native.py"),
                "--controller", str(controllers[-1]), "--record", str(base / "witness"),
                "--receipts", str(base / "evidence/receipts"), "--agents", str(s["agents"]),
                "--episodes", str(s["episodes"]), "--output", str(acceptance)]
        expect = run.config.get("expect_actions")
        args += ["--action", "ping", "--actions", str(expect)] if expect else ["--action", "any"]
        checked = subprocess.run(args, capture_output=True)
        verify = {"ran": True, "exit": checked.returncode,
                  "stderr_tail": checked.stderr.decode(errors="replace")[-600:],
                  "acceptance_sha256": sha256_file(acceptance) if acceptance.exists() else None}
    # Host metrics, if the host keeps them (a baked image with Prometheus: /opt/openswarm-metrics/snapshot
    # writes one TSDB snapshot archive). Unsealed: a copy of the host's own measurements beside the evidence,
    # never part of the record's verdict; absent on a plain host.
    metrics = {"present": False}
    left = lease_left_s(run.config)
    if left is not None and left < METRICS_MIN_S:  # optional, after the evidence: skipped near the lease's end
        metrics["skipped"] = f"{int(max(0, left))} s left before the lease's TTL"
        snap = Result(1)
    else:
        snap = remote.run("test -x /opt/openswarm-metrics/snapshot && /opt/openswarm-metrics/snapshot",
                          timeout=bounded(run, 600))
    if snap.rc == 0:
        try:
            said = last_json(snap.text)
            if not isinstance(said, dict) or not said.get("archive") or not re.fullmatch(r"[0-9a-f]{64}", str(said.get("sha256"))):
                raise ValueError("no archive")
            (out / "metrics").mkdir(mode=0o700, exist_ok=True)
            local_snapshot = out / "metrics" / "prometheus-snapshot.tar.gz"
            if local_snapshot.exists():
                local_snapshot.unlink()
            fetched = remote.fetch(said["archive"], local_snapshot, timeout=bounded(run, 3600))
            if fetched.rc != 0 or sha256_file(local_snapshot) != said["sha256"]:
                raise ValueError("fetch failed or hash differs")
            metrics = {"present": True, "prometheus_snapshot": "metrics/prometheus-snapshot.tar.gz",
                       "sha256": said["sha256"], "head_series": said.get("head_series"),
                       "note": "unsealed host metrics (Prometheus TSDB snapshot: node_exporter + openswarm exporter)"}
        except (ValueError, Refusal) as error:
            metrics = {"present": False, "error": str(error)[:300]}
    write_atomic(out / "metrics.json", metrics)
    # Where the starts' time went (helper evidence/timings + controller send/reply), measurement only.
    from .timings import from_export
    try:
        started = from_export(out)
    except (KeyError, TypeError, ValueError) as error:
        started = {"error": str(error)[:300]}
    if started is not None:
        write_atomic(out / "start-timings.json", started)
    # Controller receipt timings are unsealed diagnostics, outside the native archive.
    write_atomic(out / "setup-profile.json", setup_profile_export(run))
    files = {str(p.relative_to(out)): sha256_file(p) for p in sorted(out.rglob("*"))
             if p.is_file() and p != out / "manifest.json"}  # only the top-level manifest is unsealed
    state = f"tree/var/lib/openswarm/{run.id}"
    # where the receipts are, once, and what the helper's copy was found to be; where the world's stats are
    receipts = {"path": f"{state}/evidence/receipts", "helper": helper,
                "helper_path": f"{state}/helper" if helper == "differs" else None}
    stats = next((f"{state}/{p}" for p in WORLD_STATS if (base / p).is_file()), None)
    manifest = {"schema": "openswarm.host.export.v1", "run_id": run.id, "archive_sha256": remote_sha,
                "missing_paths": missing, "files": files, "verify_native": verify,
                "receipts": receipts, "world_stats": stats,
                "execution": {"ok": execution.get("ok"), "error": execution.get("error")},
                "service_stop_exit": stopped.rc, "host_cleanup_exit": cleanup.rc,
                "host_cleanup_ok": cleanup_ok, "kept_earlier_archive": kept_archive}
    write_atomic(out / "manifest.json", manifest)
    problems = []
    if execution.get("ok") is not True:
        problems.append("execute did not succeed; failure evidence was collected")
    if stopped.rc != 0:
        problems.append(f"stop run services exited {stopped.rc}")
    if missing:
        problems.append(f"missing on host: {', '.join(missing)}")
    if not verify["ran"] or verify.get("exit") != 0:
        problems.append("verify_native.py did not accept the export")
    if not cleanup_ok:
        problems.append("host cleanup readback failed or found survivors")
    if problems:
        raise Refusal("evidence-rejected", "; ".join(problems) + f" (kept in {out})")
    return {"manifest_sha256": sha256_file(out / "manifest.json"), "archive_sha256": remote_sha,
            "files": len(files)}


def close(run):
    """Revoke the run's controller key on the host and delete it locally.

    Registered services, accounts and evidence stay on the host; destroying the host (or
    keeping it) is the operator's decision outside OpenSwarm.
    """
    removed = []
    # A process can die after installing its key but before writing any receipt.
    # The locally owned public key, not a successful registration, names exactly
    # what may be revoked. Retain both key files if remote readback fails.
    revoked = False
    pub = run.keys / "controller_ed25519.pub"
    if (run.keys / "controller_ed25519").exists() and not pub.exists():
        raise Refusal("remote-failed", "controller public key missing; local identity retained")
    if pub.exists():
        if not (run.root / "ssh_config").exists():
            raise Refusal("remote-failed", "pinned SSH unavailable; controller identity retained")
        remote = run.remote("root")
        key = pub.read_text().split()[1]
        # Enter a verified parent before inspecting the leaf. Shell `test -e`
        # also returns false on traversal or I/O errors; only ENOENT may prove
        # absence. A failed check leaves the local identity available to retry.
        kind = """import os, stat, sys
try:
    mode = os.lstat(sys.argv[1]).st_mode
except FileNotFoundError:
    sys.exit(3)
sys.exit(0 if stat.S_ISREG(mode) else 1)
"""
        remote_ok(remote.run(f"set -e; f=/etc/openswarm/ssh/controller.authorized_keys; "
                             f"p=${{f%/*}}; test ! -L \"$p\"; cd -P \"$p\"; f=${{f##*/}}; "
                             f"rc=0; python3 -I -c {shlex.quote(kind)} \"$f\" || rc=$?; "
                             f"if test $rc = 0; then "
                             f"rc=0; grep -v -F {key} $f > $f.new || rc=$?; test $rc -le 1; "
                             f"mv $f.new $f; chmod 0644 $f; "
                             f"rc=0; grep -q -F {key} $f || rc=$?; test $rc = 1; "
                             f"else test $rc = 3; fi", timeout=bounded(run, 600)),
                  "revoke controller key")
        revoked = True
    for name in ("controller_ed25519", "controller_ed25519.pub"):
        path = run.keys / name
        if path.exists():
            path.unlink()
            removed.append(str(path))
    return {"controller_key_revoked_on_host": revoked, "removed_local_keys": removed,
            "host_left_running": True}


# One overall deadline for `recover`, in seconds: the ownership check and stop, the cleanup readback and the
# diagnostic archive share it, and each remote call's timeout is what is left of it. A step the deadline did not
# reach, or one whose SSH call timed out, is named in `unresolved`; nothing waits past it. Tests override it.
RECOVER_DEADLINE_S = 900

# One root script on the host, in one SSH call, so nothing can start between the check and the stop:
#   1. ownership, read-only: this run id's descriptor names this run (and, when `register` succeeded, is present with
#      the sha256 its receipt recorded); the controller's authorized keys hold this run's key or none.
#   2. the controller's start lock (`<rc>.lock`, taken by `remote.locked_launch` before the launch and held by its
#      wrapper until the controller's exit code is written): a lock held now is a live controller. Under the lock the
#      controller's own state is read too (a controller launched without the lock), `<rc>.recovered` is written so a
#      start waiting for the lock refuses, and the run's units are stopped within the given budget.
# Only ENOENT counts as absent; any other error is `unreadable` or `unknown`, and nothing is stopped. The `.rc`,
# `.started` and `.lock` files sit in the controller's own evidence directory, so the controller can write them:
# what they say is trusted only about this run, and they are opened without following links. The first line is the
# marker the scripted host matches; argument 7, optional, is a root prefix for tests over a scratch tree.
OWNERSHIP_PROBE = """# openswarm recover ownership
import fcntl, hashlib, json, os, stat, subprocess, sys, time
run, key, rc, registered, stop, budget = sys.argv[1:7]
root = sys.argv[7] if len(sys.argv) > 7 else ''
rc = root + rc
out = {'verdict': None}
def verdict(name, why=None):
    out['verdict'], out['why'] = name, why
    print(json.dumps(out, sort_keys=True))
    sys.exit(0)
def regular(path, flags=os.O_RDONLY, mode=0o644):
    # never block on a FIFO or follow a link; anything but a regular file is refused by the caller
    fd = os.open(path, flags | os.O_NOFOLLOW | os.O_NONBLOCK, mode)
    if not stat.S_ISREG(os.fstat(fd).st_mode):
        os.close(fd)
        raise IsADirectoryError(path + ' is not a regular file')
    return fd
def present(path):
    try:
        os.lstat(path)
        return True
    except FileNotFoundError:
        return False
    except OSError:
        return None
try:
    fd = regular(root + '/etc/openswarm/deployments/' + run + '/deployment.json')
    with os.fdopen(fd, 'rb') as stream:
        data = stream.read(4 << 20)
    try:
        named = json.loads(data).get('run_id')
        state = 'owned' if named == run else 'foreign'
    except (ValueError, AttributeError):
        named, state = None, 'unreadable'
    out['descriptor'] = {'state': state, 'run_id': named if isinstance(named, str) else None,
                         'sha256': hashlib.sha256(data).hexdigest()}
except FileNotFoundError:
    out['descriptor'] = {'state': 'absent'}
except OSError as error:
    out['descriptor'] = {'state': 'unreadable', 'error': type(error).__name__}
try:
    fd = regular(root + '/etc/openswarm/ssh/controller.authorized_keys')
    with os.fdopen(fd, 'rb') as stream:
        lines = [l.split() for l in stream.read(1 << 20).decode(errors='replace').splitlines()]
    entries = [l for l in lines if l and not l[0].startswith('#')]
    if not entries:
        out['keys'] = {'state': 'absent'}
    else:
        ours = key != '-' and any(key in l for l in entries)
        out['keys'] = {'state': 'ours' if ours else 'foreign', 'entries': len(entries)}
except FileNotFoundError:
    out['keys'] = {'state': 'absent'}
except OSError as error:
    out['keys'] = {'state': 'unreadable', 'error': type(error).__name__}
d, k = out['descriptor'], out['keys']
if d['state'] == 'foreign':
    verdict('not-owned', 'the descriptor for ' + run + ' names run ' + repr(d.get('run_id')))
if registered != '-' and d['state'] == 'absent':
    verdict('not-owned', 'the descriptor this run registered is gone from the host')
if registered != '-' and d['state'] == 'owned' and d['sha256'] != registered:
    verdict('not-owned', 'the descriptor for ' + run + ' is not the one this run registered')
if k['state'] == 'foreign':
    verdict('not-owned', 'the controller keys hold no key this run owns')
if 'unreadable' in (d['state'], k['state']):
    verdict('unreadable', 'descriptor or controller keys unreadable')
try:
    lock = regular(rc + '.lock', os.O_RDONLY | os.O_CREAT)
except FileNotFoundError:
    lock = None  # no controller directory: registration never reached it, so no controller was launched
except OSError as error:
    verdict('unreadable', 'start lock ' + type(error).__name__)
if lock is not None:
    try:
        fcntl.flock(lock, fcntl.LOCK_EX | fcntl.LOCK_NB)
    except BlockingIOError:
        out['controller'] = 'running'
        verdict('controller-alive', 'a launched controller holds its start lock')
    except OSError as error:
        verdict('unreadable', 'start lock ' + type(error).__name__)
done, started = present(rc), present(rc + '.started')
if done:
    out['controller'] = 'exited'
elif done is None or started is None:
    out['controller'] = 'unknown'
elif started:
    try:
        fd = regular(rc + '.started')
        with os.fdopen(fd) as stream:
            os.kill(int(stream.read(64).strip()), 0)
        out['controller'] = 'running'
    except ProcessLookupError:
        out['controller'] = 'dead'
    except PermissionError:
        out['controller'] = 'running'
    except (ValueError, OSError):
        out['controller'] = 'unknown'
else:
    out['controller'] = 'never-started'
if out['controller'] == 'running':
    verdict('controller-alive', 'the controller pid is alive')
if out['controller'] == 'unknown':
    verdict('unreadable', 'controller state unknown')
if lock is not None:
    try:
        fd = regular(rc + '.recovered', os.O_WRONLY | os.O_CREAT)
        os.write(fd, (str(time.time()) + chr(10)).encode())
        os.close(fd)
    except OSError as error:
        verdict('unreadable', 'recovered marker ' + type(error).__name__)
began = time.monotonic()
try:
    code = subprocess.run(['sh', '-c', stop], capture_output=True, timeout=max(1.0, float(budget))).returncode
except subprocess.TimeoutExpired:
    code = 124
out['stop'] = {'exit': code, 'seconds': round(time.monotonic() - began, 1)}
verdict('stopped')
"""
# The run steps whose failure is the run's own; export, recover and close come after it.
RUN_STEPS = ("preflight", "connect", "probe", "admit", "transfer", "prepare", "register", "register-prepared",
             "egress", "execute")


def first_failure(run) -> dict | None:
    """The run's earliest failed receipt by `started_at`: a retried step keeps it as `<nn>-<step>.failed-1.json`,
    so a later retry, export or recover never replaces what failed first."""
    found = []
    for path in run.receipts.glob("*.json"):
        name = path.name.split("-", 1)[-1].split(".", 1)[0]
        if name not in RUN_STEPS:
            continue
        try:
            receipt = read_json(path)
        except (OSError, ValueError, Refusal):
            continue
        if receipt.get("ok") is False:
            found.append((receipt.get("started_at") or 0, path.name, receipt))
    if not found:
        return None
    _, name, receipt = min(found)
    return {"step": receipt.get("step"), "receipt": f"receipts/{name}", "error": receipt.get("error")}


def cleanup_unresolved(cleanup) -> list:
    """The survivors a `cleanup_check.py` readback names, one entry each; one entry when it was unreadable or
    malformed. The readback is host-wide (VMM processes, cgroups under the shared parent, `os-*` netns), so another
    run's resources on the same host are listed too: reported, never stopped."""
    if not isinstance(cleanup, dict):
        return [{"what": "host-cleanup", "why": "readback unreadable or absent"}]
    if cleanup.get("ok") is True:
        return []
    out = []
    try:
        for role, unit in sorted((cleanup.get("services") or {}).items()):
            if role == "collector" or not isinstance(unit, dict) or not unit.get("registered"):
                continue
            if unit.get("ActiveState") not in ("inactive", "failed") or unit.get("MainPID") not in ("0", None):
                out.append({"what": f"service:{role}",
                            "why": f"{unit.get('ActiveState')} pid {unit.get('MainPID')}"})
        collector = cleanup.get("collector") or {}
        if collector.get("state") == "pending":
            out.append({"what": "service:collector", "why": "still running"})
        for proc in cleanup.get("vmm_processes") or []:
            out.append({"what": f"vmm:{proc.get('pid')}", "why": f"{proc.get('comm')} still running"})
        for key, label in (("guest_cgroups", "cgroup"), ("jail_dirs", "jail"), ("guest_netns", "netns"),
                           ("jail_mounts", "mount")):
            names = cleanup.get(key) or []
            if not isinstance(names, list):
                raise TypeError(key)
            for name in names:
                out.append({"what": f"{label}:{name}", "why": "left on the host"})
    except (AttributeError, TypeError):
        return out + [{"what": "host-cleanup", "why": "readback malformed"}]
    if not out:
        out.append({"what": "host-cleanup", "why": "readback did not report ok"})
    return out


def describe(unresolved: list) -> str:
    return "; ".join(f"{u['what']} ({u['why']})" for u in unresolved)


def recover(run, deadline_s: float = None) -> dict:
    """Recover a run whose `execute` never ended in success: partial registration, a failed egress, a killed or
    disconnected controller. In order, under one deadline (RECOVER_DEADLINE_S):

    1. in one root script (OWNERSHIP_PROBE): ownership, the controller's start lock and state, and the stop of the
       run's units. A foreign descriptor or key refuses `not-owned` and a live controller `controller-alive`, both
       before anything is stopped; nothing unreadable is acted on.
    2. `cleanup_check.py`, read independently of the stop's exit (with the fault campaign's foreign sentinels when
       the run has a fault plan, removed after the readback, as `export` does).
    3. a diagnostic archive (`salvage`) into `recovery/`, earlier ones kept as `salvage.N.tar.gz`.

    Every attempt writes `recovery/recovery.json` (the previous one kept as `recovery.N.json`) with the run's first
    failure and an explicit `unresolved` list: each cleanup survivor, and each step that timed out, passed the
    deadline, could not be read or raised. The record is written even when a step raises. A non-empty list refuses
    `recovery-incomplete`. Recovery never revokes the controller key (`close` does), never rewrites an earlier
    receipt and never makes a run accepted."""
    deadline_s = RECOVER_DEADLINE_S if deadline_s is None else deadline_s
    clock = getattr(run, "monotonic", None) or time.monotonic
    end = clock() + deadline_s
    out = run.root / "recovery"
    out.mkdir(mode=0o700, exist_ok=True)
    kept = rotate(out / "recovery.json")
    unresolved = []
    record = {"schema": "openswarm.host.recovery.v1", "run_id": run.id, "started_at": run.clock(),
              "deadline_s": deadline_s, "first_failure": first_failure(run), "kept_earlier_record": kept,
              "accepted": False, "note": "recovery of a run that did not complete; never an accepted record"}

    def budget(cap):
        left = end - clock()
        return None if left <= 0 else min(cap, left)

    def bounded(remote, name, command, cap):
        timeout = budget(cap)
        if timeout is None:
            unresolved.append({"what": f"step:{name}", "why": "deadline passed before it ran"})
            return None
        result = remote.run(command, timeout=timeout)
        if result.rc == 124:
            unresolved.append({"what": f"step:{name}", "why": f"timed out after {timeout:.0f} s"})
        return result

    def steps():
        remote = run.remote("root")
        pub = run.keys / "controller_ed25519.pub"
        key = pub.read_text().split()[1] if pub.exists() else "-"
        registered = ((run.receipt("register") or {}).get("data") or {}).get("descriptor_sha256") or "-"
        rc_path = f"/var/lib/openswarm/{run.id}/controller/evidence/controller-run.rc"
        # a partial registration may have loaded no unit: then there is nothing to stop, and no usage error
        stop = f"u={run_units(run.id)}; [ -z \"$u\" ] || systemctl stop $u"
        left = budget(420)
        stop_budget = max(1, int((left or 0) - 60))  # the stop ends inside the host script before SSH gives up
        probe = bounded(remote, "ownership", " ".join(
            ["python3", "-I", "-c", shlex.quote(OWNERSHIP_PROBE), run.id, shlex.quote(key), rc_path,
             shlex.quote(registered), shlex.quote(stop), str(stop_budget)]), 420)
        try:
            seen = last_json(probe.text) if probe is not None and probe.rc == 0 else None
        except (Refusal, ValueError):
            seen = None
        valid = (isinstance(seen, dict) and isinstance(seen.get("descriptor"), dict)
                 and isinstance(seen.get("keys"), dict) and isinstance(seen.get("verdict"), str)
                 and isinstance(seen.get("controller", ""), str))
        record["ownership"] = seen if valid else None
        if not valid:
            if probe is not None and probe.rc != 124:
                unresolved.append({"what": "step:ownership", "why": "readback unreadable; whether the run's "
                                   "units were stopped is unknown"})
            return None
        verdict, why = seen["verdict"], seen.get("why") or ""
        if verdict == "not-owned":
            return Refusal("not-owned", f"{why}; nothing was stopped")
        if verdict == "controller-alive":
            return Refusal("controller-alive", f"the controller of {run.id} is still running ({why}); "
                           "`openswarm stop` ends it, or wait for its exit code")
        if verdict != "stopped":
            unresolved.append({"what": "step:ownership", "why": f"{why or verdict}; nothing was stopped"})
            return None
        stopped = seen.get("stop") if isinstance(seen.get("stop"), dict) else {}
        record["service_stop"] = stopped
        if stopped.get("exit") == 124:
            unresolved.append({"what": "step:service-stop", "why": f"timed out after {stop_budget} s on the host"})
        foreign = foreign_sentinel(run) if run.config.get("faults") else None
        checked = bounded(remote, "host-cleanup", f"python3 -I {REMOTE_HOME}/cleanup_check.py --run-id {run.id}"
                          + (f" --foreign {foreign}" if foreign else ""), 300)
        if foreign and checked is not None:
            # the readback has seen them; now remove the campaign's own sentinels
            bounded(remote, "fault-sentinels", f"ip netns delete {foreign}; rmdir /sys/fs/cgroup/firecracker/"
                    f"{foreign}; rm -rf /srv/osw/{run.id}/firecracker/{foreign}", 60)
        cleanup = None
        if checked is not None and checked.rc != 124:
            try:
                cleanup = last_json(checked.text)
            except (Refusal, ValueError):
                cleanup = None
            unresolved.extend(cleanup_unresolved(cleanup))
        record["host_cleanup"] = cleanup
        diagnostics = salvage(run, out, budget)
        record["diagnostics"] = diagnostics
        if not diagnostics["salvaged"]:
            unresolved.append({"what": "step:diagnostics", "why": diagnostics.get("error") or "not fetched"})
        return None

    refusal = None
    try:
        refusal = steps()
    except Exception as error:  # recorded, never lost: the record below is written whatever a step raised
        unresolved.append({"what": "step:recover", "why": f"{type(error).__name__}: {str(error)[:300]}"})
    record.update(finished_at=run.clock(), unresolved=unresolved,
                  refusal={"code": refusal.code, "message": str(refusal)} if refusal else None)
    write_atomic(out / "recovery.json", record)
    if refusal:
        raise refusal
    if unresolved:
        raise Refusal("recovery-incomplete", f"{len(unresolved)} unresolved: {describe(unresolved)} "
                      f"(kept in {out})")
    return {"record": "recovery/recovery.json", "unresolved": [], "first_failure": record["first_failure"],
            "host_cleanup_ok": True, "diagnostics": record["diagnostics"].get("archive")}


STEPS = {
    "preflight": (1, preflight, "kit.json hashes to the digest and every artifact matches it; spec, kit "
                  "and key inputs agree; the host key is pinned and the root identity is private",
                  "anything about the host"),
    "connect": (2, connect, "SSH reaches the host as root under the pinned host key",
                "that the host image is trustworthy"),
    "probe": (3, probe, "a real KVM VM ioctl, cgroup v2 controllers, tools and the capacity floor on "
              "this host; a fresh native host probe", "typed admission or production isolation"),
    "admit": (4, admit, "a typed admission plan computed from this run's own probe covers the cohort",
              "enforcement of the planned caps (registration and launch readback do that)"),
    "transfer": (5, transfer, "the host's kit copy matches every pin, by sha256sum and kit verify",
                 "how the artifacts were built (the build-kit receipt records that)"),
    "prepare": (6, prepare, "fresh registration inputs were planned from the kit, spec and admission",
                "registration, sealing or start"),
    "register": (7, register, "root registration ran, services bound, the staged key was removed and "
                 "the controller identity installed", "isolation under load"),
    "egress": (8, egress, "the gateway identity reaches the provider over TLS without a key",
               "that the provider serves the model or accepts the key"),
    "execute": (9, execute, "the nonroot controller completed the run and wrote controller.json",
                "replay, accounting or cleanup; export checks those"),
    "export": (10, export, "the hashed evidence archive passed verify_native.py and the host cleanup "
               "readback found no service, VMM, cgroup, jail or netns survivors",
               "anything about the host after export"),
    "recover": (10, recover, "the host's registration for this run id is this run's, its controller was not "
                "running, the run's services were stopped and cleanup was read back with nothing unresolved",
                "that the run completed or its evidence is valid; a recovery is never an accepted record"),
    "close": (11, close, "the run's controller key is revoked on the host and deleted locally",
              "that the host was destroyed; that is outside OpenSwarm"),
}
PHASES = {"setup": ["preflight", "connect", "probe", "admit", "transfer"],
          "run": ["prepare", "register", "egress", "execute"], "export": ["export"],
          "recover": ["recover"], "close": ["close"]}


def step(run, name):
    index, fn, proves, not_proven = STEPS[name]
    return run_step(run, index, name, fn, proves, not_proven)


def phase(run, name, before=None):
    """Run ordered steps; export also accepts a retained terminal execution failure. `before(step)`, when given, is
    called before each step runs (the host workflow announces an archived run before `execute`)."""
    if name in ("setup", "run"):
        kit = verify_kit_local(Path(run.config["kit"]["path"]), run.config["kit"]["digest"],
                               manifest_only=bool(run.config["kit"].get("on_host")))
        check_kit_plan(launch_plan(run, kit), kit)
    order = [s for p in ("setup", "run", "export") for s in PHASES[p]]
    if name == "recover":
        # After setup, and only while `execute` has not succeeded: a failed or missing prepare, register, egress
        # or execute. `recover` itself checks ownership and that the controller is not running before acting.
        for prior in PHASES["setup"]:
            if not run.ok(prior):
                raise Refusal("out-of-order", f"`recover` needs `{prior}` to have succeeded first; nothing of "
                              "this run was registered")
        if run.ok("execute"):
            raise Refusal("out-of-order", "`execute` succeeded; `export` collects and verifies its evidence")
    elif name != "close":
        first = PHASES[name][0]
        for prior in order[:order.index(first)]:
            if name == "export" and prior == "execute":
                # A failed attempt is terminal evidence, not permission to claim a successful run.
                # An absent execute receipt still refuses: execution may not have started or ended.
                if (run.receipt(prior) or {}).get("ok") in (True, False):
                    continue
                raise Refusal("out-of-order", "`export` needs a terminal `execute` receipt first")
            if not run.ok(prior):
                raise Refusal("out-of-order", f"`{name}` needs `{prior}` to have succeeded first")
    out = []
    for s in PHASES[name]:
        if before is not None:
            before(s)
        out.append(step(run, s))
    return out


def status(run) -> dict:
    rows = {}
    for name, (index, *_rest) in STEPS.items():
        r = run.receipt(name)
        failed = sorted(p.name for p in run.receipts.glob(f"{index:02d}-{name}.failed-*.json"))
        rows[name] = {"ok": r.get("ok") if r else None,
                      "error": (r or {}).get("error"), "earlier_failures": len(failed)}
    out = {"run_id": run.id, "host": run.config["host"], "steps": rows, "first_failure": first_failure(run)}
    record = run.root / "recovery" / "recovery.json"
    if record.is_file():
        r = read_json(record)
        out["recovery"] = {"record": "recovery/recovery.json", "finished_at": r.get("finished_at"),
                           "unresolved": r.get("unresolved")}
    return out


# The viewer `view` runs: `OPENSWARM_VIZ` (a openswarm-viewer checkout's src/viewer/tap/osviz.py), else the
# copy this tool carries in src/viewer, pinned to one openswarm-viewer commit (src/viewer/PROVENANCE.md, vendor.json).
VIEWER = SRC / "viewer"
VIEWER_ENV = "OPENSWARM_VIZ"


def state_root() -> Path:
    """`OPENSWARM_STATE_DIR`, else ~/.local/state/openswarm: the projects' state and the staged viewer."""
    return Path(os.environ.get("OPENSWARM_STATE_DIR") or Path.home() / ".local" / "state" / "openswarm")


def viewer_source(env=None, carried: Path = VIEWER) -> dict:
    """Which viewer `view` runs, without staging it: the override, or the carried copy and its commit. Refuses
    when the named one is missing, with the repair."""
    env = os.environ if env is None else env
    override = env.get(VIEWER_ENV)
    if override:
        path = Path(override).expanduser()
        if not path.is_file():
            raise Refusal("missing-prerequisite", f"{VIEWER_ENV}={override} is not a file: point it at an openswarm-viewer "
                          f"checkout's src/viewer/tap/osviz.py, or unset it to use the viewer this openswarm carries")
        return {"kind": VIEWER_ENV, "path": path}
    try:
        manifest = read_json(carried / "vendor.json")
        files, commit = manifest["files"], manifest["commit"]
    except (OSError, ValueError, KeyError, TypeError):
        raise Refusal("missing-prerequisite", f"no carried viewer at {carried} (its vendor.json is missing or "
                      f"unreadable): rebuild openswarm from a checkout that has src/viewer, or set {VIEWER_ENV} to an "
                      f"openswarm-viewer checkout's src/viewer/tap/osviz.py") from None
    return {"kind": "carried", "path": carried / "tap" / "osviz.py", "commit": commit, "files": files,
            "carried": carried}


def describe_viewer(source: dict) -> str:
    """One line naming the viewer `view` runs, for its banner and `openswarm doctor`."""
    if source["kind"] == "carried":
        return f"viewer: carried, openswarm-viewer {source['commit'][:12]} ({VIEWER_ENV} overrides)"
    return f"viewer: {VIEWER_ENV}={source['path']}"


def _private_dir(path: Path) -> None:
    """`path`, created 0700, refused unless it is a real directory this user owns that nobody else can write
    (the staged viewer under it runs as this user's code)."""
    path.mkdir(parents=True, exist_ok=True, mode=0o700)
    st = path.lstat()
    if not stat.S_ISDIR(st.st_mode) or st.st_uid != os.geteuid() or st.st_mode & 0o022:
        raise Refusal("missing-prerequisite", f"{path} must be a directory this user owns that only this user can "
                      f"write (it holds the viewer's code): chmod go-w {path}, or set OPENSWARM_STATE_DIR")


def stage_viewer(source: dict, root: Path | None = None) -> Path:
    """The carried viewer as a runnable copy: `<state>/viewer/<commit[:12]>/`, holding exactly the recorded files.

    The tap keeps its mirror, ghost and live state beside its own directory (`.remote-cache/`, `.ghost-runs/`,
    `.live-state/`), so it never runs from the carried tree: an installed binary checks that tree byte for byte
    and replaces it when anything was added.

    The deletion rule, on every start: under the stage's `tap/` and `web/`, everything the record does not name
    is removed (a planted module, a bytecode cache, a symbolic link, a FIFO), and a recorded file that differs
    is rewritten; a symbolic link is unlinked itself, never followed, so nothing outside the stage is written or
    deleted. The stage root and everything else in it, `.remote-cache/`, `.ghost-runs/` and `.live-state/`
    included, is kept, so a restarted viewer keeps its mirror. The stage and every directory under `tap/` and
    `web/` are set to 0700. Unchanged files are left alone, so a second viewer already serving from the same
    copy is not disturbed."""
    if source["kind"] != "carried":
        return source["path"]
    carried, files = source["carried"], source["files"]
    for rel in files:
        parts = rel.split("/")
        if parts[0] not in ("tap", "web") or any(p in ("", ".", "..") for p in parts):
            raise Refusal("missing-prerequisite", f"the carried viewer's vendor.json names an unsafe path {rel!r}: "
                          f"reinstall openswarm, or set {VIEWER_ENV}")
    parent = (root or state_root()) / "viewer"
    _private_dir(parent.parent)
    _private_dir(parent)
    stage = parent / source["commit"][:12]
    if stage.is_symlink():
        stage.unlink()
    stage.mkdir(exist_ok=True, mode=0o700)
    _own_dir(stage)
    tops = sorted({rel.split("/", 1)[0] for rel in files})
    for top in tops:  # first make tap/ and web/ hold only real directories and recorded regular files
        _prune(stage, stage / top, files)
    for rel, want in sorted(files.items()):
        target = stage / rel
        directory = stage
        for part in rel.split("/")[:-1]:
            directory = directory / part
            if not os.path.lexists(directory):
                directory.mkdir(mode=0o700)
            _own_dir(directory)
        try:
            st = target.lstat()
        except FileNotFoundError:
            st = None
        if st is not None and stat.S_ISREG(st.st_mode) and sha256_file(target) == want["sha256"]:
            continue
        data = (carried / rel).read_bytes()
        if hashlib.sha256(data).hexdigest() != want["sha256"]:
            raise Refusal("missing-prerequisite", f"the carried viewer's {rel} does not match its vendor.json: "
                          f"reinstall openswarm, or set {VIEWER_ENV}")
        if st is not None and stat.S_ISDIR(st.st_mode):
            shutil.rmtree(target)  # a real directory (links were pruned); rmtree never follows links inside it
        write_atomic(target, data, mode=0o755 if want.get("mode") == "100755" else 0o644)
    for top in tops:  # directories the pruning emptied, deepest first, without following links
        for here, dirs, names in os.walk(stage / top, topdown=False, followlinks=False):
            if here != str(stage / top) and not os.listdir(here):
                os.rmdir(here)
    return stage / "tap" / "osviz.py"


def _own_dir(path: Path) -> None:
    """`path` is a real directory this user owns (never a link), set to 0700."""
    st = path.lstat()
    if not stat.S_ISDIR(st.st_mode) or st.st_uid != os.geteuid():
        raise Refusal("missing-prerequisite", f"{path} must be a directory this user owns (it holds the viewer's "
                      f"code): remove it, or set OPENSWARM_STATE_DIR")
    if stat.S_IMODE(st.st_mode) != 0o700:
        os.chmod(path, 0o700)  # lstat said a real directory just above


def _prune(stage: Path, top: Path, files: dict) -> None:
    """Remove from `top` every symbolic link (the link, never its target), every non-directory the record does not
    name as a regular file, and fix every directory to 0700. `os.walk` never descends through a link."""
    if not os.path.lexists(top):
        return
    if top.is_symlink() or not top.is_dir():
        top.unlink()
        return
    _own_dir(top)
    for here, dirs, names in os.walk(top, topdown=True, followlinks=False):
        base = Path(here)
        for name in list(dirs):
            path = base / name
            if path.is_symlink():
                path.unlink()
                dirs.remove(name)
            else:
                _own_dir(path)
        for name in names:
            path = base / name
            rel = path.relative_to(stage).as_posix()
            if path.is_symlink() or not stat.S_ISREG(path.lstat().st_mode) or rel not in files:
                path.unlink()


def viewer_command(run, viz: Path, port: int = 8787, allow_hosts=()) -> dict:
    """The local viewer's tap, mirroring this run's record from the host.

    The record (receipts, the Witness, the gateway's spend lines, the controller evidence) is root-owned under
    /var/lib/openswarm/<run>, so the mirror reads it as the operator (`osw-<id>`, the root identity the operator
    already holds), through rsync's read-only sender. The tap's allowlist copies only those paths: never
    secrets/, the drives or the kit. Each `allow_hosts` entry becomes one `serve --allow-host` (the tap checks it
    again and refuses a malformed one)."""
    if run.config.get("host") == "local":
        raise Refusal("bad-input", "the viewer mirrors over SSH; on the worker itself, read the evidence directory")
    if not (run.root / "ssh_config").exists():  # the record appears once `run` registers; the mirror waits for it
        raise Refusal("out-of-order", "the viewer needs the host pinned first (`setup`)")
    _, addr = split_host(run.config["host"])
    return {"env": {"RSYNC_RSH": f"ssh -F {run.root / 'ssh_config'} -o BatchMode=yes"},
            "argv": [sys.executable, "-I", "-B", str(viz), "serve", "--ssh", f"osw-{run.id}", "--native",
                     "--remote-root", f"/var/lib/openswarm/{run.id}", "--host-name", run.id, "--host-ip", addr, "--port", str(port),
                     *(f"--allow-host={h}" for h in allow_hosts)]}
