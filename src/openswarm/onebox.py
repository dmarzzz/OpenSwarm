"""A single Linux/KVM host: real confined agents, distinct services, mock models.

This entry point requires an already provisioned native mock proxy and service
accounts. It does not provision cloud resources or admit real provider spending.
"""
from __future__ import annotations

import argparse
import asyncio
from dataclasses import asdict
import fcntl
import hashlib
import json
import os
from pathlib import Path
import pwd
import signal
import stat
import time
import traceback
import uuid

from .evidence import RunEvidence
from .capacity import GUEST_MEMORY_BYTES, MIB, inspect_capacity
from .guest_executor import _drain, _rpc
from .models.policy import ModelPolicy
from .models.proxy import ProxyControl
from .models.deployment import inspect_prisma_engine
from .recorder import FILES
from .replay import _decode
from .runner import Policy
from .runner_worker import PROTOCOL as RUNNER_PROTOCOL
from .runtime_broker import RuntimeBroker
from .sandbox.firecracker import Artifact, SandboxSpec, _trusted_path
from .sandbox.network import EgressGrant, HostEgress, HostNetwork
from .sandbox.metrics import sample_resources, resource_delta
from .service_process import ServiceProcess, UIDS
from .services import PROTOCOL, WorldRemote


async def acquire(awaitable, retain):
    """Cancellation cannot lose ownership of a late resource acquisition."""
    task = asyncio.create_task(awaitable)
    try:
        result = await asyncio.shield(task)
    except asyncio.CancelledError:
        result = await _drain(task)
        retain(result)
        raise
    retain(result)
    return result


def retained_teardown(provider, handle):
    """Read only this provider's exact-handle proof, never a guest claim."""
    result = provider.teardown_proof(handle)
    if result is not None and (type(result) is not dict
            or result.get("vm_id") != handle.spec.vm_id
            or result.get("vmm_gone") is not True
            or result.get("cgroup_empty") is not True):
        raise RuntimeError("retained host teardown is incomplete")
    return result


def operator_credentials(path):
    _trusted_path(path)
    fd = os.open(path, os.O_RDONLY | os.O_NOFOLLOW)
    with os.fdopen(fd, "rb") as stream:
        info = os.fstat(stream.fileno())
        if not stat.S_ISREG(info.st_mode) or info.st_uid != 0 or info.st_mode & 0o077:
            raise ValueError("operator credentials require a private root-owned regular file")
        raw = stream.read(65537)
    if len(raw) > 65536:
        raise ValueError("operator credentials exceed their bound")
    value = _decode(raw)
    for key in ("OPENSWARM_PROXY_URL", "LITELLM_MASTER_KEY", "EDGE_DATABASE_URL"):
        if not isinstance(value.get(key), str) or not value[key]:
            raise ValueError("operator credential field missing")
    if value["OPENSWARM_PROXY_URL"] != "http://127.0.0.1:4000":
        raise ValueError("mock workflow requires the provisioned loopback proxy")
    return value


def service_directories(root):
    root.mkdir(mode=0o711, parents=False, exist_ok=False)
    result = {}
    for role, uid in UIDS.items():
        account = pwd.getpwnam("openswarm-" + role)
        if (account.pw_uid, account.pw_gid) != (uid, uid):
            raise RuntimeError("service account provisioning differs")
        directory = root / role
        directory.mkdir(mode=0o711)
        os.chown(directory, uid, uid)
        result[role] = directory
    return result


def scorer_read_access(record):
    # Recorder has exited before this read-only handoff. The scorer cannot
    # alter either the copied bytes or its parent directory.
    for path in [record, *(record / name for name in (*FILES, "recorder.json"))]:
        info = path.lstat()
        if info.st_uid != UIDS["recorder"] or stat.S_ISLNK(info.st_mode):
            raise RuntimeError("recorder evidence ownership differs")
        os.chown(path, -1, UIDS["scorer"], follow_symlinks=False)
        os.chmod(path, 0o750 if path == record else 0o640, follow_symlinks=False)


async def preflight(runtime, evidence, agent, *, participant_adapter="nanocodex"):
    proof = await _rpc(runtime.prepare)
    network = await _rpc(runtime.configure_network)
    evidence.document(agent.replace("/", "-") + "-preflight.json", {"confinement": proof, "network": network})
    recipes = ("nanocodex-version", "nanocodex-help", "python-compat", "adversarial", "deadline", "output-limit")
    if participant_adapter != "nanocodex":
        recipes += (participant_adapter + "-version", participant_adapter + "-help")
    for recipe in recipes:
        episode = await _rpc(runtime.run_trusted_recipe, recipe, deadline_s=2 if recipe == "deadline" else 15)
        deadline = time.monotonic() + 25
        while (await _rpc(runtime.poll_episode, episode))["state"] == "running":
            if time.monotonic() > deadline:
                raise RuntimeError("trusted fixture exceeded its host deadline")
            await asyncio.sleep(.05)
        result = await _rpc(runtime.finish_episode, episode)
        expected = "deadline" if recipe == "deadline" else "output-limit" if recipe == "output-limit" else "exited"
        if result["cohort_empty"] is not True or result["outcome"]["state"] != expected \
                or expected == "exited" and result["outcome"]["exit_code"] != 0:
            raise RuntimeError("trusted compatibility fixture failed")
        evidence.event({"kind": "guest-preflight", "agent": agent, "recipe": recipe,
                        "outcome": result["outcome"], "cohort_empty": result["cohort_empty"]})
    evidence.event({"kind": "guest-scratch-fresh", "agent": agent, "proof": await _rpc(runtime.wipe_scratch)})


def verified_participants(terminal, broker_proof, agents):
    """An unprivileged terminal cannot substitute for root-retained completion."""
    if type(terminal) is not dict or terminal.get("kind") != "runner-service-terminal" \
            or terminal.get("ok") is not True or terminal.get("uid") != UIDS["runner"] \
            or type(terminal.get("participants")) is not list:
        raise RuntimeError("runner terminal is missing or unsuccessful")
    participants = terminal["participants"]
    if len(participants) != len(agents) or any(type(part) is not dict for part in participants) \
            or sorted(str(part.get("agent")) for part in participants) != sorted(agents) \
            or set(broker_proof) != set(agents):
        raise RuntimeError("runner and broker participant identities differ")
    for part in participants:
        proof = broker_proof[part["agent"]]
        last = proof["last"]
        if part.get("ok") is not True or type(part.get("episodes")) is not int or part["episodes"] != 1 \
                or proof["started"] != 1 or proof["completed"] != 1 or proof["failed"] \
                or proof["busy"] or proof["active"] is not None or proof["stopped"] \
                or last is None or last["cohort_empty"] is not True or last["output_truncated"] \
                or last["outcome"]["state"] != "exited" or last["outcome"]["exit_code"] != 0:
            raise RuntimeError("runner terminal differs from root-retained episode facts")
    return participants


async def run(manifest_path, operator_path, parent, *, count=3, seconds=120,
              world_bundle_path=None, world_manifest_path=None, participant_adapter="nanocodex"):
    if os.geteuid() != 0 or not 1 <= count <= 50 or not 30 <= seconds <= 900:
        raise ValueError("one-box requires Linux root, 1–50 agents and a bounded duration")
    if type(participant_adapter) is not str or participant_adapter not in {"nanocodex", "codex", "pi"}:
        raise ValueError("unknown fixed participant adapter")
    if (world_bundle_path is None) != (world_manifest_path is None):
        raise ValueError("guest world requires both an explicit bundle and image manifest")
    if world_bundle_path is not None and seconds > 780:
        raise ValueError("guest world duration must leave 120 seconds within its 900-second lifetime for replay and cleanup")
    bundle = bundle_info = world_manifest = None
    if world_bundle_path is not None:
        from .capacity import inspect_guest_world_capacity
        from .guestworld.session import read_bundle
        from .worker_jobs import read_document
        bundle, bundle_info = read_bundle(world_bundle_path)
        world_manifest = read_document(world_manifest_path)
        capacity = inspect_guest_world_capacity(count)
    else:
        capacity = inspect_capacity(count)
    _trusted_path(parent)
    credentials = operator_credentials(operator_path)
    engine_proof = inspect_prisma_engine()
    manifest = _decode(manifest_path.read_bytes())
    if participant_adapter != "nanocodex":
        from .adapter_runtime import adapter_image
        adapter_image(manifest, participant_adapter)
    artifacts = {key: Artifact(Path(value["path"]), value["sha256"]) for key, value in manifest["artifacts"].items()}
    token = uuid.uuid4().hex[:12]
    run_id = "onebox-" + token
    root = parent / run_id
    directories = service_directories(root)
    evidence = RunEvidence(root / "host")
    agents = [f"box/a{i}" for i in range(count)]
    policy = ModelPolicy("gpt-6-luna", ("gpt-6-luna",),
                         input_token_limit=131072, max_input_bytes=65536)
    attempt_limits = {agent: 10000 for agent in agents}
    control = ProxyControl(credentials["OPENSWARM_PROXY_URL"], credentials["LITELLM_MASTER_KEY"])
    from .sandbox.timer_accounting import TimerAccountingProvider
    provider = TimerAccountingProvider(artifacts["firecracker"], artifacts["jailer"])
    network = HostNetwork()
    grants = tuple(EgressGrant(uid, "127.0.0.1", port) for uid, port in
                   ((65011, 4000), (65011, 5432), (65012, 8000), (65012, 5432)))
    egress = HostEgress((*grants, EgressGrant(65012, engine_proof["host"], engine_proof["port"])))
    receipt = {"schema": "openswarm.onebox.v1", "run_id": run_id, "external_model_calls": 0,
               "scope": "native mock provider, real guest agents and distinct host service UIDs",
               "agents": agents, "manifest": manifest, "prisma_engine": engine_proof,
               "capacity": capacity, "timer_accounting_policy": provider.accounting_policy(),
               "errors": [], "participants": [], "teardown": [], "timings": [], "resources": {}}
    receipt["sources_sha256"] = {str(p.relative_to(Path(__file__).parent)): hashlib.sha256(p.read_bytes()).hexdigest()
                                  for p in sorted(Path(__file__).parent.rglob("*.py"))}
    if participant_adapter != "nanocodex":
        from .adapter_runtime import PINS
        receipt["experimental_adapter"] = {"pin": asdict(PINS[participant_adapter]),
            "scope": "native mock integration; installed worker admission and real-provider compatibility unproven"}
    world = edge = recorder = remote = runner = broker = guest_world = None
    children, leases, handles = [], [], []
    sampler = None
    sample_stop = asyncio.Event()
    keys = {}
    guests_dead = True
    world_finished = False
    socket = directories["world"] / "world.sock"
    journal = directories["world"] / "journal"
    recorded = directories["recorder"] / "journal"

    async def start(role, spec, **kwargs):
        return await acquire(ServiceProcess.start(role, directories[role], spec, evidence,
                                                  retain=children.append, **kwargs), lambda _: None)

    async def samples(phase):
        values = await _rpc(lambda: {agent: sample_resources(provider, handle) for agent, handle in handles})
        evidence.event({"kind": "host-resources", "phase": phase,
                        "agents": {agent: value.as_dict() for agent, value in values.items()}})
        return values

    async def working_samples(before):
        first = last = before
        peak = {agent: {"process_rss_bytes": value.process_rss_bytes,
                         "memory_current_bytes": value.memory_current_bytes}
                for agent, value in first.items()}
        while not sample_stop.is_set():
            try:
                await asyncio.wait_for(sample_stop.wait(), 1)
            except TimeoutError:
                pass
            last = await samples("working")
            for agent, value in last.items():
                for metric in peak[agent]:
                    peak[agent][metric] = max(peak[agent][metric], getattr(value, metric))
        receipt["resources"]["working"] = {
            agent: {**resource_delta(first[agent], last[agent]), "observed_peaks": peak[agent]}
            for agent in first}

    async def cleanup():
        nonlocal guests_dead, world_finished
        stopped = set()
        sample_stop.set()
        if sampler is not None:
            try:
                await sampler
            except Exception as error:
                receipt["errors"].append("resource-sampling:" + type(error).__name__)
        # Stop the participant supervisor before draining accepted root control
        # operations. A failed startup is already retained in children even if
        # its return value never reached the runner variable.
        for child in children:
            if child.role == "runner":
                try:
                    await child.close()
                except Exception as error:
                    receipt["errors"].append("runner-stop:" + type(error).__name__)
        if broker is not None:
            try:
                await broker.close()
            except Exception as error:
                receipt["errors"].append("broker-drain:" + type(error).__name__)
            receipt["broker_after_stop"] = broker.summary()
        for agent, handle in reversed(handles):
            try:
                result = retained_teardown(provider, handle)
            except Exception as error:
                receipt["errors"].append("host-teardown-readback:" + type(error).__name__)
                result = None
            if result is not None:
                stopped.add(handle.spec.vm_id)
                receipt["teardown"].append({"agent": agent, **result})
                if result.get("guest_cohort_proof") is not True:
                    receipt["errors"].append("guest-cohort:emergency-host-only")
                continue
            try:
                result = await _rpc(provider.runtime_control(handle).stop)
                evidence.event({"kind": "guest-cohort-empty", "agent": agent, "proof": result})
            except Exception as error:
                receipt["errors"].append("guest-cohort:" + type(error).__name__)
                # An unproven cohort cannot wait for recording: kill its VMM.
                try:
                    result = await _rpc(provider.emergency_stop, handle)
                    stopped.add(handle.spec.vm_id)
                    receipt["teardown"].append({"agent": agent, **result})
                except Exception as kill_error:
                    guests_dead = False
                    receipt["errors"].append("guest-emergency-kill:" + type(kill_error).__name__)
        if remote is not None:
            try:
                receipt["final"] = await remote.finish("one-box participants stopped")
                world_finished = True
            except Exception as error:
                receipt["errors"].append("world-finish:" + type(error).__name__)
        if edge is not None:
            try:
                edge.signal()
                receipt["models"] = await edge.line(timeout=45)
                await edge.finish(timeout=10)
                if receipt["models"].get("ok") is not True or receipt["models"].get("accountingReconciled") is not True:
                    raise RuntimeError("model accounting did not reconcile")
            except Exception as error:
                receipt["errors"].append("model-drain:" + type(error).__name__)
        if guest_world is not None and world_finished:
            try:
                receipt["guest_world"] = await guest_world.finish_roles()
            except Exception as error:
                receipt["errors"].append("guest-world-record-score:" + type(error).__name__)
        elif recorder is not None and world_finished:
            try:
                receipt["recorder"] = await recorder.line(timeout=15)
                await recorder.finish()
                if receipt["recorder"].get("ok") is not True:
                    raise RuntimeError("recorder did not acknowledge")
                scorer_read_access(recorded)
                scorer = await start("scorer", {"source": str(recorded)})
                receipt["scorer"] = await scorer.line()
                await scorer.finish()
                if receipt["scorer"].get("ok") is not True:
                    raise RuntimeError("independent scorer did not verify")
            except Exception as error:
                receipt["errors"].append("record-score:" + type(error).__name__)
        for child in reversed(children):
            try:
                if child is world and guest_world is None:
                    child.signal()
                    receipt["world_terminal"] = await child.line()
                    await child.finish()
                await child.close()
            except Exception as error:
                receipt["errors"].append("service-stop:" + type(error).__name__)
                try:
                    await child.close()
                except Exception as close_error:
                    receipt["errors"].append("service-kill:" + type(close_error).__name__)
        if guest_world is not None:
            try:
                receipt["guest_world"] = await guest_world.close()
                guests_dead = guests_dead and guest_world.guests_dead
                receipt["errors"].extend("guest-world:" + error for error in guest_world.receipt["errors"])
            except Exception as error:
                guests_dead = False
                receipt["errors"].append("guest-world-cleanup:" + type(error).__name__)
        # Healthy runs retain the guests until accounting and the independent
        # recording/scoring acknowledgements have completed. Failed evidence
        # still triggers bounded cleanup, and can never become a successful run.
        for agent, handle in reversed(handles):
            if handle.spec.vm_id in stopped:
                continue
            try:
                evidence.event({"kind": "guest-scratch-wiped", "agent": agent,
                                "proof": await _rpc(provider.runtime_control(handle).wipe_scratch)})
            except Exception as error:
                receipt["errors"].append("scratch-wipe:" + type(error).__name__)
            try:
                result = await _rpc(provider.stop, handle)
                receipt["teardown"].append({"agent": agent, **result})
            except Exception as error:
                guests_dead = False
                receipt["errors"].append("guest-teardown:" + type(error).__name__)
        for lease in network.owned_leases:
            if guests_dead:
                try:
                    await _rpc(network.release, lease)
                except Exception as error:
                    receipt["errors"].append("unbooted-network:" + type(error).__name__)
        services_dead = all(child.closed for child in children)
        if not services_dead:
            receipt["errors"].append("host service cohort teardown remains unproven")
        network_dead = not network.owned_leases
        if not network_dead:
            receipt["errors"].append("owned network teardown remains unproven")
        if egress._active and guests_dead and services_dead and network_dead:
            try:
                receipt["egress_release"] = await _rpc(egress.release)
            except Exception as error:
                receipt["errors"].append("egress-release:" + type(error).__name__)
        if not egress._active:
            try:
                await control.revoke()
                if control.pending:
                    raise RuntimeError("virtual key ownership remains unresolved")
                receipt["virtual_keys_revoked"] = True
            except Exception as error:
                receipt["errors"].append("key-revocation:" + type(error).__name__)
                receipt["unrevoked_virtual_keys"] = len(control.pending)
        else:
            receipt["errors"].append("host fence retained; privileged teardown and key revocation required")

    try:
        keys = await control.provision(run_id, agents, policy.alias)
        for i, agent in enumerate(agents):
            await acquire(asyncio.to_thread(network.provision, f"run-{token}-{i}", 220000 + i, 30 + i, 18783), leases.append)
        if bundle is None:
            world = await start("world", {"protocol": PROTOCOL, "socket": str(socket), "run_dir": str(journal),
                "world": {"task": "market", "agents": agents, "seed": token, "durationS": seconds},
                "record_gid": UIDS["recorder"], "access": [
                    {"uid": 0, "agents": agents, "administrative": True},
                    {"uid": UIDS["edge"], "agents": agents, "administrative": False},
                    {"uid": UIDS["runner"], "agents": agents, "administrative": False}],
                "metadata": {"runtime": "firecracker", "models": "local-mock", "run_id": run_id}}, recorder_group=True)
            if (await world.line()).get("kind") != "world-service-ready":
                raise RuntimeError("world service not ready")
        else:
            from .guestworld.session import WorldSession, world_artifacts
            world_images = world_artifacts(world_manifest)
            if any(world_images[name] != artifacts[name] for name in ("firecracker", "jailer")):
                raise ValueError("world and participant images require the same pinned VMM and jailer")
            receipt["world_manifest"] = world_manifest
            receipt["egress"] = await _rpc(egress.seal)
            guest_world = WorldSession(provider, world_images, egress, bundle,
                {"task": bundle_info["manifest"]["name"], "agents": agents, "seed": token,
                 "durationS": seconds}, root, directories, evidence, start)
            await guest_world.start()
        remote = WorldRemote(socket, server_uid=UIDS["world"], agents=agents)
        if guest_world is None:
            recorder = await start("recorder", {"source": str(journal), "destination": str(recorded), "timeout": seconds + count * 45 + 120})
        edge = await start("edge", {"protocol": "openswarm.edge-worker.v1", "world_socket": str(socket),
            "world_uid": UIDS["world"], "peers": {lease.guest_ip: agent for lease, agent in zip(leases, agents)},
            "listen_host": "0.0.0.0", "port": 18783, "evidence_dir": str(directories["edge"] / "evidence"),
            "models": {"dsn": credentials["EDGE_DATABASE_URL"], "run_id": run_id, "max_attempts": 100000,
                       "agents": attempt_limits, "policy": asdict(policy), "proxy_url": credentials["OPENSWARM_PROXY_URL"],
                       "virtual_keys": keys}})
        if (await edge.line()).get("kind") != "edge-service-ready":
            raise RuntimeError("edge service not ready")
        for i, (agent, lease) in enumerate(zip(agents, leases)):
            spec = SandboxSpec(lease.vm_id, artifacts["kernel"], artifacts["rootfs"], uid=220000 + i,
                               gid=220000 + i, guest_cid=300 + i, memory_mib=512,
                               host_memory_mib=GUEST_MEMORY_BYTES // MIB)
            try:
                boot_start = time.monotonic_ns()
                handle = await acquire(asyncio.to_thread(provider.bootstrap, spec, network_owner=network,
                    network_lease=lease, host_egress=egress), lambda result: handles.append((agent, result)))
            except BaseException as error:
                if any("Cleanup not fully proven" in note for note in getattr(error, "__notes__", [])):
                    guests_dead = False
                raise
            boot_end = time.monotonic_ns()
            evidence.event({"kind": "guest-timer-accounted", "agent": agent,
                            "proof": await _rpc(provider.timer_evidence, handle)})
            runtime = provider.runtime_control(handle)
            ready = await _rpc(runtime.wait_ready)
            guest_ready = time.monotonic_ns()
            evidence.event({"kind": "guest-control-ready", "agent": agent, "proof": ready})
            await preflight(runtime, evidence, agent, participant_adapter=participant_adapter)
            receipt["timings"].append({"agent": agent, "mode": "cold",
                "bootstrap_seconds": (boot_end - boot_start) / 1e9,
                "bootstrap_stages": dict(handle.timings),
                "guest_ready_seconds": (guest_ready - boot_end) / 1e9,
                "preflight_seconds": (time.monotonic_ns() - guest_ready) / 1e9})
        receipt["egress"] = await _rpc(egress.verify if egress._active else egress.seal)
        await _rpc(inspect_prisma_engine, expected=engine_proof)
        if guest_world is not None:
            await guest_world.activate(deadline_s=seconds + 120)
        idle_before = await samples("idle-start")
        await asyncio.sleep(3)
        idle_after = await samples("idle-end")
        receipt["resources"]["idle"] = {
            agent: resource_delta(idle_before[agent], idle_after[agent]) for agent in agents}
        runner_policy = Policy(max_episodes=1, episode_seconds=min(90, seconds))
        runtimes = {agent: provider.runtime_control(handle) for agent, handle in handles}
        if participant_adapter != "nanocodex":
            from .adapter_runtime import BoundAdapterRuntime
            runtimes = {agent: BoundAdapterRuntime(runtime, participant_adapter, manifest, model=policy.alias)
                        for agent, runtime in runtimes.items()}
        broker = RuntimeBroker(root / "runtime.sock",
                               runtimes, evidence, policy=runner_policy)
        await acquire(broker.start(), lambda _: None)
        if guest_world is not None:
            # The guest projection is first created by open. Establish it
            # before the runner can request rules or a participant view.
            working_before = await samples("working-start")
            await remote.open()
            sampler = asyncio.create_task(working_samples(working_before))
        runner = await start("runner", {"protocol": RUNNER_PROTOCOL,
            "world_socket": str(socket), "world_uid": UIDS["world"], "broker_socket": str(broker.path),
            "participants": [{"agent": agent, "edge_address": lease.host_ip, "edge_port": lease.edge_port}
                             for agent, lease in zip(agents, leases)],
            "policy": asdict(runner_policy), "model": policy.alias,
            "evidence_dir": str(directories["runner"] / "evidence"), "open_world": False,
            **({"participant_adapter": participant_adapter} if participant_adapter != "nanocodex" else {})})
        ready = await runner.line()
        if ready.get("kind") != "runner-service-ready" or ready.get("uid") != UIDS["runner"] \
                or ready.get("pid") != runner.process.pid \
                or ready.get("agents") != sorted(agents):
            raise RuntimeError("unprivileged runner not ready")
        if guest_world is None:
            working_before = await samples("working-start")
            await remote.open()
            sampler = asyncio.create_task(working_samples(working_before))
        terminal = await runner.line(timeout=seconds + 15)
        if terminal.get("pid") != runner.process.pid:
            raise RuntimeError("runner terminal process identity differs")
        receipt["runner"] = terminal
        receipt["broker"] = broker.summary()
        await runner.finish(timeout=10)
        receipt["participants"] = verified_participants(terminal, receipt["broker"], agents)
    except BaseException as error:
        receipt["errors"].append(type(error).__name__)
        receipt["failure_location"] = [{"file": Path(frame.filename).name, "line": frame.lineno,
                                        "function": frame.name} for frame in traceback.extract_tb(error.__traceback__)]
    finally:
        finalizer = asyncio.create_task(cleanup())
        try:
            await _drain(finalizer)
        except BaseException as error:
            receipt["errors"].append("cleanup:" + type(error).__name__)
        receipt["ok"] = not receipt["errors"] and len(receipt["participants"]) == count
        receipt["evidence_dir"] = str(root)
        evidence.document("receipt.json", receipt)
        evidence.close()
    return receipt


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("manifest", type=Path)
    parser.add_argument("operator", type=Path)
    parser.add_argument("output_parent", type=Path)
    parser.add_argument("--agents", type=int, default=3)
    parser.add_argument("--seconds", type=int, default=120)
    parser.add_argument("--world-bundle", type=Path)
    parser.add_argument("--world-manifest", type=Path)
    parser.add_argument("--participant-adapter", choices=("nanocodex", "codex", "pi"), default="nanocodex",
                        help="experimental native mock selector; installed worker CLI remains nanocodex")
    args = parser.parse_args()
    fd = os.open("/run/openswarm-onebox.lock", os.O_WRONLY | os.O_CREAT | os.O_NOFOLLOW, 0o600)
    with os.fdopen(fd, "w"):
        fcntl.flock(fd, fcntl.LOCK_EX | fcntl.LOCK_NB)
        loop = asyncio.new_event_loop()
        asyncio.set_event_loop(loop)
        task = loop.create_task(run(args.manifest, args.operator, args.output_parent,
                                    count=args.agents, seconds=args.seconds,
                                    world_bundle_path=args.world_bundle, world_manifest_path=args.world_manifest,
                                    participant_adapter=args.participant_adapter))
        for signum in (signal.SIGINT, signal.SIGTERM):
            loop.add_signal_handler(signum, task.cancel)
        try:
            receipt = loop.run_until_complete(task)
            print(json.dumps(receipt, indent=2))
        finally:
            loop.close()
    return 0 if receipt["ok"] else 1


if __name__ == "__main__":
    raise SystemExit(main())
